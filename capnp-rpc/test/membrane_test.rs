use std::cell::{Cell, RefCell};
use std::rc::Rc;

use capnp::capability::{Client, FromClientHook, Promise};
use capnp::traits::{HasTypeId, Imbue, ImbueMut};
use capnp::{Error, any_pointer};
use capnp_rpc::membrane::{Membrane, MembranePolicy};
use capnp_rpc::{
    CapabilityServerSet, RpcSystem, new_client, new_future_client, rpc_twoparty_capnp, twoparty,
};
use futures::FutureExt;
use futures::channel::oneshot;
use futures::executor::LocalPool;
use futures::task::LocalSpawnExt;

use crate::test_capnp::{
    test_call_order, test_interface, test_more_stuff, test_pipeline, test_streaming,
};

// =======================================================================================
// Test servers & policy

/// A simple `TestInterface` whose `foo` returns a configurable tag string.
struct TaggedInterface {
    tag: String,
    call_count: Rc<Cell<u32>>,
}

impl TaggedInterface {
    fn new_client(tag: &str, call_count: Rc<Cell<u32>>) -> test_interface::Client {
        new_client(Self {
            tag: tag.to_string(),
            call_count,
        })
    }
}

impl test_interface::Server for TaggedInterface {
    async fn foo(
        self: Rc<Self>,
        params: test_interface::FooParams,
        mut results: test_interface::FooResults,
    ) -> Result<(), Error> {
        let p = params.get()?;
        self.call_count.set(self.call_count.get() + 1);
        results
            .get()
            .set_x(format!("{}:{}:{}", self.tag, p.get_i(), p.get_j()));
        Ok(())
    }

    async fn bar(
        self: Rc<Self>,
        _params: test_interface::BarParams,
        _results: test_interface::BarResults,
    ) -> Result<(), Error> {
        self.call_count.set(self.call_count.get() + 1);
        Ok(())
    }
}

/// Redirect wrapper that tags responses with a prefix after forwarding to `target`.
struct RedirectInterface {
    prefix: String,
    target: test_interface::Client,
}

impl test_interface::Server for RedirectInterface {
    async fn foo(
        self: Rc<Self>,
        params: test_interface::FooParams,
        mut results: test_interface::FooResults,
    ) -> Result<(), Error> {
        let p = params.get()?;
        let mut req = self.target.foo_request();
        req.get().set_i(p.get_i());
        req.get().set_j(p.get_j());
        let resp = req.send().promise.await?;
        let inner = resp.get()?.get_x()?.to_str()?;
        results.get().set_x(format!("{}:{}", self.prefix, inner));
        Ok(())
    }
}

/// A `TestMoreStuff` server that holds/echoes capabilities and calls `foo` on them.
struct HolderServer {
    held: RefCell<Option<test_interface::Client>>,
    in_flight_block: RefCell<Option<oneshot::Receiver<()>>>,
}

impl HolderServer {
    fn new() -> Self {
        Self {
            held: RefCell::new(None),
            in_flight_block: RefCell::new(None),
        }
    }
}

impl test_call_order::Server for HolderServer {
    async fn get_call_sequence(
        self: Rc<Self>,
        _params: test_call_order::GetCallSequenceParams,
        mut results: test_call_order::GetCallSequenceResults,
    ) -> Result<(), Error> {
        results.get().set_n(0);
        Ok(())
    }
}

impl test_more_stuff::Server for HolderServer {
    async fn call_foo(
        self: Rc<Self>,
        params: test_more_stuff::CallFooParams,
        mut results: test_more_stuff::CallFooResults,
    ) -> Result<(), Error> {
        let cap = params.get()?.get_cap()?;
        let mut req = cap.foo_request();
        req.get().set_i(123);
        req.get().set_j(true);
        let resp = req.send().promise.await?;
        results.get().set_s(resp.get()?.get_x()?.to_str()?);
        Ok(())
    }

    async fn call_foo_when_resolved(
        self: Rc<Self>,
        params: test_more_stuff::CallFooWhenResolvedParams,
        mut results: test_more_stuff::CallFooWhenResolvedResults,
    ) -> Result<(), Error> {
        let cap = params.get()?.get_cap()?;
        cap.client.when_resolved().await?;
        let mut req = cap.foo_request();
        req.get().set_i(123);
        req.get().set_j(true);
        let resp = req.send().promise.await?;
        results.get().set_s(resp.get()?.get_x()?.to_str()?);
        Ok(())
    }

    async fn hold(
        self: Rc<Self>,
        params: test_more_stuff::HoldParams,
        _results: test_more_stuff::HoldResults,
    ) -> Result<(), Error> {
        let cap = params.get()?.get_cap()?;
        *self.held.borrow_mut() = Some(cap);
        Ok(())
    }

    async fn call_held(
        self: Rc<Self>,
        _params: test_more_stuff::CallHeldParams,
        mut results: test_more_stuff::CallHeldResults,
    ) -> Result<(), Error> {
        let cap = self
            .held
            .borrow()
            .clone()
            .ok_or_else(|| Error::failed("nothing held".into()))?;
        let mut req = cap.foo_request();
        req.get().set_i(42);
        req.get().set_j(false);
        let resp = req.send().promise.await?;
        results.get().set_s(resp.get()?.get_x()?.to_str()?);
        Ok(())
    }

    async fn get_held(
        self: Rc<Self>,
        _params: test_more_stuff::GetHeldParams,
        mut results: test_more_stuff::GetHeldResults,
    ) -> Result<(), Error> {
        let cap = self
            .held
            .borrow()
            .clone()
            .ok_or_else(|| Error::failed("nothing held".into()))?;
        results.get().set_cap(cap);
        Ok(())
    }

    async fn never_return(
        self: Rc<Self>,
        params: test_more_stuff::NeverReturnParams,
        mut results: test_more_stuff::NeverReturnResults,
    ) -> Result<(), Error> {
        let cap = params.get()?.get_cap()?;
        results.get().set_cap_copy(cap);
        let rx = self.in_flight_block.borrow_mut().take();
        if let Some(rx) = rx {
            let _ = rx.await;
        } else {
            futures::future::pending::<()>().await;
        }
        Ok(())
    }
}

struct TestPolicy {
    inbound_count: Rc<Cell<u32>>,
    outbound_count: Rc<Cell<u32>>,
    resolve_before_redirect: bool,
    revoke_rx: RefCell<Option<oneshot::Receiver<Error>>>,
}

impl TestPolicy {
    fn new(resolve_before_redirect: bool) -> (Self, Rc<Cell<u32>>, Rc<Cell<u32>>) {
        let inbound_count = Rc::new(Cell::new(0));
        let outbound_count = Rc::new(Cell::new(0));
        (
            Self {
                inbound_count: inbound_count.clone(),
                outbound_count: outbound_count.clone(),
                resolve_before_redirect,
                revoke_rx: RefCell::new(None),
            },
            inbound_count,
            outbound_count,
        )
    }

    fn with_revoker(
        resolve_before_redirect: bool,
    ) -> (
        Self,
        oneshot::Sender<Error>,
        Rc<Cell<u32>>,
        Rc<Cell<u32>>,
    ) {
        let (tx, rx) = oneshot::channel();
        let (mut policy, inbound, outbound) = Self::new(resolve_before_redirect);
        policy.revoke_rx = RefCell::new(Some(rx));
        (policy, tx, inbound, outbound)
    }
}

impl MembranePolicy for TestPolicy {
    fn inbound_call(
        &self,
        interface_id: u64,
        method_id: u16,
        target: Client,
    ) -> capnp::Result<Option<Client>> {
        self.inbound_count.set(self.inbound_count.get() + 1);
        // Intercept `TestInterface::foo` (method 0) and redirect to `RedirectInterface`.
        if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
            let wrapped: test_interface::Client = new_client(RedirectInterface {
                prefix: "in".into(),
                target: target.cast_to(),
            });
            return Ok(Some(wrapped.cast_to()));
        }
        // Reject `TestInterface::bar` (method 1).
        if interface_id == test_interface::Client::TYPE_ID && method_id == 1 {
            return Err(Error::failed("bar blocked inbound".into()));
        }
        Ok(None)
    }

    fn outbound_call(
        &self,
        interface_id: u64,
        method_id: u16,
        target: Client,
    ) -> capnp::Result<Option<Client>> {
        self.outbound_count.set(self.outbound_count.get() + 1);
        if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
            let wrapped: test_interface::Client = new_client(RedirectInterface {
                prefix: "out".into(),
                target: target.cast_to(),
            });
            return Ok(Some(wrapped.cast_to()));
        }
        if interface_id == test_interface::Client::TYPE_ID && method_id == 1 {
            return Err(Error::failed("bar blocked outbound".into()));
        }
        Ok(None)
    }

    fn on_revoked(&self) -> Option<Promise<(), Error>> {
        let rx = self.revoke_rx.borrow_mut().take()?;
        Some(Promise::from_future(async move {
            match rx.await {
                Ok(err) => Err(err),
                Err(_) => Ok(()),
            }
        }))
    }

    fn should_resolve_before_redirecting(&self) -> bool {
        self.resolve_before_redirect
    }
}

/// Helper to put a client behind a two-party RPC loopback connection.
fn make_remote<C: FromClientHook + 'static>(
    spawner: &futures::executor::LocalSpawner,
    server_bootstrap: C,
) -> C {
    let (client_writer, server_reader) = async_byte_channel::channel();
    let (server_writer, client_reader) = async_byte_channel::channel();

    let server_network = twoparty::VatNetwork::new(
        server_reader,
        server_writer,
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    );
    let server_rpc = RpcSystem::new(Box::new(server_network), Some(server_bootstrap.cast_to()));
    spawner.spawn_local(server_rpc.map(|_| ())).unwrap();

    let client_network = twoparty::VatNetwork::new(
        client_reader,
        client_writer,
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut client_rpc = RpcSystem::new(Box::new(client_network), None);
    let client_bootstrap: C = client_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
    spawner.spawn_local(client_rpc.map(|_| ())).unwrap();

    client_bootstrap
}

// =======================================================================================
// Local membrane tests

#[test]
fn call_local_object_inside_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls.clone());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped = m.wrap(raw);

    pool.run_until(async move {
        let mut req = wrapped.foo_request();
        req.get().set_i(7);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:inside:7:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);
        assert_eq!(outbound.get(), 0);

        // `bar` is rejected by policy
        let err = wrapped.bar_request().send().promise.await.err().unwrap();
        assert!(err.to_string().contains("bar blocked inbound"));
        assert_eq!(calls.get(), 1);
    });
}

#[test]
fn call_local_promise_inside_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let (tx, rx) = oneshot::channel::<test_interface::Client>();
    let promise_cap: test_interface::Client = new_future_client(async move {
        Ok(rx.await.unwrap())
    });

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped = m.wrap(promise_cap);

    pool.run_until(async move {
        let mut req = wrapped.foo_request();
        req.get().set_i(9);
        req.get().set_j(false);
        let fut = req.send().promise;

        tx.send(TaggedInterface::new_client("delayed", calls.clone()))
            .ok()
            .unwrap();

        let resp = fut.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:delayed:9:false");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);
    });
}

#[test]
fn call_local_resolved_promise_inside_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let (tx, rx) = oneshot::channel::<test_interface::Client>();
    let promise_cap: test_interface::Client = new_future_client(async move {
        Ok(rx.await.unwrap())
    });

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped = m.wrap(promise_cap);

    pool.run_until(async move {
        tx.send(TaggedInterface::new_client("resolved", calls.clone()))
            .ok()
            .unwrap();
        wrapped.client.when_resolved().await.unwrap();

        let mut req = wrapped.foo_request();
        req.get().set_i(11);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:resolved:11:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);
    });
}

#[test]
fn call_local_object_outside_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped_holder = m.wrap(holder);

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        let mut req = wrapped_holder.call_foo_request();
        req.get().set_cap(outside);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(
            resp.get().unwrap().get_s().unwrap(),
            "out:outside:123:true"
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1); // call_foo on holder
        assert_eq!(outbound.get(), 1); // foo on outside cap from inside holder
    });
}

#[test]
fn call_local_capability_passed_into_and_back_out() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped_holder = m.wrap(holder);

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        // Pass outside cap into membrane (via hold), then retrieve it back out (via get_held).
        let mut hold_req = wrapped_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        let resp = wrapped_holder.get_held_request().send().promise.await.unwrap();
        let returned = resp.get().unwrap().get_cap().unwrap();

        let inbound_before = inbound.get();
        let outbound_before = outbound.get();

        // Calling `returned` should hit `outside` directly without crossing the membrane!
        let mut req = returned.foo_request();
        req.get().set_i(5);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "outside:5:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), inbound_before);
        assert_eq!(outbound.get(), outbound_before);
    });
}

#[test]
fn call_local_promise_resolving_to_outside() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, _inbound, outbound) = TestPolicy::new(true); // resolve_before_redirect = true
    let m = Membrane::new(policy);
    let wrapped_holder = m.wrap(holder);

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        let mut hold_req = wrapped_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        // Pipeline a call on `get_held()` before it resolves!
        // Because `get_held` returns `outside` (which unwraps on exit), with
        // `should_resolve_before_redirecting = true` the pipelined call must NOT be redirected.
        let held_promise = wrapped_holder.get_held_request().send();
        let pipelined_cap = held_promise.pipeline.get_cap();

        let mut req = pipelined_cap.foo_request();
        req.get().set_i(3);
        req.get().set_j(false);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "outside:3:false");
        assert_eq!(calls.get(), 1);
        assert_eq!(outbound.get(), 0);
    });
}

#[test]
fn copy_out_of_and_into_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls.clone());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);

    // Build a message containing `TestPipeline::Box` with `raw` inside it.
    let mut src_msg = capnp::message::Builder::new_default();
    let mut src_caps = capnp::private::layout::CapTable::new();
    {
        let mut root: test_pipeline::box_::Builder = src_msg.init_root();
        root.imbue_mut(&mut src_caps);
        root.set_cap(raw);
    }

    // Copy out of membrane into dst_msg.
    let mut dst_msg = capnp::message::Builder::new_default();
    let mut dst_caps = capnp::private::layout::CapTable::new();
    {
        let mut src_root: any_pointer::Reader = src_msg.get_root_as_reader().unwrap();
        src_root.imbue(&src_caps);
        let mut dst_root: any_pointer::Builder = dst_msg.init_root();
        dst_root.imbue_mut(&mut dst_caps);
        m.copy_out_of_membrane(src_root, dst_root).unwrap();
    }

    // Extract the capability from dst_msg and call it (should cross inbound membrane).
    let extracted_out: test_interface::Client = {
        let mut dst_root: test_pipeline::box_::Reader = dst_msg.get_root_as_reader().unwrap();
        dst_root.imbue(&dst_caps);
        dst_root.get_cap().unwrap()
    };

    // Now copy back into membrane into roundtrip_msg (should unwrap!).
    let mut rt_msg = capnp::message::Builder::new_default();
    let mut rt_caps = capnp::private::layout::CapTable::new();
    {
        let mut dst_root: any_pointer::Reader = dst_msg.get_root_as_reader().unwrap();
        dst_root.imbue(&dst_caps);
        let mut rt_root: any_pointer::Builder = rt_msg.init_root();
        rt_root.imbue_mut(&mut rt_caps);
        m.copy_into_membrane(dst_root, rt_root).unwrap();
    }

    let extracted_rt: test_interface::Client = {
        let mut rt_root: test_pipeline::box_::Reader = rt_msg.get_root_as_reader().unwrap();
        rt_root.imbue(&rt_caps);
        rt_root.get_cap().unwrap()
    };

    pool.run_until(async move {
        let mut req = extracted_out.foo_request();
        req.get().set_i(1);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:inside:1:true");
        assert_eq!(inbound.get(), 1);

        let mut req2 = extracted_rt.foo_request();
        req2.get().set_i(2);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(resp2.get().unwrap().get_x().unwrap(), "inside:2:false");
        assert_eq!(inbound.get(), 1);
        assert_eq!(outbound.get(), 0);
        assert_eq!(calls.get(), 2);
    });
}

#[test]
fn when_more_resolved_returns_same_value_concurrently() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let (tx, rx) = oneshot::channel::<test_interface::Client>();
    let promise_cap: test_interface::Client =
        new_future_client(async move { Ok(rx.await.unwrap()) });

    let (policy, _, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped = m.wrap(promise_cap);

    pool.run_until(async move {
        let hook = wrapped.as_client_hook();
        let p1 = hook.when_more_resolved().unwrap();
        let p2 = hook.when_more_resolved().unwrap();

        tx.send(TaggedInterface::new_client("same", calls)).ok().unwrap();

        let (r1, r2) = futures::future::try_join(p1, p2).await.unwrap();
        assert_eq!(r1.get_ptr(), r2.get_ptr());
    });
}

#[test]
fn revoke_membrane() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, revoke_tx, inbound, _) = TestPolicy::with_revoker(false);
    let m = Membrane::new(policy);
    let wrapped_holder = m.wrap(holder);
    let remote_holder = make_remote(&spawner, wrapped_holder);

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        // Start an in-flight call that never returns.
        let mut req = remote_holder.never_return_request();
        req.get().set_cap(outside);
        let in_flight = req.send().promise;

        // Revoke the membrane!
        revoke_tx
            .send(Error::failed("membrane revoked!".into()))
            .unwrap();

        let err = in_flight.await.err().unwrap();
        assert!(
            err.to_string().contains("membrane revoked!"),
            "unexpected error: {err}"
        );

        // Subsequent calls also fail with the revocation error, and `inbound_call` is still called.
        let inbound_before = inbound.get();
        let err2 = remote_holder
            .call_held_request()
            .send()
            .promise
            .await
            .err()
            .unwrap();
        assert!(
            err2.to_string().contains("membrane revoked!"),
            "unexpected error: {err2}"
        );
        assert!(inbound.get() > inbound_before);
    });
}

// =======================================================================================
// Remote membrane tests (over two-party RPC)

#[test]
fn call_remote_object_inside_membrane() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls.clone());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped = m.wrap(raw);
    let remote = make_remote(&spawner, wrapped);

    pool.run_until(async move {
        let mut req = remote.foo_request();
        req.get().set_i(10);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:inside:10:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);
        assert_eq!(outbound.get(), 0);
    });
}

#[test]
fn call_remote_object_outside_membrane() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let remote_holder = make_remote(&spawner, m.wrap(holder));

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        let mut req = remote_holder.call_foo_request();
        req.get().set_cap(outside);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(
            resp.get().unwrap().get_s().unwrap(),
            "out:outside:123:true"
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);
        assert_eq!(outbound.get(), 1);
    });
}

#[test]
fn call_remote_capability_passed_into_and_back_out() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let remote_holder = make_remote(&spawner, m.wrap(holder));

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        let mut hold_req = remote_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        let resp = remote_holder
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap();
        let returned = resp.get().unwrap().get_cap().unwrap();

        let inbound_before = inbound.get();
        let outbound_before = outbound.get();

        let mut req = returned.foo_request();
        req.get().set_i(22);
        req.get().set_j(false);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "outside:22:false");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), inbound_before);
        assert_eq!(outbound.get(), outbound_before);
    });
}

#[test]
fn call_remote_promise_resolving_to_outside() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let holder: test_more_stuff::Client = new_client(HolderServer::new());
    let (policy, _inbound, outbound) = TestPolicy::new(true);
    let m = Membrane::new(policy);
    let remote_holder = make_remote(&spawner, m.wrap(holder));

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        let mut hold_req = remote_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        let held_promise = remote_holder.get_held_request().send();
        let pipelined_cap = held_promise.pipeline.get_cap();

        let mut req = pipelined_cap.foo_request();
        req.get().set_i(33);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "outside:33:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(outbound.get(), 0);
    });
}

#[test]
fn streaming_across_membrane() {
    struct StreamingImpl {
        total_i: Cell<u32>,
    }

    impl test_streaming::Server for StreamingImpl {
        async fn do_stream_i(
            self: Rc<Self>,
            params: test_streaming::DoStreamIParams,
        ) -> Result<(), Error> {
            let p = params.get()?;
            self.total_i.set(self.total_i.get() + p.get_i());
            Ok(())
        }

        async fn finish_stream(
            self: Rc<Self>,
            _params: test_streaming::FinishStreamParams,
            mut results: test_streaming::FinishStreamResults,
        ) -> Result<(), Error> {
            results.get().set_total_i(self.total_i.get());
            Ok(())
        }
    }

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let streaming: test_streaming::Client = new_client(StreamingImpl {
        total_i: Cell::new(0),
    });

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let remote = make_remote(&spawner, m.wrap(streaming));

    pool.run_until(async move {
        let mut r1 = remote.do_stream_i_request();
        r1.get().set_i(10);
        r1.send().await.unwrap();

        let mut r2 = remote.do_stream_i_request();
        r2.get().set_i(32);
        r2.send().await.unwrap();

        let resp = remote.finish_stream_request().send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_total_i(), 42);
        assert_eq!(inbound.get(), 3);
    });
}

#[test]
fn wrapper_deduplication_preserves_identity() {
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls);
    let (policy, _, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);

    let w1 = m.wrap(raw.clone());
    let w2 = m.wrap(raw);
    assert_eq!(
        w1.as_client_hook().get_ptr(),
        w2.as_client_hook().get_ptr()
    );
}

#[test]
fn with_root_cross_membrane_handoff() {
    struct RootPolicy {
        reimported: Rc<Cell<u32>>,
    }

    impl MembranePolicy for RootPolicy {
        fn inbound_call(&self, _: u64, _: u16, _: Client) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(&self, _: u64, _: u16, _: Client) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn import_internal(
            &self,
            internal: Client,
            export_policy: &Membrane,
            import_policy: &Membrane,
        ) -> Client {
            assert_ne!(export_policy.id(), import_policy.id());
            self.reimported.set(self.reimported.get() + 1);
            internal
        }
    }

    struct ChildPolicy;
    impl MembranePolicy for ChildPolicy {
        fn inbound_call(&self, _: u64, _: u16, _: Client) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(&self, _: u64, _: u16, _: Client) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let reimported = Rc::new(Cell::new(0));
    let root = Membrane::new(RootPolicy {
        reimported: reimported.clone(),
    });
    let child_a = Membrane::with_root(ChildPolicy, &root);
    let child_b = Membrane::with_root(ChildPolicy, &root);

    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("shared", calls.clone());

    // Export through child_a, then re-import through child_b -> root.import_internal fires!
    let exported = child_a.wrap(raw);
    let reimported_cap = child_b.reverse_wrap(exported);
    assert_eq!(reimported.get(), 1);

    pool.run_until(async move {
        let mut req = reimported_cap.foo_request();
        req.get().set_i(8);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "shared:8:true");
        assert_eq!(calls.get(), 1);
    });
}

// =======================================================================================
// Multi-client attribution scenario (PR 691's use case solved via membranes)

#[test]
fn multi_client_peer_attribution_via_membranes() {
    struct NetworkService {
        opened_by: Rc<RefCell<Vec<String>>>,
    }

    impl NetworkService {
        fn open_for(&self, peer: &str) {
            self.opened_by.borrow_mut().push(peer.to_string());
        }
    }

    // Raw server implementation (doesn't know peer identity by itself).
    impl test_interface::Server for NetworkService {
        async fn foo(
            self: Rc<Self>,
            _params: test_interface::FooParams,
            mut results: test_interface::FooResults,
        ) -> Result<(), Error> {
            self.open_for("unattributed");
            results.get().set_x("unattributed");
            Ok(())
        }
    }

    // Per-peer redirect server that attributes calls to `peer_id`.
    struct AttributedNetwork {
        peer_id: String,
        service: Rc<NetworkService>,
    }

    impl test_interface::Server for AttributedNetwork {
        async fn foo(
            self: Rc<Self>,
            _params: test_interface::FooParams,
            mut results: test_interface::FooResults,
        ) -> Result<(), Error> {
            self.service.open_for(&self.peer_id);
            results.get().set_x(&self.peer_id);
            Ok(())
        }
    }

    struct PeerAttributionPolicy {
        peer_id: String,
        server_set: Rc<RefCell<CapabilityServerSet<NetworkService, test_interface::Client>>>,
    }

    impl MembranePolicy for PeerAttributionPolicy {
        fn inbound_call(
            &self,
            interface_id: u64,
            method_id: u16,
            target: Client,
        ) -> capnp::Result<Option<Client>> {
            if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
                let cap: test_interface::Client = target.cast_to();
                if let Some(service) = self.server_set.borrow().get_local_server_of_resolved(&cap) {
                    let attributed: test_interface::Client = new_client(AttributedNetwork {
                        peer_id: self.peer_id.clone(),
                        service,
                    });
                    return Ok(Some(attributed.cast_to()));
                }
            }
            Ok(None)
        }

        fn outbound_call(
            &self,
            _interface_id: u64,
            _method_id: u16,
            _target: Client,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();

    let opened_by = Rc::new(RefCell::new(Vec::new()));
    let server_set = Rc::new(RefCell::new(
        CapabilityServerSet::<NetworkService, test_interface::Client>::new(),
    ));
    let net_cap = server_set.borrow_mut().new_client(NetworkService {
        opened_by: opened_by.clone(),
    });

    // Shared server-hosted holder (bootstrap) that both Client A and Client B talk to.
    let shared_holder = Rc::new(HolderServer::new());
    *shared_holder.held.borrow_mut() = Some(net_cap);
    let bootstrap: test_more_stuff::Client = capnp_rpc::new_client_from_rc(shared_holder);

    // Server wraps Client A's bootstrap in Membrane A and Client B's bootstrap in Membrane B.
    let membrane_a = Membrane::new(PeerAttributionPolicy {
        peer_id: "client-A".into(),
        server_set: server_set.clone(),
    });
    let membrane_b = Membrane::new(PeerAttributionPolicy {
        peer_id: "client-B".into(),
        server_set: server_set.clone(),
    });

    let client_a_bootstrap = make_remote(&spawner, membrane_a.wrap(bootstrap.clone()));
    let client_b_bootstrap = make_remote(&spawner, membrane_b.wrap(bootstrap));

    pool.run_until(async move {
        // 1. Client A fetches `net_cap` from the server and invokes it.
        let net_a = client_a_bootstrap
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap()
            .get()
            .unwrap()
            .get_cap()
            .unwrap();
        let resp_a = net_a.foo_request().send().promise.await.unwrap();
        assert_eq!(resp_a.get().unwrap().get_x().unwrap(), "client-A");

        // 2. Client A passes its `net_a` capability back into the shared server object,
        //    and Client B retrieves it!
        let mut hold_req = client_a_bootstrap.hold_request();
        hold_req.get().set_cap(net_a);
        hold_req.send().promise.await.unwrap();

        let net_b = client_b_bootstrap
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap()
            .get()
            .unwrap()
            .get_cap()
            .unwrap();

        // 3. Client B invokes the capability delegated by A -> attributed to client-B!
        let resp_b = net_b.foo_request().send().promise.await.unwrap();
        assert_eq!(resp_b.get().unwrap().get_x().unwrap(), "client-B");

        assert_eq!(
            *opened_by.borrow(),
            vec!["client-A".to_string(), "client-B".to_string()]
        );
    });
}
