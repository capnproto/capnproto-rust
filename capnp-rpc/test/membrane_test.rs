use std::cell::{Cell, RefCell};
use std::rc::Rc;

use capnp::capability::{Client, FromClientHook, FromTypelessPipeline, Promise};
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
    ) -> (Self, oneshot::Sender<Error>, Rc<Cell<u32>>, Rc<Cell<u32>>) {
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
        _membrane: &Membrane,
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
        _membrane: &Membrane,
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
    let promise_cap: test_interface::Client =
        new_future_client(async move { Ok(rx.await.unwrap()) });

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
    let promise_cap: test_interface::Client =
        new_future_client(async move { Ok(rx.await.unwrap()) });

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
        assert_eq!(resp.get().unwrap().get_s().unwrap(), "out:outside:123:true");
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

        let resp = wrapped_holder
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap();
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

        tx.send(TaggedInterface::new_client("same", calls))
            .ok()
            .unwrap();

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
        assert_eq!(resp.get().unwrap().get_s().unwrap(), "out:outside:123:true");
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
    assert_eq!(w1.as_client_hook().get_ptr(), w2.as_client_hook().get_ptr());
}

#[test]
fn with_root_cross_membrane_handoff() {
    struct RootPolicy {
        reimported: Rc<Cell<u32>>,
        reexported: Rc<Cell<u32>>,
    }

    impl MembranePolicy for RootPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn import_internal(
            &self,
            internal: Client,
            export_policy: &Membrane,
            import_policy: &Membrane,
        ) -> Client {
            assert_ne!(export_policy.id(), import_policy.id());
            assert_eq!(export_policy.policy::<ChildPolicy>().unwrap().name, "A");
            assert_eq!(import_policy.policy::<ChildPolicy>().unwrap().name, "B");
            self.reimported.set(self.reimported.get() + 1);
            internal
        }
        fn export_external(
            &self,
            external: Client,
            import_policy: &Membrane,
            export_policy: &Membrane,
        ) -> Client {
            assert_ne!(import_policy.id(), export_policy.id());
            assert_eq!(import_policy.policy::<ChildPolicy>().unwrap().name, "A");
            assert_eq!(export_policy.policy::<ChildPolicy>().unwrap().name, "B");
            self.reexported.set(self.reexported.get() + 1);
            external
        }
    }

    struct ChildPolicy {
        name: &'static str,
    }
    impl MembranePolicy for ChildPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let reimported = Rc::new(Cell::new(0));
    let reexported = Rc::new(Cell::new(0));
    let root = Membrane::new(RootPolicy {
        reimported: reimported.clone(),
        reexported: reexported.clone(),
    });
    let child_a = Membrane::with_root(ChildPolicy { name: "A" }, &root);
    let child_b = Membrane::with_root(ChildPolicy { name: "B" }, &root);

    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("shared", calls.clone());

    // Export through child_a, then re-import through child_b -> root.import_internal fires!
    let exported = child_a.wrap(raw.clone());
    let reimported_cap = child_b.reverse_wrap(exported);
    assert_eq!(reimported.get(), 1);

    // Import through child_a, then re-export through child_b -> root.export_external fires!
    let imported = child_a.reverse_wrap(raw);
    let reexported_cap = child_b.wrap(imported);
    assert_eq!(reexported.get(), 1);

    pool.run_until(async move {
        let mut req = reimported_cap.foo_request();
        req.get().set_i(8);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "shared:8:true");

        let mut req2 = reexported_cap.foo_request();
        req2.get().set_i(9);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(resp2.get().unwrap().get_x().unwrap(), "shared:9:false");
        assert_eq!(calls.get(), 2);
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
            _membrane: &Membrane,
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
            _membrane: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();

    let opened_by = Rc::new(RefCell::new(Vec::new()));
    let server_set = Rc::new(RefCell::new(CapabilityServerSet::<
        NetworkService,
        test_interface::Client,
    >::new()));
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

// =======================================================================================
// Regression and edge-case tests

/// A `TestPipeline` server whose `get_cap` / `get_cap_pipeline_only` calls `results.set_pipeline()`
/// and then waits on a oneshot channel before finishing the call.
struct SetPipelineServer {
    cap: test_interface::Client,
    release_rx: RefCell<Option<oneshot::Receiver<()>>>,
}

impl test_pipeline::Server for SetPipelineServer {
    async fn get_cap_pipeline_only(
        self: Rc<Self>,
        _params: test_pipeline::GetCapPipelineOnlyParams,
        mut results: test_pipeline::GetCapPipelineOnlyResults,
    ) -> Result<(), Error> {
        results.get().init_out_box().set_cap(self.cap.clone());
        results.set_pipeline()?;
        let rx = self.release_rx.borrow_mut().take();
        if let Some(rx) = rx {
            let _ = rx.await;
        }
        Ok(())
    }
}

#[test]
fn set_pipeline_local_does_not_bypass_membrane() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls.clone());
    let (release_tx, release_rx) = oneshot::channel();
    let pipeline_server: test_pipeline::Client = new_client(SetPipelineServer {
        cap: raw,
        release_rx: RefCell::new(Some(release_rx)),
    });

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped_server = m.wrap(pipeline_server);

    // Go through a future client so `queued::Client` invokes `MembraneClient::call`
    // (wrapping `local::Results` in `MembraneResults`).
    let (ready_tx, ready_rx) = oneshot::channel::<test_pipeline::Client>();
    let future_server: test_pipeline::Client =
        new_future_client(async move { Ok(ready_rx.await.unwrap()) });

    pool.run_until(async move {
        let rp = future_server.get_cap_pipeline_only_request().send();
        let pipelined_cap = rp.pipeline.get_out_box().get_cap();

        ready_tx.send(wrapped_server).ok().unwrap();

        // Pipeline a call BEFORE `get_cap_pipeline_only` returns.
        // This MUST go through the membrane (`in:inside:...`), not bypass it!
        let mut req = pipelined_cap.foo_request();
        req.get().set_i(7);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:inside:7:true");
        assert_eq!(calls.get(), 1);
        assert!(inbound.get() >= 2);

        release_tx.send(()).unwrap();
        rp.promise.await.unwrap();
    });
}

#[test]
fn set_pipeline_remote_does_not_bypass_membrane_or_mismatch() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inside", calls.clone());
    let (release_tx, release_rx) = oneshot::channel();
    let pipeline_server: test_pipeline::Client = new_client(SetPipelineServer {
        cap: raw,
        release_rx: RefCell::new(Some(release_rx)),
    });

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let remote = make_remote(&spawner, m.wrap(pipeline_server));

    pool.run_until(async move {
        let rp = remote.get_cap_pipeline_only_request().send();
        let pipelined_cap = rp.pipeline.get_out_box().get_cap();

        // Early pipelined call (hits `early` pipeline before `get_cap_pipeline_only` returns).
        let mut req1 = pipelined_cap.foo_request();
        req1.get().set_i(1);
        req1.get().set_j(true);
        let resp1 = req1.send().promise.await.unwrap();
        assert_eq!(resp1.get().unwrap().get_x().unwrap(), "in:inside:1:true");

        // Now let `get_cap_pipeline_only` finish, triggering `PostReturnPipeline` verification.
        release_tx.send(()).unwrap();
        let returned_resp = rp.promise.await.unwrap();

        // Call via the pipelined cap again AND via the returned cap; both must cross the membrane
        // and must not fail with a `PostReturnPipeline` mismatch.
        let mut req2 = pipelined_cap.foo_request();
        req2.get().set_i(2);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(resp2.get().unwrap().get_x().unwrap(), "in:inside:2:false");

        let returned_cap = returned_resp
            .get()
            .unwrap()
            .get_out_box()
            .unwrap()
            .get_cap()
            .unwrap();
        let mut req3 = returned_cap.foo_request();
        req3.get().set_i(3);
        req3.get().set_j(true);
        let resp3 = req3.send().promise.await.unwrap();
        assert_eq!(resp3.get().unwrap().get_x().unwrap(), "in:inside:3:true");

        assert_eq!(calls.get(), 3);
        assert!(inbound.get() >= 4);
    });
}

#[test]
fn client_side_remote_membrane_calls_and_roundtrip() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let inside_calls = Rc::new(Cell::new(0));
    let outside_calls = Rc::new(Cell::new(0));

    // Membrane wraps the REMOTE client (`rpc::Client`), not the local server!
    let remote_raw = make_remote(
        &spawner,
        TaggedInterface::new_client("remote-inside", inside_calls.clone()),
    );
    let remote_holder = make_remote(
        &spawner,
        new_client::<test_more_stuff::Client, _>(HolderServer::new()),
    );

    let (policy, inbound, outbound) = TestPolicy::new(false);
    let m = Membrane::new(policy);
    let wrapped_raw = m.wrap(remote_raw);
    let wrapped_holder = m.wrap(remote_holder);
    let outside = TaggedInterface::new_client("local-outside", outside_calls.clone());

    pool.run_until(async move {
        // 1. Inbound call to remote capability inside client-side membrane.
        let mut req = wrapped_raw.foo_request();
        req.get().set_i(10);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(
            resp.get().unwrap().get_x().unwrap(),
            "in:remote-inside:10:true"
        );
        assert_eq!(inside_calls.get(), 1);
        assert_eq!(inbound.get(), 1);

        // 2. Pass local outside cap into remote holder; remote callback crosses outbound membrane.
        let mut call_req = wrapped_holder.call_foo_request();
        call_req.get().set_cap(outside.clone());
        let resp = call_req.send().promise.await.unwrap();
        assert_eq!(
            resp.get().unwrap().get_s().unwrap(),
            "out:local-outside:123:true"
        );
        assert_eq!(outside_calls.get(), 1);
        assert_eq!(outbound.get(), 1);

        // 3. Round-trip local outside cap through remote holder -> unwraps on return.
        let mut hold_req = wrapped_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        let returned = wrapped_holder
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap()
            .get()
            .unwrap()
            .get_cap()
            .unwrap();

        let inbound_before = inbound.get();
        let outbound_before = outbound.get();
        let mut req2 = returned.foo_request();
        req2.get().set_i(55);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(
            resp2.get().unwrap().get_x().unwrap(),
            "local-outside:55:false"
        );
        assert_eq!(outside_calls.get(), 2);
        assert_eq!(inbound.get(), inbound_before);
        assert_eq!(outbound.get(), outbound_before);
    });
}

#[test]
fn client_side_remote_should_resolve_before_redirecting_and_errors() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let outside_calls = Rc::new(Cell::new(0));
    let inside_calls = Rc::new(Cell::new(0));

    let remote_holder = make_remote(
        &spawner,
        new_client::<test_more_stuff::Client, _>(HolderServer::new()),
    );

    let (policy, _inbound, outbound) = TestPolicy::new(true); // resolve_before_redirect = true
    let m = Membrane::new(policy);
    let wrapped_holder = m.wrap(remote_holder);
    let outside = TaggedInterface::new_client("outside", outside_calls.clone());

    pool.run_until(async move {
        // Hold `outside` on the remote server.
        let mut hold_req = wrapped_holder.hold_request();
        hold_req.get().set_cap(outside);
        hold_req.send().promise.await.unwrap();

        // Pipeline BOTH a redirected method (`foo`) and a policy-rejected method (`bar`)
        // on the remote `MembranePipeline` promise BEFORE `get_held` resolves.
        let held_promise = wrapped_holder.get_held_request().send();
        let pipelined_cap = held_promise.pipeline.get_cap();

        let mut foo_req = pipelined_cap.foo_request();
        foo_req.get().set_i(33);
        foo_req.get().set_j(true);
        let foo_fut = foo_req.send().promise;

        let bar_fut = pipelined_cap.bar_request().send().promise;

        let foo_resp = foo_fut.await.unwrap();
        assert_eq!(foo_resp.get().unwrap().get_x().unwrap(), "outside:33:true");
        // `bar` must also succeed because the promise resolved outside the membrane!
        bar_fut.await.unwrap();
        assert_eq!(outside_calls.get(), 2);
        assert_eq!(outbound.get(), 0);

        // Conversely, on an unresolved promise that resolves to an INTERNAL capability,
        // `bar` must still be rejected once resolved.
        let (tx, rx) = oneshot::channel::<test_interface::Client>();
        let internal_promise: test_interface::Client =
            new_future_client(async move { Ok(rx.await.unwrap()) });
        let wrapped_internal = m.wrap(internal_promise);
        let bar_internal_fut = wrapped_internal.bar_request().send().promise;
        tx.send(TaggedInterface::new_client("inside", inside_calls.clone()))
            .ok()
            .unwrap();
        let err = bar_internal_fut.await.err().unwrap();
        assert!(err.to_string().contains("bar blocked inbound"));
        assert_eq!(inside_calls.get(), 0);
    });
}

#[test]
fn redirect_server_copies_typed_capabilities_using_membrane() {
    struct RedirectMoreStuff {
        target: test_more_stuff::Client,
        membrane: Membrane,
    }

    impl test_call_order::Server for RedirectMoreStuff {}

    impl test_more_stuff::Server for RedirectMoreStuff {
        async fn call_foo(
            self: Rc<Self>,
            params: test_more_stuff::CallFooParams,
            mut results: test_more_stuff::CallFooResults,
        ) -> Result<(), Error> {
            let mut req = self.target.call_foo_request();
            // Copy typed `CallFooParams::Reader` into the membrane using `self.membrane`!
            self.membrane
                .copy_into_membrane(params.get()?, req.hook.get())?;
            let resp = req.send().promise.await?;
            let s = resp.get()?.get_s()?.to_str()?;
            results.get().set_s(format!("redir:{s}"));
            Ok(())
        }

        async fn get_held(
            self: Rc<Self>,
            _params: test_more_stuff::GetHeldParams,
            mut results: test_more_stuff::GetHeldResults,
        ) -> Result<(), Error> {
            let resp = self.target.get_held_request().send().promise.await?;
            // Copy typed `GetHeldResults::Reader` out of the membrane!
            self.membrane
                .copy_out_of_membrane(resp.get()?, results.hook.get()?)?;
            Ok(())
        }
    }

    struct RedirectMoreStuffPolicy {
        outbound_count: Rc<Cell<u32>>,
        inbound_foo_count: Rc<Cell<u32>>,
    }

    impl MembranePolicy for RedirectMoreStuffPolicy {
        fn inbound_call(
            &self,
            interface_id: u64,
            method_id: u16,
            target: Client,
            membrane: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            // Redirect `TestMoreStuff::callFoo` (0) and `getHeld` (5), passing `membrane.clone()`.
            if interface_id == test_more_stuff::Client::TYPE_ID
                && (method_id == 0 || method_id == 5)
            {
                let redir: test_more_stuff::Client = new_client(RedirectMoreStuff {
                    target: target.cast_to(),
                    membrane: membrane.clone(),
                });
                return Ok(Some(redir.cast_to()));
            }
            if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
                self.inbound_foo_count.set(self.inbound_foo_count.get() + 1);
                let redir: test_interface::Client = new_client(RedirectInterface {
                    prefix: "in".into(),
                    target: target.cast_to(),
                });
                return Ok(Some(redir.cast_to()));
            }
            Ok(None)
        }

        fn outbound_call(
            &self,
            interface_id: u64,
            method_id: u16,
            target: Client,
            _membrane: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
                self.outbound_count.set(self.outbound_count.get() + 1);
                let redir: test_interface::Client = new_client(RedirectInterface {
                    prefix: "out".into(),
                    target: target.cast_to(),
                });
                return Ok(Some(redir.cast_to()));
            }
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let outbound_count = Rc::new(Cell::new(0));
    let inbound_foo_count = Rc::new(Cell::new(0));

    let holder = Rc::new(HolderServer::new());
    *holder.held.borrow_mut() = Some(TaggedInterface::new_client("inner-held", calls.clone()));
    let holder_client: test_more_stuff::Client = capnp_rpc::new_client_from_rc(holder);

    let m = Membrane::new(RedirectMoreStuffPolicy {
        outbound_count: outbound_count.clone(),
        inbound_foo_count: inbound_foo_count.clone(),
    });
    let wrapped_holder = m.wrap(holder_client);
    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        // Redirected `call_foo` copies `outside` into the membrane -> holder's call crosses outbound.
        let mut req = wrapped_holder.call_foo_request();
        req.get().set_cap(outside);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(
            resp.get().unwrap().get_s().unwrap(),
            "redir:out:outside:123:true"
        );
        assert_eq!(outbound_count.get(), 1);

        // Redirected `get_held` copies internal cap out of the membrane -> wrapped in inbound membrane.
        let held = wrapped_holder
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap()
            .get()
            .unwrap()
            .get_cap()
            .unwrap();
        let mut req2 = held.foo_request();
        req2.get().set_i(4);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(
            resp2.get().unwrap().get_x().unwrap(),
            "in:inner-held:4:false"
        );
        assert_eq!(inbound_foo_count.get(), 1);
    });
}

#[test]
fn nested_membranes_preserve_order_and_roundtrip() {
    struct PrefixPolicy {
        in_prefix: &'static str,
        out_prefix: &'static str,
    }

    impl MembranePolicy for PrefixPolicy {
        fn inbound_call(
            &self,
            interface_id: u64,
            method_id: u16,
            target: Client,
            _membrane: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
                let redir: test_interface::Client = new_client(RedirectInterface {
                    prefix: self.in_prefix.into(),
                    target: target.cast_to(),
                });
                return Ok(Some(redir.cast_to()));
            }
            Ok(None)
        }

        fn outbound_call(
            &self,
            interface_id: u64,
            method_id: u16,
            target: Client,
            _membrane: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            if interface_id == test_interface::Client::TYPE_ID && method_id == 0 {
                let redir: test_interface::Client = new_client(RedirectInterface {
                    prefix: self.out_prefix.into(),
                    target: target.cast_to(),
                });
                return Ok(Some(redir.cast_to()));
            }
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));

    let m_inner = Membrane::new(PrefixPolicy {
        in_prefix: "in1",
        out_prefix: "out1",
    });
    let m_outer = Membrane::new(PrefixPolicy {
        in_prefix: "in2",
        out_prefix: "out2",
    });

    // Nested wrapping on a server exposed over RPC (exercises nested MembraneParams / MembraneResults)
    // AND nested wrapping on a local client (exercises nested MembraneRequest / MembraneResponse).
    let holder_local: test_more_stuff::Client = new_client(HolderServer::new());
    let nested_local = m_outer.wrap(m_inner.wrap(holder_local));

    let holder_rpc: test_more_stuff::Client = new_client(HolderServer::new());
    let nested_remote = make_remote(&spawner, m_outer.wrap(m_inner.wrap(holder_rpc)));

    let outside = TaggedInterface::new_client("outside", calls.clone());

    pool.run_until(async move {
        for holder in [nested_local, nested_remote] {
            // Crossing in -> out: holder calls `outside` through m_inner (out1) then m_outer (out2).
            let mut req = holder.call_foo_request();
            req.get().set_cap(outside.clone());
            let resp = req.send().promise.await.unwrap();
            assert_eq!(
                resp.get().unwrap().get_s().unwrap(),
                "out1:out2:outside:123:true"
            );

            // Round-trip `outside` into both membranes and back out -> both unwrap cleanly!
            let mut hold_req = holder.hold_request();
            hold_req.get().set_cap(outside.clone());
            hold_req.send().promise.await.unwrap();

            let returned = holder
                .get_held_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap();
            let mut req2 = returned.foo_request();
            req2.get().set_i(7);
            req2.get().set_j(false);
            let resp2 = req2.send().promise.await.unwrap();
            assert_eq!(resp2.get().unwrap().get_x().unwrap(), "outside:7:false");
        }

        // Also test `set_pipeline()` through nested membranes.
        let raw = TaggedInterface::new_client("deep", calls.clone());
        let (release_tx, release_rx) = oneshot::channel();
        let pipeline_server: test_pipeline::Client = new_client(SetPipelineServer {
            cap: raw,
            release_rx: RefCell::new(Some(release_rx)),
        });
        let remote_nested_pipeline =
            make_remote(&spawner, m_outer.wrap(m_inner.wrap(pipeline_server)));
        let rp = remote_nested_pipeline
            .get_cap_pipeline_only_request()
            .send();
        let pcap = rp.pipeline.get_out_box().get_cap();
        let mut req = pcap.foo_request();
        req.get().set_i(5);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in2:in1:deep:5:true");
        release_tx.send(()).unwrap();
        rp.promise.await.unwrap();
    });
}

#[test]
fn revoke_drops_idle_inner_capabilities_and_cancels_in_flight() {
    struct DropTracker {
        dropped: Rc<Cell<bool>>,
    }
    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }
    impl test_interface::Server for DropTracker {}

    let mut pool = LocalPool::new();
    let dropped_idle = Rc::new(Cell::new(false));
    let dropped_other = Rc::new(Cell::new(false));

    let idle_cap: test_interface::Client = new_client(DropTracker {
        dropped: dropped_idle.clone(),
    });
    let other_cap: test_interface::Client = new_client(DropTracker {
        dropped: dropped_other.clone(),
    });
    let holder: test_more_stuff::Client = new_client(HolderServer::new());

    let (policy, _, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);

    let wrapped_idle = m.wrap(idle_cap);
    let wrapped_other = m.reverse_wrap(other_cap);
    let wrapped_holder = m.wrap(holder);

    pool.run_until(async move {
        let mut req = wrapped_holder.never_return_request();
        req.get()
            .set_cap(TaggedInterface::new_client("x", Rc::new(Cell::new(0))));
        let in_flight = req.send().promise;

        assert!(!dropped_idle.get());
        assert!(!dropped_other.get());

        // Synchronous `Membrane::revoke` immediately drops BOTH idle wrapped capabilities
        // (even though nobody calls them) AND cancels the in-flight call.
        m.revoke(Error::failed("revoked now".into()));

        assert!(dropped_idle.get());
        assert!(dropped_other.get());

        let err = in_flight.await.err().unwrap();
        assert!(err.to_string().contains("revoked now"));

        // Keep handles alive until after assertions to prove revocation dropped their inner caps.
        drop(wrapped_idle);
        drop(wrapped_other);
    });
}

#[test]
fn revoke_preserves_promise_already_resolved_to_outside() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let (policy, _, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);

    let outside = TaggedInterface::new_client("outside", calls.clone());
    let outside_inside_view = m.reverse_wrap(outside);

    // Promise inside membrane that resolves to `outside_inside_view` (so exiting membrane unwraps).
    let (tx_out, rx_out) = oneshot::channel::<test_interface::Client>();
    let promise_to_outside: test_interface::Client =
        new_future_client(async move { Ok(rx_out.await.unwrap()) });
    let wrapped_to_outside = m.wrap(promise_to_outside);

    // Promise inside membrane that resolves to an internal capability.
    let (tx_in, rx_in) = oneshot::channel::<test_interface::Client>();
    let promise_to_inside: test_interface::Client =
        new_future_client(async move { Ok(rx_in.await.unwrap()) });
    let wrapped_to_inside = m.wrap(promise_to_inside);

    pool.run_until(async move {
        tx_out.send(outside_inside_view).ok().unwrap();
        tx_in
            .send(TaggedInterface::new_client("inside", calls.clone()))
            .ok()
            .unwrap();

        wrapped_to_outside.client.when_resolved().await.unwrap();
        wrapped_to_inside.client.when_resolved().await.unwrap();

        assert!(wrapped_to_outside.as_client_hook().get_resolved().is_some());
        assert!(wrapped_to_inside.as_client_hook().get_resolved().is_some());

        // Now revoke the membrane!
        m.revoke(Error::failed("gone".into()));

        // `get_resolved()` must remain monotonic on both.
        assert!(wrapped_to_outside.as_client_hook().get_resolved().is_some());
        assert!(wrapped_to_inside.as_client_hook().get_resolved().is_some());

        // Promise that already resolved outside the membrane MUST continue working.
        let mut req = wrapped_to_outside.foo_request();
        req.get().set_i(12);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "outside:12:true");
        assert_eq!(calls.get(), 1);

        // Promise that resolved inside the membrane MUST fail with the revocation error.
        let err = wrapped_to_inside
            .foo_request()
            .send()
            .promise
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("gone"));
        assert_eq!(calls.get(), 1);
    });
}

#[test]
fn revoke_before_sending_prebuilt_request_prevents_dispatch() {
    struct PassThroughPolicy;
    impl MembranePolicy for PassThroughPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    struct StreamCounter(Rc<Cell<u32>>);
    impl test_streaming::Server for StreamCounter {
        async fn do_stream_i(
            self: Rc<Self>,
            _params: test_streaming::DoStreamIParams,
        ) -> Result<(), Error> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let calls = Rc::new(Cell::new(0));
    let stream_calls = Rc::new(Cell::new(0));

    let m = Membrane::new(PassThroughPolicy);
    let wrapped_local = m.wrap(TaggedInterface::new_client("local", calls.clone()));
    let wrapped_remote = m.wrap(make_remote(
        &spawner,
        TaggedInterface::new_client("remote", calls.clone()),
    ));
    let wrapped_stream = m.wrap(make_remote(
        &spawner,
        new_client::<test_streaming::Client, _>(StreamCounter(stream_calls.clone())),
    ));

    pool.run_until(async move {
        // Build requests BEFORE revocation.
        let mut req_local = wrapped_local.foo_request();
        req_local.get().set_i(1);
        let mut req_remote = wrapped_remote.foo_request();
        req_remote.get().set_i(2);
        let mut req_stream = wrapped_stream.do_stream_i_request();
        req_stream.get().set_i(3);

        m.revoke(Error::failed("revoked before send".into()));

        let err1 = req_local.send().promise.await.err().unwrap();
        assert!(err1.to_string().contains("revoked before send"));

        let err2 = req_remote.send().promise.await.err().unwrap();
        assert!(err2.to_string().contains("revoked before send"));

        let err3 = req_stream.send().await.err().unwrap();
        assert!(err3.to_string().contains("revoked before send"));

        // Yield once so any accidentally sent remote messages would be processed.
        futures::future::ready(()).await;
        assert_eq!(calls.get(), 0);
        assert_eq!(stream_calls.get(), 0);
    });
}

#[test]
fn custom_export_internal_wrapper_not_bypassed_by_cache() {
    struct CustomExportPolicy;
    impl MembranePolicy for CustomExportPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn export_internal(&self, internal: Client, membrane: &Membrane) -> Client {
            let base = membrane.default_export_internal(internal);
            let wrapped: test_interface::Client = new_client(RedirectInterface {
                prefix: "custom".into(),
                target: base.cast_to(),
            });
            wrapped.cast_to()
        }
    }

    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let raw = TaggedInterface::new_client("inner", calls.clone());
    let m = Membrane::new(CustomExportPolicy);

    let w1 = m.wrap(raw.clone());
    let w2 = m.wrap(raw);

    pool.run_until(async move {
        let mut r1 = w1.foo_request();
        r1.get().set_i(1);
        r1.get().set_j(true);
        assert_eq!(
            r1.send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_x()
                .unwrap(),
            "custom:inner:1:true"
        );

        // Second wrap of the same capability must NOT bypass the custom wrapper!
        let mut r2 = w2.foo_request();
        r2.get().set_i(2);
        r2.get().set_j(false);
        assert_eq!(
            r2.send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_x()
                .unwrap(),
            "custom:inner:2:false"
        );
        assert_eq!(calls.get(), 2);

        // Revoking the membrane must still revoke the underlying `default_export_internal` hooks.
        m.revoke(Error::failed("custom revoked".into()));
        let err = w2.foo_request().send().promise.await.err().unwrap();
        assert!(err.to_string().contains("custom revoked"));
    });
}

#[test]
fn lazy_cap_table_wrapping_skips_unread_capabilities() {
    struct CountingExportPolicy {
        exports: Rc<Cell<u32>>,
    }
    impl MembranePolicy for CountingExportPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn export_internal(&self, internal: Client, membrane: &Membrane) -> Client {
            self.exports.set(self.exports.get() + 1);
            membrane.default_export_internal(internal)
        }
    }

    let mut pool = LocalPool::new();
    let exports = Rc::new(Cell::new(0));
    let m = Membrane::new(CountingExportPolicy {
        exports: exports.clone(),
    });

    let holder = Rc::new(HolderServer::new());
    *holder.held.borrow_mut() = Some(TaggedInterface::new_client("held", Rc::new(Cell::new(0))));
    let wrapped_holder = m.wrap(capnp_rpc::new_client_from_rc::<test_more_stuff::Client, _>(
        holder,
    ));
    assert_eq!(exports.get(), 1); // wrapping `holder` itself

    pool.run_until(async move {
        let resp = wrapped_holder
            .get_held_request()
            .send()
            .promise
            .await
            .unwrap();
        // Calling `resp.get()` without reading the capability field must NOT invoke `export_internal`.
        let reader = resp.get().unwrap();
        assert_eq!(exports.get(), 1);

        // Now actually reading the capability triggers `export_internal` lazily.
        let _cap = reader.get_cap().unwrap();
        assert_eq!(exports.get(), 2);
    });
}

#[test]
fn reentrant_revoke_during_call_and_drop_does_not_panic() {
    struct SelfRevokingServer {
        membrane: RefCell<Option<Membrane>>,
    }
    impl Drop for SelfRevokingServer {
        fn drop(&mut self) {
            if let Some(m) = self.membrane.borrow_mut().take() {
                m.revoke(Error::failed("reentrant drop revoke".into()));
            }
        }
    }
    impl test_interface::Server for SelfRevokingServer {
        async fn foo(
            self: Rc<Self>,
            _params: test_interface::FooParams,
            mut results: test_interface::FooResults,
        ) -> Result<(), Error> {
            if let Some(m) = self.membrane.borrow().as_ref() {
                m.revoke(Error::failed("revoked inside call".into()));
            }
            results.get().set_x("never");
            Ok(())
        }
    }

    struct PassThroughPolicy;
    impl MembranePolicy for PassThroughPolicy {
        fn inbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
        fn outbound_call(
            &self,
            _: u64,
            _: u16,
            _: Client,
            _: &Membrane,
        ) -> capnp::Result<Option<Client>> {
            Ok(None)
        }
    }

    let mut pool = LocalPool::new();
    let m = Membrane::new(PassThroughPolicy);
    let server = Rc::new(SelfRevokingServer {
        membrane: RefCell::new(Some(m.clone())),
    });
    let wrapped: test_interface::Client = m.wrap(capnp_rpc::new_client_from_rc(server));

    pool.run_until(async move {
        let err = wrapped.foo_request().send().promise.await.err().unwrap();
        assert!(err.to_string().contains("revoked inside call"));
    });
}

#[test]
fn on_revoked_promise_sweeps_idle_wrappers_and_reentrant_drop() {
    struct ReentrantDropServer {
        dropped: Rc<Cell<bool>>,
        membrane: RefCell<Option<Membrane>>,
        other_handle: RefCell<Option<test_interface::Client>>,
    }
    impl Drop for ReentrantDropServer {
        fn drop(&mut self) {
            self.dropped.set(true);
            // Re-entrantly invoke `revoke()` and build a call on a sibling wrapped cap while
            // `revoke_all()` is dropping inner capabilities.
            if let Some(m) = self.membrane.borrow_mut().take() {
                m.revoke(Error::failed("nested drop revoke".into()));
            }
            if let Some(h) = self.other_handle.borrow_mut().take() {
                let _ = h.foo_request();
            }
        }
    }
    impl test_interface::Server for ReentrantDropServer {}

    let mut pool = LocalPool::new();
    let (policy, revoke_tx, _, _) = TestPolicy::with_revoker(false);
    let m = Membrane::new(policy);

    let dropped = Rc::new(Cell::new(false));
    let other_cap = m.wrap(TaggedInterface::new_client("other", Rc::new(Cell::new(0))));
    let idle_server = Rc::new(ReentrantDropServer {
        dropped: dropped.clone(),
        membrane: RefCell::new(Some(m.clone())),
        other_handle: RefCell::new(Some(other_cap)),
    });
    let wrapped_idle: test_interface::Client = m.wrap(capnp_rpc::new_client_from_rc(idle_server));
    let wrapped_holder: test_more_stuff::Client = m.wrap(new_client(HolderServer::new()));

    pool.run_until(async move {
        let mut req = wrapped_holder.never_return_request();
        req.get()
            .set_cap(TaggedInterface::new_client("x", Rc::new(Cell::new(0))));
        let in_flight = req.send().promise;

        assert!(!dropped.get());
        revoke_tx
            .send(Error::failed("async revoked".into()))
            .unwrap();

        let err = in_flight.await.err().unwrap();
        assert!(err.to_string().contains("async revoked"));
        // Even though `wrapped_idle` was never called, `on_revoked()` swept `all_clients` and
        // dropped its inner server without panicking on re-entrancy.
        assert!(dropped.get());
        drop(wrapped_idle);
    });
}

#[test]
fn wrap_pipeline_and_reverse_wrap_pipeline() {
    let mut pool = LocalPool::new();
    let calls = Rc::new(Cell::new(0));
    let holder = Rc::new(HolderServer::new());
    *holder.held.borrow_mut() = Some(TaggedInterface::new_client("inside", calls.clone()));
    let holder_client: test_more_stuff::Client = capnp_rpc::new_client_from_rc(holder);

    let (policy, inbound, _) = TestPolicy::new(false);
    let m = Membrane::new(policy);

    pool.run_until(async move {
        // Send an un-membraned request and wrap its typeless pipeline with `wrap_pipeline`.
        let raw_rp = holder_client.get_held_request().hook.send();
        let wrapped_pipeline = m.wrap_pipeline(raw_rp.pipeline);
        let typed_pipeline = test_more_stuff::get_held_results::Pipeline::new(wrapped_pipeline);
        let pipelined_cap = typed_pipeline.get_cap();

        let mut req = pipelined_cap.foo_request();
        req.get().set_i(6);
        req.get().set_j(true);
        let resp = req.send().promise.await.unwrap();
        assert_eq!(resp.get().unwrap().get_x().unwrap(), "in:inside:6:true");
        assert_eq!(calls.get(), 1);
        assert_eq!(inbound.get(), 1);

        // Reverse-wrapping an already forward-wrapped pipeline unwraps the pipelined cap!
        let raw_rp2 = holder_client.get_held_request().hook.send();
        let roundtrip_pipeline = m.reverse_wrap_pipeline(m.wrap_pipeline(raw_rp2.pipeline));
        let typed_rt = test_more_stuff::get_held_results::Pipeline::new(roundtrip_pipeline);
        let rt_cap = typed_rt.get_cap();
        let mut req2 = rt_cap.foo_request();
        req2.get().set_i(7);
        req2.get().set_j(false);
        let resp2 = req2.send().promise.await.unwrap();
        assert_eq!(resp2.get().unwrap().get_x().unwrap(), "inside:7:false");
        assert_eq!(calls.get(), 2);
        assert_eq!(inbound.get(), 1);
    });
}
