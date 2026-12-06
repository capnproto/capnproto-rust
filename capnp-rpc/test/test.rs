// Copyright (c) 2013-2015 Sandstorm Development Group, Inc. and contributors
// Licensed under the MIT License:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

#![cfg(test)]
#![allow(clippy::bool_assert_comparison)]

use capnp::Error;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};

use futures::channel::oneshot;
use futures::{Future, FutureExt, TryFutureExt};

capnp::generated_code!(pub mod test_capnp);

pub mod disconnector_test;
pub mod impls;
pub mod membrane_test;
pub mod reconnect_test;
#[cfg(test)]
mod redirect_test;
pub mod test_util;

fn canceled_to_error(_e: futures::channel::oneshot::Canceled) -> Error {
    Error::failed("oneshot was canceled".to_string())
}

#[test]
fn drop_rpc_system() {
    let (writer, reader) = async_byte_channel::channel();

    let network = Box::new(twoparty::VatNetwork::new(
        reader,
        writer,
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let rpc_system = RpcSystem::new(network, None);
    drop(rpc_system);
}

fn disconnector_setup() -> (
    RpcSystem<capnp_rpc::rpc_twoparty_capnp::Side>,
    RpcSystem<capnp_rpc::rpc_twoparty_capnp::Side>,
) {
    let (client_writer, server_reader) = async_byte_channel::channel();
    let (server_writer, client_reader) = async_byte_channel::channel();
    let client_network = Box::new(twoparty::VatNetwork::new(
        client_reader,
        client_writer,
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));

    let client_rpc_system = RpcSystem::new(client_network, None);

    let server_network = Box::new(twoparty::VatNetwork::new(
        server_reader,
        server_writer,
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    ));

    let bootstrap: test_capnp::bootstrap::Client = capnp_rpc::new_client(impls::Bootstrap);
    let server_rpc_system = RpcSystem::new(server_network, Some(bootstrap.client));

    (client_rpc_system, server_rpc_system)
}

fn spawn<F>(spawner: &mut futures::executor::LocalSpawner, task: F)
where
    F: Future<Output = Result<(), Error>> + 'static,
{
    use futures::task::LocalSpawnExt;
    spawner
        .spawn_local(task.map(|r| {
            if let Err(e) = r {
                panic!("Error on spawned task: {:?}", e);
            }
        }))
        .unwrap();
}

#[test]
fn drop_import_client_after_disconnect() {
    let mut pool = futures::executor::LocalPool::new();
    let mut spawner = pool.spawner();
    let (mut client_rpc_system, server_rpc_system) = disconnector_setup();

    let client: test_capnp::bootstrap::Client =
        client_rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

    spawn(&mut spawner, client_rpc_system);

    let (tx, rx) = oneshot::channel::<()>();
    let rx = rx.map_err(crate::canceled_to_error);
    spawn(
        &mut spawner,
        futures::future::try_join(rx, server_rpc_system).map(|_| Ok(())),
    );

    pool.run_until(async move {
        client
            .test_interface_request()
            .send()
            .promise
            .await
            .unwrap();
        drop(tx);

        match client.test_interface_request().send().promise.await {
            Err(ref e) if e.kind == ::capnp::ErrorKind::Disconnected => (),
            Err(e) => panic!("wrong kind of error: {:?}", e),
            _ => panic!("Should have gotten a 'disconnected' error."),
        }

        // At one point, attempting to call again would cause a panic.
        match client.test_interface_request().send().promise.await {
            Err(ref e) if e.kind == ::capnp::ErrorKind::Disconnected => (),
            _ => panic!("Should have gotten a 'disconnected' error."),
        }

        drop(client);
    });
}

#[test]
fn disconnector_disconnects() {
    let mut pool = futures::executor::LocalPool::new();
    let mut spawner = pool.spawner();
    let (mut client_rpc_system, server_rpc_system) = disconnector_setup();

    let client: test_capnp::bootstrap::Client =
        client_rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
    let disconnector: capnp_rpc::Disconnector<capnp_rpc::rpc_twoparty_capnp::Side> =
        client_rpc_system.get_disconnector();

    spawn(&mut spawner, client_rpc_system);

    let (tx, rx) = oneshot::channel::<()>();

    //send on tx when server_rpc_system exits
    spawn(
        &mut spawner,
        server_rpc_system.map(|x| {
            tx.send(()).expect("sending on tx");
            x
        }),
    );

    pool.run_until(async move {
        //make sure we can make an RPC system call
        client
            .test_interface_request()
            .send()
            .promise
            .await
            .unwrap();

        //disconnect from the server; comment this next line out to see the test fail
        disconnector.await.unwrap();

        rx.await.expect("rpc system should exit");

        //make sure we can't use client any more (because the server is disconnected)
        match client.test_interface_request().send().promise.await {
            Err(ref e) if e.kind == ::capnp::ErrorKind::Disconnected => (),
            _ => panic!("Should have gotten a 'disconnected' error."),
        }
    });
}

#[test]
fn disconnector_disconnects_2() {
    let mut pool = futures::executor::LocalPool::new();
    let mut spawner = pool.spawner();
    let (mut client_rpc_system, server_rpc_system) = disconnector_setup();

    // Grab the disconnector before calling bootstrap().
    // At one point, this caused the disconnector to not work.
    let disconnector: capnp_rpc::Disconnector<capnp_rpc::rpc_twoparty_capnp::Side> =
        client_rpc_system.get_disconnector();

    let client: test_capnp::bootstrap::Client =
        client_rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

    spawn(&mut spawner, client_rpc_system);

    let (tx, rx) = oneshot::channel::<()>();

    //send on tx when server_rpc_system exits
    spawn(
        &mut spawner,
        server_rpc_system.map(|x| {
            tx.send(()).expect("sending on tx");
            x
        }),
    );

    pool.run_until(async move {
        //make sure we can make an RPC system call
        client
            .test_interface_request()
            .send()
            .promise
            .await
            .unwrap();

        //disconnect from the server; comment this next line out to see the test fail
        disconnector.await.unwrap();

        rx.await.expect("rpc system should exit");

        //make sure we can't use client any more (because the server is disconnected)
        match client.test_interface_request().send().promise.await {
            Err(ref e) if e.kind == ::capnp::ErrorKind::Disconnected => (),
            _ => panic!("Should have gotten a 'disconnected' error."),
        }
    });
}

/// Sets up a test_capnp::bootstrap capability on the remote side of a
/// two-party RPC connection and provides a local reference to it, along
/// with a handle that supports spawning of tasks.
fn rpc_top_level<F, G>(main: F)
where
    F: FnOnce(futures::executor::LocalSpawner, test_capnp::bootstrap::Client) -> G,
    F: Send + 'static,
    G: Future<Output = Result<(), Error>> + 'static,
{
    let mut pool = futures::executor::LocalPool::new();
    let mut spawner = pool.spawner();
    let (client_writer, server_reader) = async_byte_channel::channel();
    let (server_writer, client_reader) = async_byte_channel::channel();

    let join_handle = std::thread::spawn(move || {
        let network = Box::new(twoparty::VatNetwork::new(
            server_reader,
            server_writer,
            rpc_twoparty_capnp::Side::Server,
            Default::default(),
        ));

        let bootstrap: test_capnp::bootstrap::Client = capnp_rpc::new_client(impls::Bootstrap);
        let rpc_system = RpcSystem::new(network, Some(bootstrap.client));
        futures::executor::block_on(rpc_system).unwrap();
    });

    let network = Box::new(twoparty::VatNetwork::new(
        client_reader,
        client_writer,
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));

    let mut rpc_system = RpcSystem::new(network, None);
    let client: test_capnp::bootstrap::Client =
        rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

    let disconnector = rpc_system.get_disconnector();
    spawn(&mut spawner, rpc_system);
    pool.run_until(main(spawner, client)).unwrap();

    // Need to explicitly disconnect. Otherwise the spawned task will stick around.
    // If we were using tokio::task::LocalSet, this would not be necessary, as dropping
    // the LocalSet would drop all tasks spawned to it.
    pool.run_until(disconnector).unwrap();
    join_handle.join().unwrap();
}

/// Like rpc_top_level(), but sets up the bootstrap::Client as a local capability,
/// i.e. not on the other side of an RPC connection.
fn local_top_level<F, G>(main: F)
where
    F: FnOnce(futures::executor::LocalSpawner, test_capnp::bootstrap::Client) -> G,
    G: Future<Output = Result<(), Error>> + 'static,
{
    let mut pool = futures::executor::LocalPool::new();
    let spawner = pool.spawner();
    let client: test_capnp::bootstrap::Client = capnp_rpc::new_client(impls::Bootstrap);
    pool.run_until(main(spawner, client)).unwrap();
}

/// Runs both rpc_top_level() and local_top_level() on the function `main`.
fn rpc_and_local_top_level<F, G>(main: F)
where
    F: FnOnce(futures::executor::LocalSpawner, test_capnp::bootstrap::Client) -> G,
    F: Send + 'static + Clone,
    G: Future<Output = Result<(), Error>> + 'static,
{
    rpc_top_level(main.clone());
    local_top_level(main);
}

#[test]
fn do_nothing() {
    rpc_top_level(|_spawner, _client| async { Ok(()) });
}

#[test]
fn basic_rpc_calls() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_interface_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let mut request1 = client.foo_request();
        request1.get().set_i(123);
        request1.get().set_j(true);
        let promise1 = request1.send();

        let request3 = client.bar_request();
        let promise3 = request3.send().promise.then(|result| {
            // We expect this call to fail.
            match result {
                Ok(_) => Promise::err(Error::failed("expected bar() to fail".to_string())),
                Err(_) => Promise::ok(()),
            }
        });

        // An underestimate must still allow the full params to reach the server.
        let mut request2 = client.baz_request_with_size_hint(capnp::MessageSize::words(0));

        crate::test_util::init_test_message(request2.get().get_s()?);
        let promise2 = request2.send();

        let response1 = promise1.promise.await?;

        if response1.get()?.get_x()? != "foo" {
            return Err(Error::failed("expected X to equal 'foo'".to_string()));
        }

        promise2.promise.await?;
        promise3.await?;
        Ok(())
    });
}

#[test]
fn basic_pipelining() {
    rpc_and_local_top_level(|_spawner, client| async move {
        let response = client.test_pipeline_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let mut request = client.get_cap_request();
        request.get().set_n(234);
        let server = impls::TestInterface::new();
        let chained_call_count = server.get_call_count();
        request.get().set_in_cap(capnp_rpc::new_client(server));

        let promise = request.send();

        // This is just here to check that code generation for pipelines
        // inside of groups works correctly.
        let _ = promise.pipeline.get_out_box().get_foo().get_cap_in_group();

        let mut pipeline_request = promise.pipeline.get_out_box().get_cap().foo_request();
        pipeline_request.get().set_i(321);
        let pipeline_promise = pipeline_request.send();

        let pipeline_request2 = {
            let extends_client = crate::test_capnp::test_extends::Client {
                client: promise.pipeline.get_out_box().get_cap().client,
            };
            extends_client.grault_request()
        };
        let pipeline_promise2 = pipeline_request2.send();

        drop(promise); // Just to be annoying, drop the original promise.

        if chained_call_count.get() != 0 {
            return Err(Error::failed(
                "expected chained_call_count to equal 0".to_string(),
            ));
        }

        let response = pipeline_promise.promise.await?;

        if response.get()?.get_x()? != "bar" {
            return Err(Error::failed("expected x to equal 'bar'".to_string()));
        }

        let response2 = pipeline_promise2.promise.await?;
        crate::test_util::CheckTestMessage::check_test_message(response2.get()?);
        assert_eq!(chained_call_count.get(), 1);
        Ok(())
    });
}

#[test]
fn pipelining_return_null() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_pipeline_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let request = client.get_null_cap_request();
        let cap = request.send().pipeline.get_cap();
        match cap.foo_request().send().promise.await {
            Err(ref e) => {
                if e.extra()
                    .contains("Pipeline call on a request that returned no capabilities")
                {
                    Ok(())
                } else {
                    Err(Error::failed(format!(
                        "Should have gotten null capability error. Instead got {e:?}"
                    )))
                }
            }
            Ok(_) => Err(Error::failed(
                "Should have gotten null capability error.".to_string(),
            )),
        }
    });
}

#[test]
fn null_capability() {
    let mut message = ::capnp::message::Builder::new_default();
    let root: crate::test_capnp::test_all_types::Builder = message.get_root().unwrap();

    // In capnproto-c++, this would return a BrokenCap. Here, it returns a decode error.
    // Would it be worthwhile to try to match the C++ behavior here? We would need something
    // like the BrokenCapFactory singleton.
    assert!(root.get_interface_field().is_err());
}

struct WaitNTicks {
    remaining: u32,
}

impl WaitNTicks {
    fn new(n: u32) -> Self {
        Self { remaining: n }
    }
}

impl Future for WaitNTicks {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if self.remaining > 0 {
            self.remaining -= 1;
            cx.waker().wake_by_ref(); // Wake up the task again
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    }
}

#[test]
fn set_pipeline() {
    use std::cell::Cell;
    use std::rc::Rc;
    rpc_and_local_top_level(|mut spawner, client| async move {
        let response = client.test_pipeline_request().send().promise.await?;
        let client = response.get()?.get_cap()?;
        let capnp::capability::RemotePromise { promise, pipeline } =
            client.get_cap_pipeline_only_request().send();
        let promise_completed = Rc::new(Cell::new(false));
        let promise_completed2 = promise_completed.clone();
        spawn(
            &mut spawner,
            promise.map(move |_| {
                promise_completed2.set(true);
                Ok(())
            }),
        );

        let mut pipeline_request = pipeline.get_out_box().get_cap().foo_request();
        pipeline_request.get().set_i(321);
        let pipeline_promise = pipeline_request.send().promise;

        let pipeline_request2 = pipeline
            .get_out_box()
            .get_cap()
            .cast_to::<test_capnp::test_extends::Client>()
            .grault_request();
        let pipeline_promise2 = pipeline_request2.send().promise;

        let response = pipeline_promise.await?;
        assert_eq!(response.get()?.get_x()?, "bar");

        let response2 = pipeline_promise2.await?;
        crate::test_util::CheckTestMessage::check_test_message(response2.get()?);

        // Give the original promise an opportunity to complete.
        WaitNTicks::new(5).await;

        // The original promise never completed.
        assert!(!promise_completed.get());
        Ok(())
    });
}

#[test]
fn release_simple() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let handle1 = client.get_handle_request().send().promise;
        let ::capnp::capability::RemotePromise { promise, pipeline } =
            client.get_handle_request().send();
        let handle2 = promise.await?.get()?.get_handle()?;

        let get_count_response = client.get_handle_count_request().send().promise.await?;
        if get_count_response.get()?.get_count() != 2 {
            return Err(Error::failed(
                "expected handle count to equal 2".to_string(),
            ));
        }

        drop(handle1);

        let get_count_response = client.get_handle_count_request().send().promise.await?;
        if get_count_response.get()?.get_count() != 1 {
            return Err(Error::failed(
                "expected handle count to equal 1".to_string(),
            ));
        }

        drop(handle2);

        let get_count_response = client.get_handle_count_request().send().promise.await?;
        if get_count_response.get()?.get_count() != 1 {
            return Err(Error::failed(
                "expected handle count to equal 1".to_string(),
            ));
        }

        drop(pipeline);

        let get_count_response = client.get_handle_count_request().send().promise.await?;
        if get_count_response.get()?.get_count() != 0 {
            return Err(Error::failed(
                "expected handle count to equal 0".to_string(),
            ));
        }

        Ok(())
    });
}

/*
#[test]
fn release_on_cancel() {
    rpc_top_level(|mut exec, client| {
        let response = exec.run_until(client.test_more_stuff_request().send().promise)?;
        let client = response.get()?.get_cap()?;

        let promise = client.get_handle_request().send();

        // If the server receives cancellation too early, it won't even return a capability in the
        // results, it will just return "canceled". We want to emulate the case where the return message
        // and the cancel (finish) message cross paths.

        // TODO Verify that this is actually testing what we're interested in.

        core.turn(Some(::std::time::Duration::from_millis(1)));
        core.turn(Some(::std::time::Duration::from_millis(1)));

        drop(promise);

        for _ in 0..16 {
            core.turn(Some(::std::time::Duration::from_millis(1)));
        }

        let get_count_response = core.run(client.get_handle_count_request().send().promise)?;
        let handle_count = get_count_response.get()?.get_count();
        if handle_count != 0 {
            return Err(Error::failed(format!("handle count: expected 0, but got {}", handle_count)))
        }
        Ok(())
    });
}
*/

#[test]
fn promise_resolve() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let mut request = client.call_foo_request();
        let mut request2 = client.call_foo_when_resolved_request();

        let (paf_fulfiller, paf_promise) = oneshot::channel();
        let cap: crate::test_capnp::test_interface::Client =
            ::capnp_rpc::new_future_client(paf_promise.map_err(canceled_to_error));
        request.get().set_cap(cap.clone());
        request2.get().set_cap(cap);

        let promise = request.send().promise;
        let promise2 = request2.send().promise;

        // Make sure getCap() has been called on the server side by sending another call and waiting
        // for it.
        let client2 = crate::test_capnp::test_call_order::Client {
            client: client.clone().client,
        };
        let _response = client2.get_call_sequence_request().send().promise.await?;

        let server = impls::TestInterface::new();
        let _ = paf_fulfiller.send(capnp_rpc::new_client(server));

        let response = promise.await?;
        if response.get()?.get_s()? != "bar" {
            return Err(Error::failed("expected s to equal 'bar'".to_string()));
        }
        let response = promise2.await?;
        if response.get()?.get_s()? != "bar" {
            return Err(Error::failed("expected s to equal 'bar'".to_string()));
        }
        Ok(())
    });
}

#[test]
fn retain_and_release() {
    use std::cell::Cell;
    use std::rc::Rc;

    rpc_top_level(|mut spawner, client| async move {
        let (fulfiller, promise) = oneshot::channel::<()>();
        let destroyed = Rc::new(Cell::new(false));

        let (destroyed_done_sender, destroyed_done_receiver) = oneshot::channel::<()>();

        let destroyed1 = destroyed.clone();
        spawn(
            &mut spawner,
            promise.map_err(canceled_to_error).map(move |r| {
                r?;
                destroyed1.set(true);
                let _ = destroyed_done_sender.send(());
                Ok(())
            }),
        );

        {
            let response = client.test_more_stuff_request().send().promise.await?;
            let client = response.get()?.get_cap()?;

            {
                let mut request = client.hold_request();
                request
                    .get()
                    .set_cap(capnp_rpc::new_client(impls::TestCapDestructor::new(
                        fulfiller,
                    )));
                request.send().promise.await?;
            }

            let client1: crate::test_capnp::test_call_order::Client = client.clone().cast_to();

            let response = client1.get_call_sequence_request().send().promise.await?;
            if response.get()?.get_n() != 1 {
                return Err(Error::failed("N should equal 1".to_string()));
            }

            if destroyed.get() {
                return Err(Error::failed("shouldn't be destroyed yet".to_string()));
            }

            // We can ask it to call the held capability.
            let response = client.call_held_request().send().promise.await?;
            if response.get()?.get_s()? != "bar" {
                return Err(Error::failed("S should equal 'bar'".to_string()));
            }

            {
                // we can get the cap back from it.
                let response = client.get_held_request().send().promise.await?;
                let cap_copy = response.get()?.get_cap()?;

                // And call it, without any network communications.
                // (TODO: verify that no network communications happen here)
                {
                    let mut request = cap_copy.foo_request();
                    request.get().set_i(123);
                    request.get().set_j(true);
                    let response = request.send().promise.await?;
                    if response.get()?.get_x()? != "foo" {
                        return Err(Error::failed("X should equal 'foo'.".to_string()));
                    }
                }

                {
                    // We can send another copy of the same cap to another method, and it works.
                    let mut request = client.call_foo_request();
                    request.get().set_cap(cap_copy);
                    let response = request.send().promise.await?;
                    if response.get()?.get_s()? != "bar" {
                        return Err(Error::failed("S should equal 'bar'.".to_string()));
                    }
                }
            }

            // Give some time to settle.
            let response = client1.get_call_sequence_request().send().promise.await?;
            if response.get()?.get_n() != 5 {
                return Err(Error::failed("N should equal 5.".to_string()));
            }
            let response = client1.get_call_sequence_request().send().promise.await?;
            if response.get()?.get_n() != 6 {
                return Err(Error::failed("N should equal 6.".to_string()));
            }
            let response = client1.get_call_sequence_request().send().promise.await?;
            if response.get()?.get_n() != 7 {
                return Err(Error::failed("N should equal 7.".to_string()));
            }

            if destroyed.get() {
                return Err(Error::failed("haven't released it yet".to_string()));
            }
        }

        destroyed_done_receiver.map_err(canceled_to_error).await?;
        if !destroyed.get() {
            return Err(Error::failed("should be destroyed now".to_string()));
        }

        Ok(())
    });
}

#[test]
fn cancel_releases_params() {
    use std::cell::Cell;
    use std::rc::Rc;

    rpc_top_level(|mut spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let (fulfiller, promise) = oneshot::channel::<()>();
        let destroyed = Rc::new(Cell::new(false));

        let (destroyed_done_sender, destroyed_done_receiver) = oneshot::channel::<()>();

        let destroyed1 = destroyed.clone();
        spawn(
            &mut spawner,
            promise.map_err(canceled_to_error).map(move |r| {
                r?;
                destroyed1.set(true);
                let _ = destroyed_done_sender.send(());
                Ok(())
            }),
        );

        {
            let mut request = client.never_return_request();
            request
                .get()
                .set_cap(capnp_rpc::new_client(impls::TestCapDestructor::new(
                    fulfiller,
                )));

            {
                let _response_promise = request.send();

                // Allow some time to settle.

                let client: crate::test_capnp::test_call_order::Client = client.cast_to();
                let response = client.get_call_sequence_request().send().promise.await?;
                if response.get()?.get_n() != 1 {
                    return Err(Error::failed("N should equal 1.".to_string()));
                }
                let response = client.get_call_sequence_request().send().promise.await?;
                if response.get()?.get_n() != 2 {
                    return Err(Error::failed("N should equal 2.".to_string()));
                }
                if destroyed.get() {
                    return Err(Error::failed("Shouldn't be destroyed yet.".to_string()));
                }
            }
        }

        destroyed_done_receiver.map_err(canceled_to_error).await?;
        if !destroyed.get() {
            return Err(Error::failed("The cap should be released now.".to_string()));
        }

        Ok(())
    });
}

#[test]
fn dont_hold() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let (fulfiller, promise) = oneshot::channel();
        let cap: crate::test_capnp::test_interface::Client =
            ::capnp_rpc::new_future_client(promise.map_err(canceled_to_error));

        let mut request = client.dont_hold_request();
        request.get().set_cap(cap.clone());

        request
            .send()
            .promise
            .and_then(move |_response| {
                let mut request = client.dont_hold_request();
                request.get().set_cap(cap.clone());
                request.send().promise.and_then(move |_| {
                    drop(fulfiller);
                    Promise::ok(())
                })
            })
            .await
    });
}

fn get_call_sequence(
    client: &crate::test_capnp::test_call_order::Client,
    expected: u32,
) -> ::capnp::capability::RemotePromise<
    crate::test_capnp::test_call_order::get_call_sequence_results::Owned,
> {
    let mut req = client.get_call_sequence_request();
    req.get().set_expected(expected);
    req.send()
}

#[test]
fn embargo_success() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let server = crate::impls::TestCallOrder::new();

        let client2: crate::test_capnp::test_call_order::Client = client.clone().cast_to();
        let early_call = client2.get_call_sequence_request().send();
        drop(client2);

        let mut echo_request = client.echo_request();
        echo_request.get().set_cap(capnp_rpc::new_client(server));
        let echo = echo_request.send();

        let pipeline = echo.pipeline.get_cap();

        let call0 = get_call_sequence(&pipeline, 0);
        let call1 = get_call_sequence(&pipeline, 1);

        early_call.promise.await?;

        let call2 = get_call_sequence(&pipeline, 2);

        let _resolved = echo.promise.await?;

        let call3 = get_call_sequence(&pipeline, 3);
        let call4 = get_call_sequence(&pipeline, 4);
        let call5 = get_call_sequence(&pipeline, 5);

        futures::future::try_join_all(vec![
            call0.promise,
            call1.promise,
            call2.promise,
            call3.promise,
            call4.promise,
            call5.promise,
        ])
        .map(|responses| {
            for (counter, r) in responses?.into_iter().enumerate() {
                if counter != r.get()?.get_n() as usize {
                    return Err(Error::failed("calls arrived out of order".to_string()));
                }
            }
            Ok(())
        })
        .await
    });
}

#[test]
fn embargo_reflected() {
    let mut pool = futures::executor::LocalPool::new();
    let mut spawner = pool.spawner();

    let (client_writer, server_reader) = async_byte_channel::channel();
    let (server_writer, client_reader) = async_byte_channel::channel();

    let local_client: test_capnp::test_more_stuff::Client =
        capnp_rpc::new_client(impls::TestMoreStuff::new());
    let client_network = Box::new(twoparty::VatNetwork::new(
        client_reader,
        client_writer,
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let mut client_rpc = RpcSystem::new(client_network, Some(local_client.clone().client));
    let remote_server: test_capnp::test_more_stuff::Client =
        client_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);

    let local_server: test_capnp::test_more_stuff::Client =
        capnp_rpc::new_client(impls::TestMoreStuff::new());
    let server_network = Box::new(twoparty::VatNetwork::new(
        server_reader,
        server_writer,
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    ));
    let mut server_rpc = RpcSystem::new(server_network, Some(local_server.clone().client));
    let remote_client: test_capnp::test_more_stuff::Client =
        server_rpc.bootstrap(rpc_twoparty_capnp::Side::Client);

    spawn(&mut spawner, client_rpc);
    spawn(&mut spawner, server_rpc);

    // Helper: create a fresh TestCallOrder hosted on Server and import it onto Client.
    let import_dest_on_client =
        |remote_client: test_capnp::test_more_stuff::Client,
         local_client: test_capnp::test_more_stuff::Client| async move {
            let dest: test_capnp::test_call_order::Client =
                capnp_rpc::new_client(impls::TestCallOrder::new());
            let mut hold = remote_client.hold_request();
            hold.get().set_cap(dest.cast_to());
            hold.send().promise.await.unwrap();
            local_client
                .get_held_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap()
                .cast_to::<test_capnp::test_call_order::Client>()
        };

    pool.run_until(async move {
        // 1. Return containing a reflected receiverHosted descriptor.
        {
            let dest = import_dest_on_client(remote_client.clone(), local_client.clone()).await;

            let (fulfill_e, promise_e) = oneshot::channel();
            let cap_e: test_capnp::test_call_order::Client =
                capnp_rpc::new_future_client(promise_e.map_err(canceled_to_error));

            let mut echo_req = remote_server.echo_request();
            echo_req.get().set_cap(cap_e);
            let echo = echo_req.send();
            let pipeline = echo.pipeline.get_cap();

            let call0 = get_call_sequence(&pipeline, 0);
            let call1 = get_call_sequence(&pipeline, 1);
            assert!(fulfill_e.send(dest).is_ok());

            let _resolved = echo.promise.await.unwrap();
            let call2 = get_call_sequence(&pipeline, 2);
            let call3 = get_call_sequence(&pipeline, 3);

            let responses = futures::future::try_join_all(vec![
                call0.promise,
                call1.promise,
                call2.promise,
                call3.promise,
            ])
            .await
            .unwrap();
            for (expected, r) in responses.into_iter().enumerate() {
                assert_eq!(r.get().unwrap().get_n() as usize, expected);
            }
        }

        // 2. Resolve containing a reflected receiverHosted descriptor.
        {
            let dest = import_dest_on_client(remote_client.clone(), local_client.clone()).await;

            // Export `cap_e` from Client to Server -> `e_on_server`.
            let (fulfill_e, promise_e) = oneshot::channel();
            let cap_e: test_capnp::test_call_order::Client =
                capnp_rpc::new_future_client(promise_e.map_err(canceled_to_error));
            let mut hold_e = remote_server.hold_request();
            hold_e.get().set_cap(cap_e.cast_to());
            hold_e.send().promise.await.unwrap();
            let e_on_server: test_capnp::test_call_order::Client = local_server
                .get_held_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap()
                .cast_to();

            // Export `cap_p` from Server to Client -> `p_on_client`.
            let (fulfill_p, promise_p) = oneshot::channel();
            let cap_p: test_capnp::test_call_order::Client =
                capnp_rpc::new_future_client(promise_p.map_err(canceled_to_error));
            let mut hold_p = remote_client.hold_request();
            hold_p.get().set_cap(cap_p.cast_to());
            hold_p.send().promise.await.unwrap();
            let p_on_client: test_capnp::test_call_order::Client = local_client
                .get_held_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap()
                .cast_to();

            let call0 = get_call_sequence(&p_on_client, 0);
            let call1 = get_call_sequence(&p_on_client, 1);
            assert!(fulfill_e.send(dest).is_ok());
            assert!(fulfill_p.send(e_on_server).is_ok());

            p_on_client.client.when_resolved().await.unwrap();
            let call2 = get_call_sequence(&p_on_client, 2);
            let call3 = get_call_sequence(&p_on_client, 3);

            let responses = futures::future::try_join_all(vec![
                call0.promise,
                call1.promise,
                call2.promise,
                call3.promise,
            ])
            .await
            .unwrap();
            for (expected, r) in responses.into_iter().enumerate() {
                assert_eq!(r.get().unwrap().get_n() as usize, expected);
            }
        }

        // 3. Resolve containing a reflected receiverAnswer descriptor.
        {
            let dest = import_dest_on_client(remote_client.clone(), local_client.clone()).await;

            // Export `cap_p` from Server to Client -> `p_on_client`.
            let (fulfill_p, promise_p) = oneshot::channel();
            let cap_p: test_capnp::test_call_order::Client =
                capnp_rpc::new_future_client(promise_p.map_err(canceled_to_error));
            let mut hold_p = remote_client.hold_request();
            hold_p.get().set_cap(cap_p.cast_to());
            hold_p.send().promise.await.unwrap();
            let p_on_client: test_capnp::test_call_order::Client = local_client
                .get_held_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap()
                .cast_to();

            // Hold `dest` in `local_client` so `remote_client.get_held()` returns `dest`.
            let mut hold_dest = local_client.hold_request();
            hold_dest.get().set_cap(dest.cast_to());
            hold_dest.send().promise.await.unwrap();

            let call0 = get_call_sequence(&p_on_client, 0);
            let call1 = get_call_sequence(&p_on_client, 1);
            let answer_from_client = remote_client.get_held_request().send();
            assert!(
                fulfill_p
                    .send(answer_from_client.pipeline.get_cap().cast_to())
                    .is_ok()
            );

            p_on_client.client.when_resolved().await.unwrap();
            let call2 = get_call_sequence(&p_on_client, 2);
            let call3 = get_call_sequence(&p_on_client, 3);

            let responses = futures::future::try_join_all(vec![
                call0.promise,
                call1.promise,
                call2.promise,
                call3.promise,
            ])
            .await
            .unwrap();
            for (expected, r) in responses.into_iter().enumerate() {
                assert_eq!(r.get().unwrap().get_n() as usize, expected);
            }
            answer_from_client.promise.await.unwrap();
        }
    });
}

async fn expect_promise_throws<T>(promise: Promise<T, Error>) -> Result<(), Error> {
    let r = promise.await;
    match r {
        Ok(_) => Err(Error::failed("expected promise to fail".to_string())),
        Err(_) => Ok(()),
    }
}

#[test]
fn embargo_error() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let (fulfiller, promise) = oneshot::channel();
        let cap: crate::test_capnp::test_call_order::Client =
            ::capnp_rpc::new_future_client(promise.map_err(canceled_to_error));

        let client2: crate::test_capnp::test_call_order::Client = client.clone().cast_to();
        let early_call = client2.get_call_sequence_request().send();
        drop(client2);

        let mut echo_request = client.echo_request();
        echo_request.get().set_cap(cap);
        let echo = echo_request.send();

        let pipeline = echo.pipeline.get_cap();

        let call0 = get_call_sequence(&pipeline, 0);
        let call1 = get_call_sequence(&pipeline, 1);

        early_call.promise.await?;

        let call2 = get_call_sequence(&pipeline, 2);

        let _resolved = echo.promise.await;

        let call3 = get_call_sequence(&pipeline, 3);
        let call4 = get_call_sequence(&pipeline, 4);
        let call5 = get_call_sequence(&pipeline, 5);

        drop(fulfiller);

        expect_promise_throws(call0.promise).await?;
        expect_promise_throws(call1.promise).await?;
        expect_promise_throws(call2.promise).await?;
        expect_promise_throws(call3.promise).await?;
        expect_promise_throws(call4.promise).await?;
        expect_promise_throws(call5.promise).await?;
        Ok(())
    });
}

#[test]
fn echo_destruction() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let (fulfiller, promise) = oneshot::channel();
        let cap: crate::test_capnp::test_call_order::Client =
            ::capnp_rpc::new_future_client(promise.map_err(canceled_to_error));

        let client2: crate::test_capnp::test_call_order::Client = client.clone().cast_to();
        let early_call = client2.get_call_sequence_request().send();
        drop(client2);

        let mut echo_request = client.echo_request();
        echo_request.get().set_cap(cap);
        let echo = echo_request.send();

        let pipeline = echo.pipeline.get_cap();

        early_call
            .promise
            .and_then(move |_early_call_response| {
                let _ = get_call_sequence(&pipeline, 2);
                echo.promise.and_then(move |_echo_response| {
                    drop(fulfiller);
                    Promise::ok(())
                })
            })
            .await
    })
}

#[test]
fn local_client_call_not_immediate() {
    let server = crate::impls::TestInterface::new();
    let call_count = server.get_call_count();
    assert_eq!(call_count.get(), 0);
    let client: crate::test_capnp::test_interface::Client = capnp_rpc::new_client(server);
    let mut req = client.foo_request();
    req.get().set_i(123);
    req.get().set_j(true);
    let remote_promise = req.send();

    // Hm... do we actually care about this?
    assert_eq!(call_count.get(), 0);

    let _ = futures::executor::block_on(remote_promise.promise);
    assert_eq!(call_count.get(), 1);
}

#[test]
fn local_client_send_cap() {
    let server1 = crate::impls::TestMoreStuff::new();
    let server2 = crate::impls::TestInterface::new();
    let client1: crate::test_capnp::test_more_stuff::Client = capnp_rpc::new_client(server1);
    let client2 = capnp_rpc::new_client(server2);

    let mut req = client1.call_foo_request();
    req.get().set_cap(client2);
    let response = futures::executor::block_on(req.send().promise).unwrap();
    assert_eq!(response.get().unwrap().get_s().unwrap(), "bar");
}

#[test]
fn local_client_return_cap() {
    let server = crate::impls::Bootstrap;
    let client: crate::test_capnp::bootstrap::Client = capnp_rpc::new_client(server);
    let response =
        futures::executor::block_on(client.test_interface_request().send().promise).unwrap();
    let client1 = response.get().unwrap().get_cap().unwrap();

    let mut request = client1.foo_request();
    request.get().set_i(123);
    request.get().set_j(true);
    let response1 = futures::executor::block_on(request.send().promise).unwrap();
    assert_eq!(response1.get().unwrap().get_x().unwrap(), "foo");
}

#[test]
fn capability_list() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let server1 = crate::impls::TestInterface::new();
        let call_count1 = server1.get_call_count();
        assert_eq!(call_count1.get(), 0);
        let client1: crate::test_capnp::test_interface::Client = capnp_rpc::new_client(server1);

        let server2 = crate::impls::TestInterface::new();
        let call_count2 = server2.get_call_count();
        assert_eq!(call_count2.get(), 0);
        let client2: crate::test_capnp::test_interface::Client = capnp_rpc::new_client(server2);

        let mut request = client.call_each_capability_request();
        {
            let mut caps = request.get().init_caps(2);
            caps.set(0, client1.client.hook);
            caps.set(1, client2.client.hook);
        }
        request.send().promise.await?;
        assert_eq!(call_count1.get(), 1);
        assert_eq!(call_count2.get(), 1);
        Ok(())
    })
}

#[test]
fn capability_server_set() {
    use crate::impls;
    use crate::test_capnp::test_interface;
    use capnp_rpc::CapabilityServerSet;
    let mut set1: CapabilityServerSet<impls::TestInterface, test_interface::Client> =
        CapabilityServerSet::new();
    let mut set2: CapabilityServerSet<impls::TestInterface, test_interface::Client> =
        CapabilityServerSet::new();

    let client_standalone = capnp_rpc::new_client(impls::TestInterface::new());

    let own_server1 = impls::TestInterface::new();
    let own_server1_counter = own_server1.get_call_count();
    let client1 = set1.new_client(own_server1);

    let own_server2 = impls::TestInterface::new();
    let own_server2_counter = own_server2.get_call_count();
    let client2 = set2.new_client(own_server2);

    // gc() doesn't remove valid entries
    set1.gc();
    set2.gc();

    // Getting the local server using the correct set works.
    let own_server1_again = futures::executor::block_on(set1.get_local_server(&client1)).unwrap();
    assert_eq!(
        own_server1_again.get_call_count().as_ptr(),
        own_server1_counter.as_ptr()
    );

    let own_server2_again = futures::executor::block_on(set2.get_local_server(&client2)).unwrap();
    assert_eq!(
        own_server2_again.get_call_count().as_ptr(),
        own_server2_counter.as_ptr()
    );

    // Getting the local server using the wrong set doesn't work.
    assert!(futures::executor::block_on(set1.get_local_server(&client2)).is_none());
    assert!(futures::executor::block_on(set2.get_local_server(&client1)).is_none());
    assert!(futures::executor::block_on(set1.get_local_server(&client_standalone)).is_none());
    assert!(futures::executor::block_on(set2.get_local_server(&client_standalone)).is_none());

    // Also works if the client is a promise.
    let (fulfiller, promise) = oneshot::channel();
    let client_promise: test_interface::Client =
        ::capnp_rpc::new_future_client(promise.map_err(canceled_to_error));

    let client_promise2: test_interface::Client = client_promise.clone();

    let (error_fulfiller, error_promise) = oneshot::channel();
    let error_promise: test_interface::Client =
        ::capnp_rpc::new_future_client(error_promise.map_err(canceled_to_error));

    assert!(fulfiller.send(client1).is_ok());
    let own_server1_again2 =
        futures::executor::block_on(set1.get_local_server(&client_promise)).unwrap();
    assert_eq!(
        own_server1_again2.get_call_count().as_ptr(),
        own_server1_counter.as_ptr()
    );

    // Wrong set; returns None.
    assert!(futures::executor::block_on(set2.get_local_server(&client_promise2)).is_none());

    drop(error_fulfiller);
    assert!(futures::executor::block_on(set1.get_local_server(&error_promise)).is_none());
}

#[test]
fn capability_server_set_rpc() {
    rpc_top_level(|_spawner, client| async move {
        let response1 = client
            .test_capability_server_set_request()
            .send()
            .promise
            .await?;
        let client1 = response1.get()?.get_cap()?;

        let response2 = client
            .test_capability_server_set_request()
            .send()
            .promise
            .await?;
        let client2 = response2.get()?.get_cap()?;

        let handle1 = client1.create_handle_request().send().pipeline.get_handle();
        let handle2 = client2.create_handle_request().send().pipeline.get_handle();

        // client 1 owns handle 1
        let mut check_request1 = client1.check_handle_request();
        check_request1.get().set_handle(handle1.clone());
        let check_response1 = check_request1.send().promise.await?;
        assert_eq!(true, check_response1.get()?.get_is_ours());

        // client 1 does not own handle 2
        let mut check_request2 = client1.check_handle_request();
        check_request2.get().set_handle(handle2.clone());
        let check_response2 = check_request2.send().promise.await?;
        assert_eq!(false, check_response2.get()?.get_is_ours());

        Ok(())
    })
}

#[test]
fn basic_streaming() {
    rpc_and_local_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;
        let response = client.get_test_streaming_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        const EACH: u32 = 10;
        const ITERS: u32 = 100;
        for _ in 0..ITERS {
            let mut request = client.do_stream_i_request();
            request.get().set_i(EACH);
            request.send().await?;
        }

        let r = client.finish_stream_request().send().promise.await?;
        let results = r.get()?;
        assert_eq!(results.get_total_i(), ITERS * EACH);
        Ok(())
    });
}

#[test]
fn finish_stream_observes_all_streaming_writes() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;
        let response = client
            .get_delaying_test_streaming_request()
            .send()
            .promise
            .await?;
        let client = response.get()?.get_cap()?;

        const EACH: u32 = 10;
        const ITERS: u32 = 4;

        let writes = (0..ITERS).map(|_| {
            let mut req = client.do_stream_i_request();
            req.get().set_i(EACH);
            req.send()
        });
        let writes = futures::future::try_join_all(writes);
        let finish = client.finish_stream_request().send().promise;

        let (_, response) = futures::future::try_join(writes, finish).await?;
        let total = response.get()?.get_total_i();
        assert_eq!(
            total,
            ITERS * EACH,
            "finish_stream observed {total}, expected {}",
            ITERS * EACH
        );
        Ok(())
    });
}

#[test]
fn basic_streaming_on_pipeline() {
    rpc_and_local_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().pipeline;
        let client = response.get_cap();
        let response = client.get_test_streaming_request().send().pipeline;
        let client = response.get_cap();

        const EACH: u32 = 3;
        const ITERS: u32 = 1000;
        for _ in 0..ITERS {
            let mut request = client.do_stream_i_request();
            request.get().set_i(EACH);
            request.send().await?;
        }

        let r = client.finish_stream_request().send().promise.await?;
        let results = r.get()?;
        assert_eq!(results.get_total_i(), ITERS * EACH);
        Ok(())
    });
}

#[test]
fn stream_error_gets_reported() {
    rpc_and_local_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;
        let response = client.get_test_streaming_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let mut request = client.do_stream_i_request();
        request.get().set_throw_error(true);

        let _ = request.send().await;

        let r = client.finish_stream_request().send().promise.await;
        let Err(e) = r else {
            panic!("expected error");
        };
        assert!(e.to_string().contains("throw requested"));
        Ok(())
    });
}

#[test]
fn promise_resolve_twice() {
    rpc_top_level(|_spawner, client| async move {
        let response1 = client.test_promise_resolve_request().send().promise.await?;
        let client1 = response1.get()?.get_cap()?;

        let response = client1.foo_request().send().promise.await?;
        let resolver = response.get()?.get_resolver()?;

        resolver
            .resolve_to_another_promise_request()
            .send()
            .promise
            .await?;

        resolver.resolve_to_cap_request().send().promise.await?;

        let cap = response.get()?.get_cap()?;
        let mut request = cap.foo_request();
        request.get().set_i(123);
        request.get().set_j(true);
        let response2 = request.send().promise.await?;
        let x = response2.get()?.get_x()?.to_str()?;
        assert_eq!(x, "foo");
        Ok(())
    });
}

#[test]
fn get_self() {
    rpc_and_local_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let client = response.get()?.get_cap()?;
        let response = client.get_test_self_request().send().promise.await?;
        let client = response.get()?.get_cap()?;

        let response1 = client.foo_request().send().promise.await?;

        assert_eq!(response1.get()?.get_x(), 1);

        let response2 = client.get_self_request().send().promise.await?;
        let client2 = response2.get()?.get_cap()?;

        // `client` and `client2` point to the same underlying object.

        let response3 = client2.foo_request().send().promise.await?;
        assert_eq!(response3.get()?.get_x(), 2);

        let response4 = client.foo_request().send().promise.await?;
        assert_eq!(response4.get()?.get_x(), 3);

        Ok(())
    });
}

#[test]
fn broken_cap_returns_supplied_error() {
    let error = Error::failed("membrane denied access".to_string());

    futures::executor::block_on(async move {
        // A broken capability, cast to a concrete interface type.
        let client = test_capnp::test_interface::Client {
            client: capnp_rpc::new_broken_cap(error.clone()),
        };

        // A direct method call fails with the supplied error.
        let e = client.foo_request().send().promise.await.err().unwrap();
        assert_eq!(e.extra(), error.extra());

        // Pipelined access through a broken call also fails with the error.
        let pipeline_client = test_capnp::test_pipeline::Client {
            client: capnp_rpc::new_broken_cap(error.clone()),
        };
        let promise = pipeline_client.get_cap_request().send();
        let pipelined_cap = promise.pipeline.get_out_box().get_cap();
        let e = pipelined_cap
            .foo_request()
            .send()
            .promise
            .await
            .err()
            .unwrap();
        assert_eq!(e.extra(), error.extra());
    });
}

#[test]
fn reimport_then_resend_does_not_poison_downcast_map() {
    // Regression test: receiving a senderHosted descriptor for an import we
    // already hold used to construct a second wrapper `Client`, overwriting
    // the client_downcast_map entry keyed by the shared inner ImportClient.
    // Dropping that duplicate then left a dead weak in the map, and the next
    // outgoing message carrying the ORIGINAL client panicked in
    // write_descriptor (`Client::from_ptr` returned None -> unreachable!()).
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let more_stuff = response.get()?.get_cap()?;

        // Re-import the same server-hosted cap: echoing it back makes the
        // server return its own capability, so the response carries the same
        // export id and import() runs again for an id we already hold. The
        // duplicate wrapper is dropped at the end of this block.
        {
            let mut echo = more_stuff.echo_request();
            echo.get().set_cap(more_stuff.clone().cast_to());
            let resp = echo.send().promise.await?;
            let _dup: crate::test_capnp::test_call_order::Client = resp.get()?.get_cap()?;
        }

        // Sending the original client again must not panic.
        let mut echo = more_stuff.echo_request();
        echo.get().set_cap(more_stuff.clone().cast_to());
        echo.send().promise.await?;
        Ok(())
    });
}

#[test]
fn method_throws_exception_with_detail() {
    rpc_top_level(|_spawner, client| async move {
        let response = client.test_more_stuff_request().send().promise.await?;
        let more_stuff = response.get()?.get_cap()?;

        let err = more_stuff
            .throw_exception_with_detail_request()
            .send()
            .promise
            .await
            .err()
            .expect("expected exception");
        assert_eq!(err.kind, ::capnp::ErrorKind::Failed);
        assert_eq!(err.extra(), "remote exception: test exception");
        assert_eq!(err.get_detail(1), Some(&b"foo"[..]));
        assert_eq!(err.get_detail(2), Some(&b"bar"[..]));
        assert_eq!(err.get_detail(3), None);
        Ok(())
    });
}

/// Wraps a capability and records the size hint of each call made on it.
struct HintRecordingHook {
    inner: Box<dyn capnp::private::capability::ClientHook>,
    hints: std::rc::Rc<std::cell::RefCell<Vec<Option<capnp::MessageSize>>>>,
}

impl capnp::private::capability::ClientHook for HintRecordingHook {
    fn add_ref(&self) -> Box<dyn capnp::private::capability::ClientHook> {
        Box::new(Self {
            inner: self.inner.add_ref(),
            hints: self.hints.clone(),
        })
    }
    fn new_call(
        &self,
        interface_id: u64,
        method_id: u16,
        size_hint: Option<capnp::MessageSize>,
    ) -> capnp::capability::Request<capnp::any_pointer::Owned, capnp::any_pointer::Owned> {
        self.hints.borrow_mut().push(size_hint);
        self.inner.new_call(interface_id, method_id, size_hint)
    }
    fn call(
        &self,
        interface_id: u64,
        method_id: u16,
        params: Box<dyn capnp::private::capability::ParamsHook>,
        results: Box<dyn capnp::private::capability::ResultsHook>,
    ) -> Promise<(), Error> {
        self.inner.call(interface_id, method_id, params, results)
    }
    fn get_brand(&self) -> usize {
        self.inner.get_brand()
    }
    fn get_ptr(&self) -> usize {
        self.inner.get_ptr()
    }
    fn get_resolved(&self) -> Option<Box<dyn capnp::private::capability::ClientHook>> {
        self.inner.get_resolved()
    }
    fn when_more_resolved(
        &self,
    ) -> Option<Promise<Box<dyn capnp::private::capability::ClientHook>, Error>> {
        self.inner.when_more_resolved()
    }
    fn when_resolved(&self) -> Promise<(), Error> {
        self.inner.when_resolved()
    }
}

#[test]
fn generated_request_size_hints() {
    let hints = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let server: test_capnp::test_interface::Client =
        capnp_rpc::new_client(impls::TestInterface::new());
    let hook: Box<dyn capnp::private::capability::ClientHook> = Box::new(HintRecordingHook {
        inner: server.client.hook,
        hints: hints.clone(),
    });
    let exact = |word_count| Some(capnp::MessageSize::words(word_count));

    let client = test_capnp::test_interface::Client::new(hook.add_ref());
    let _ = client.foo_request(); // (i :UInt32, j :Bool)
    let _ = client.bar_request(); // ()
    let _ = client.baz_request(); // (s :TestAllTypes)
    assert_eq!(hints.take(), [exact(1), exact(0), None]);

    let hint = capnp::MessageSize {
        word_count: 128,
        cap_count: 3,
    };
    let _ = client.baz_request_with_size_hint(hint);
    let _ = client.foo_request_with_size_hint(capnp::MessageSize::words(2));
    assert_eq!(hints.take(), [Some(hint), exact(2)]);

    let client = test_capnp::test_extends::Client::new(hook.add_ref());
    let _ = client.corge_request(); // TestAllTypes
    assert_eq!(hints.take(), [None]);

    // These requests are never sent, so the server's type does not matter.
    let client = test_capnp::test_streaming::Client::new(hook);
    let _ = client.do_stream_i_request(); // (i :UInt32, throwError :Bool) -> stream
    let _ = client.finish_stream_request(); // ()
    assert_eq!(hints.take(), [exact(1), exact(0)]);

    let _ = client.do_stream_i_request_with_size_hint(hint);
    assert_eq!(hints.take(), [Some(hint)]);
}
