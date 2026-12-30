// A normal Rust peer currently forwards with an ordinary call. Act as a peer
// that instead forwards back to us with Call.sendResultsTo.yourself.
use crate::test_capnp::{test_call_order, test_interface, test_more_stuff};
use capnp::capability::FromClientHook;
use capnp::traits::HasTypeId;
use capnp_rpc::rpc_capnp::{disembargo, message, message_target, return_};
use capnp_rpc::rpc_twoparty_capnp::Side;
use capnp_rpc::{Connection, RpcSystem, VatNetwork, twoparty};
use futures::{FutureExt, executor::LocalPool};

struct Peer {
    pool: LocalPool,
    connection: Box<dyn Connection<Side>>,
    incoming: capnp::capability::Promise<Option<Box<dyn capnp_rpc::IncomingMessage>>, capnp::Error>,
}

impl Peer {
    fn new(bootstrap: capnp::capability::Client) -> (Self, RpcSystem<Side>) {
        let (client_out, peer_in) = async_byte_channel::channel();
        let (peer_out, client_in) = async_byte_channel::channel();
        let mut network =
            twoparty::VatNetwork::new(peer_in, peer_out, Side::Server, Default::default());
        let pool = LocalPool::new();
        let mut connection = network.connect(Side::Client).unwrap();
        crate::spawn(&mut pool.spawner(), network.drive_until_shutdown());
        let network =
            twoparty::VatNetwork::new(client_in, client_out, Side::Client, Default::default());
        let rpc = RpcSystem::new(Box::new(network), Some(bootstrap));
        let incoming = connection.receive_incoming_message();
        (
            Self {
                pool,
                connection,
                incoming,
            },
            rpc,
        )
    }

    fn send(&mut self, build: impl FnOnce(message::Builder)) {
        let mut message = self.connection.new_outgoing_message(0);
        build(message.get_body().unwrap().init_as());
        let _ = message.send();
    }

    fn received(&mut self) -> Vec<Box<dyn capnp_rpc::IncomingMessage>> {
        self.pool.run_until_stalled();
        let mut messages = Vec::new();
        while let Some(result) = (&mut self.incoming).now_or_never() {
            messages.push(result.unwrap().expect("peer disconnected"));
            self.incoming = self.connection.receive_incoming_message();
        }
        messages
    }

    fn forward(&mut self, id: u32, i: u32) {
        self.send(|msg| {
            let mut call = msg.init_call();
            call.set_question_id(id);
            call.set_interface_id(<test_interface::Client as HasTypeId>::TYPE_ID);
            call.set_method_id(0); // foo
            call.reborrow()
                .init_target()
                .init_promised_answer()
                .set_question_id(10);
            call.reborrow().get_send_results_to().set_yourself(());
            let mut params = call
                .init_params()
                .get_content()
                .init_as::<test_interface::foo_params::Builder>();
            params.set_i(i);
            params.set_j(true);
        });
    }

    fn pipelined_sequence(&mut self, answer_id: u32, question_id: u32) {
        self.send(|msg| {
            let mut call = msg.init_call();
            call.set_question_id(question_id);
            call.set_interface_id(<test_call_order::Client as HasTypeId>::TYPE_ID);
            call.set_method_id(0); // getCallSequence
            let mut target = call.init_target().init_promised_answer();
            target.set_question_id(answer_id);
            target.init_transform(1).get(0).set_get_pointer_field(0);
        });
    }

    fn call_foo(&mut self, id: u32, i: u32) {
        self.send(|msg| {
            let mut call = msg.init_call();
            call.set_question_id(id);
            call.set_interface_id(<test_interface::Client as HasTypeId>::TYPE_ID);
            call.set_method_id(0); // foo
            call.reborrow()
                .init_target()
                .init_promised_answer()
                .set_question_id(10);
            let mut params = call
                .init_params()
                .get_content()
                .init_as::<test_interface::foo_params::Builder>();
            params.set_i(i);
            params.set_j(true);
        });
    }

    // The answer ID and kind of each Return received.
    fn returns(&mut self) -> Vec<(u32, &'static str)> {
        let mut returns = Vec::new();
        for msg in &self.received() {
            if let message::Return(ret) = msg
                .get_body()
                .unwrap()
                .get_as::<message::Reader>()
                .unwrap()
                .which()
                .unwrap()
            {
                let ret = ret.unwrap();
                let kind = match ret.which().unwrap() {
                    return_::Results(_) => "results",
                    return_::Exception(_) => "exception",
                    return_::Canceled(()) => "canceled",
                    return_::ResultsSentElsewhere(()) => "resultsSentElsewhere",
                    _ => "other",
                };
                returns.push((ret.get_answer_id(), kind));
            }
        }
        returns
    }

    fn finish(&mut self, id: u32) {
        self.send(|msg| msg.init_finish().set_question_id(id));
    }

    fn check_ack(&mut self, id: u32) {
        let messages = self.received();
        let mut acks = 0;
        for msg in &messages {
            match msg
                .get_body()
                .unwrap()
                .get_as::<message::Reader>()
                .unwrap()
                .which()
                .unwrap()
            {
                message::Return(ret) => {
                    let ret = ret.unwrap();
                    assert_eq!(ret.get_answer_id(), id);
                    assert!(!ret.get_release_param_caps());
                    assert!(matches!(
                        ret.which().unwrap(),
                        return_::ResultsSentElsewhere(())
                    ));
                    acks += 1;
                }
                message::Finish(_) => (), // independent outgoing question
                _ => panic!("unexpected RPC message"),
            }
        }
        assert_eq!(acks, 1);
    }
}

#[test]
fn redirected_calls_complete_and_release_their_answer_ids() {
    // Keep the callback unresolved until its answer ID has been finished. The
    // original caller must still own enough of the computation to get its result.
    let (release, gate) = futures::channel::oneshot::channel::<()>();
    let mut release = Some(release);
    let server: test_interface::Client = capnp_rpc::new_future_client(async move {
        gate.await.map_err(crate::canceled_to_error)?;
        Ok(capnp_rpc::new_client(crate::impls::TestInterface::new()))
    });
    let (mut peer, mut rpc) = Peer::new(server.client);
    let remote: test_interface::Client = rpc.bootstrap(Side::Server);
    crate::spawn(&mut peer.pool.spawner(), rpc);
    peer.send(|msg| msg.init_bootstrap().set_question_id(10));
    peer.received();

    // Abandon an unclaimed result first. Every round reuses this same forwarded ID.
    let forwarded = 11;
    peer.forward(forwarded, 123);
    peer.finish(forwarded);
    peer.check_ack(forwarded);

    for (cancel, i) in [(true, 123), (false, 123), (false, 456)] {
        let mut response = Some(remote.foo_request().send().promise);
        let calls = peer.received();
        let original = calls
            .iter()
            .find_map(|msg| {
                match msg
                    .get_body()
                    .unwrap()
                    .get_as::<message::Reader>()
                    .unwrap()
                    .which()
                    .unwrap()
                {
                    message::Call(call) => Some(call.unwrap().get_question_id()),
                    _ => None,
                }
            })
            .expect("outgoing call");
        if cancel {
            drop(response.take());
        }
        peer.forward(forwarded, i);
        peer.send(|msg| {
            let mut ret = msg.init_return();
            ret.set_answer_id(original);
            ret.set_take_from_other_question(forwarded);
        });
        peer.finish(forwarded);
        peer.check_ack(forwarded);
        if let Some(mut response) = response {
            if let Some(release) = release.take() {
                assert!((&mut response).now_or_never().is_none());
                release.send(()).unwrap();
                peer.pool.run_until_stalled();
            }
            let result = response.now_or_never().expect("redirected call stalled");
            if i == 123 {
                assert_eq!(result.unwrap().get().unwrap().get_x().unwrap(), "foo");
            } else {
                assert_eq!(result.err().unwrap().extra(), "expected i to equal 123");
            }
        }
    }
}

#[test]
fn embargo_reflected_redirected_return() {
    let server: test_more_stuff::Client = capnp_rpc::new_client(crate::impls::TestMoreStuff::new());
    let (mut peer, mut rpc) = Peer::new(server.client);
    let remote: test_more_stuff::Client = rpc.bootstrap(Side::Server);
    crate::spawn(&mut peer.pool.spawner(), rpc);

    // Bootstrap the client's TestMoreStuff and make it hold import 23 from the peer.
    peer.send(|msg| msg.init_bootstrap().set_question_id(10));
    peer.send(|msg| {
        let mut call = msg.init_call();
        call.set_question_id(11);
        call.set_interface_id(<test_more_stuff::Client as HasTypeId>::TYPE_ID);
        call.set_method_id(3); // hold
        call.reborrow()
            .init_target()
            .init_promised_answer()
            .set_question_id(10);
        let mut payload = call.init_params();
        let mut raw_cap_table = capnp::private::layout::CapTable::new();
        {
            use capnp::traits::ImbueMut;
            let mut content = payload.reborrow().get_content();
            content.imbue_mut(&mut raw_cap_table);
            let mut params = content.init_as::<test_more_stuff::hold_params::Builder>();
            params.set_cap(
                capnp_rpc::new_broken_cap(capnp::Error::failed("placeholder".into())).cast_to(),
            );
        }
        payload.init_cap_table(1).get(0).set_sender_hosted(23);
    });
    peer.received();

    // Call `remote.get_held()` and pipeline an early call on its result.
    let get_held = remote.get_held_request().send();
    let pipeline: test_call_order::Client = get_held.pipeline.get_cap().cast_to();
    let _early = crate::get_call_sequence(&pipeline, 0);

    let outgoing = peer.received();
    let mut original = None;
    for msg in &outgoing {
        let message::Call(Ok(call)) = msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        else {
            continue;
        };
        if call.get_interface_id() == <test_more_stuff::Client as HasTypeId>::TYPE_ID {
            original = Some(call.get_question_id());
        }
    }
    let original = original.expect("get_held call");

    // Redirect `original` via Call.sendResultsTo.yourself back to `getHeld` on the client,
    // which yields import 23 without going through CapDescriptor deserialization.
    let forwarded = 12;
    peer.send(|msg| {
        let mut call = msg.init_call();
        call.set_question_id(forwarded);
        call.set_interface_id(<test_more_stuff::Client as HasTypeId>::TYPE_ID);
        call.set_method_id(5); // getHeld
        call.reborrow()
            .init_target()
            .init_promised_answer()
            .set_question_id(10);
        call.get_send_results_to().set_yourself(());
    });
    peer.send(|msg| {
        let mut ret = msg.init_return();
        ret.set_answer_id(original);
        ret.set_take_from_other_question(forwarded);
    });

    let after_redirect = peer.received();
    let mut embargo_id = None;
    for msg in &after_redirect {
        match msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        {
            message::Disembargo(Ok(dis)) => {
                if let disembargo::context::SenderLoopback(id) = dis.get_context().which().unwrap()
                {
                    embargo_id = Some(id);
                }
            }
            message::Call(_) => panic!("unexpected call before disembargo"),
            _ => (),
        }
    }
    let embargo_id = embargo_id.expect("senderLoopback disembargo on redirected return");

    // Issue a second call after `Return(takeFromOtherQuestion)` and actively poll it.
    // It must stay queued behind the embargo until the peer forwards the early call and
    // echoes the disembargo.
    let later = crate::get_call_sequence(&pipeline, 1);
    crate::spawn(&mut peer.pool.spawner(), later.promise.map(|_| Ok(())));
    for msg in peer.received() {
        if let message::Call(_) = msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        {
            panic!("later call bypassed embargo");
        }
    }

    // Forward the early call back to `promisedAnswer(forwarded).cap` and echo the disembargo.
    peer.send(|msg| {
        let mut call = msg.init_call();
        call.set_question_id(13);
        call.set_interface_id(<test_call_order::Client as HasTypeId>::TYPE_ID);
        call.set_method_id(0); // getCallSequence
        let mut target = call.reborrow().init_target().init_promised_answer();
        target.set_question_id(forwarded);
        target.init_transform(1).get(0).set_get_pointer_field(0);
        let mut params = call
            .init_params()
            .get_content()
            .init_as::<test_call_order::get_call_sequence_params::Builder>();
        params.set_expected(0);
    });
    peer.send(|msg| {
        let mut dis = msg.init_disembargo();
        let mut target = dis.reborrow().init_target().init_promised_answer();
        target.set_question_id(forwarded);
        target.init_transform(1).get(0).set_get_pointer_field(0);
        dis.init_context().set_receiver_loopback(embargo_id);
    });

    let mut sequences_at_23 = Vec::new();
    for msg in peer.received() {
        let message::Call(Ok(call)) = msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        else {
            continue;
        };
        if matches!(
            call.get_target().unwrap().which().unwrap(),
            message_target::ImportedCap(23)
        ) {
            let params = call
                .get_params()
                .unwrap()
                .get_content()
                .get_as::<test_call_order::get_call_sequence_params::Reader>()
                .unwrap();
            sequences_at_23.push(params.get_expected());
        }
    }
    assert_eq!(sequences_at_23, vec![0, 1]);
}

#[test]
fn set_pipeline_preserves_call_order_after_return() {
    use futures::{TryFutureExt, channel::oneshot};
    use std::{cell::RefCell, rc::Rc};
    struct DelayedEcho {
        return_gate: RefCell<Option<oneshot::Receiver<()>>>,
        published: test_call_order::Client,
        counter: test_call_order::Client,
    }

    impl test_call_order::Server for DelayedEcho {}
    impl test_more_stuff::Server for DelayedEcho {
        async fn echo(
            self: Rc<Self>,
            _: test_more_stuff::EchoParams,
            mut results: test_more_stuff::EchoResults,
        ) -> Result<(), capnp::Error> {
            results.get().set_cap(self.published.clone());
            results.set_pipeline()?;
            let gate = self.return_gate.borrow_mut().take().unwrap();
            gate.await.unwrap();
            results.get().set_cap(self.counter.clone());
            Ok(())
        }
    }

    let (allow_return, return_gate) = oneshot::channel();
    let (publish_counter, pending_counter) = oneshot::channel();
    let counter: test_call_order::Client =
        capnp_rpc::new_client(crate::impls::TestCallOrder::new());
    let server: test_more_stuff::Client = capnp_rpc::new_client(DelayedEcho {
        return_gate: RefCell::new(Some(return_gate)),
        published: capnp_rpc::new_future_client(pending_counter.map_err(crate::canceled_to_error)),
        counter: counter.clone(),
    });
    let (mut peer, rpc) = Peer::new(server.client);
    crate::spawn(&mut peer.pool.spawner(), rpc);
    peer.send(|msg| msg.init_bootstrap().set_question_id(0));
    peer.send(|msg| {
        let mut call = msg.init_call();
        call.set_question_id(1);
        call.set_interface_id(<test_more_stuff::Client as HasTypeId>::TYPE_ID);
        call.set_method_id(6); // echo
        call.init_target().init_promised_answer().set_question_id(0);
    });
    // Both calls target echo's answer. Only the first arrives before the Return.
    peer.pipelined_sequence(1, 2);
    peer.received();
    allow_return.send(()).unwrap();
    assert!(peer.received().iter().any(|msg| matches!(
        msg.get_body().unwrap().get_as::<message::Reader>().unwrap().which().unwrap(),
        message::Return(Ok(ret)) if ret.get_answer_id() == 1 && matches!(ret.which(), Ok(return_::Results(_)))
    )));
    peer.pipelined_sequence(1, 3);
    assert!(
        peer.received().is_empty(),
        "both calls should be waiting for the published counter"
    );
    assert!(publish_counter.send(counter).is_ok());

    let mut sequences = Vec::new();
    for msg in peer.received() {
        let message::Return(Ok(ret)) = msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        else {
            continue;
        };
        let return_::Results(Ok(results)) = ret.which().unwrap() else {
            panic!("getCallSequence failed");
        };
        let sequence = results
            .get_content()
            .get_as::<test_call_order::get_call_sequence_results::Reader>()
            .unwrap()
            .get_n();
        sequences.push((ret.get_answer_id(), sequence));
    }
    sequences.sort_unstable();
    assert_eq!(sequences, [(2, 0), (3, 1)]);
}

#[test]
fn finish_preserves_pending_loopback() {
    use futures::channel::oneshot;
    use std::{cell::RefCell, rc::Rc};

    struct Echo(RefCell<Option<oneshot::Receiver<()>>>);
    impl test_call_order::Server for Echo {}
    impl test_more_stuff::Server for Echo {
        async fn echo(
            self: Rc<Self>,
            params: test_more_stuff::EchoParams,
            mut results: test_more_stuff::EchoResults,
        ) -> capnp::Result<()> {
            let counter = params.get()?.get_cap()?;
            let published_counter = counter.clone();
            let gate = self.0.borrow_mut().take().unwrap();
            let early: test_call_order::Client = capnp_rpc::new_future_client(async move {
                gate.await.map_err(crate::canceled_to_error)?;
                Ok(published_counter)
            });
            results.get().set_cap(early);
            results.set_pipeline()?;
            results.get().set_cap(counter);
            Ok(())
        }
    }

    let (publish, gate) = oneshot::channel();
    let server: test_more_stuff::Client = capnp_rpc::new_client(Echo(RefCell::new(Some(gate))));
    let (mut peer, rpc) = Peer::new(server.client);
    crate::spawn(&mut peer.pool.spawner(), rpc);
    peer.send(|msg| msg.init_bootstrap().set_question_id(0));
    peer.send(|msg| {
        use capnp::traits::ImbueMut;
        let mut call = msg.init_call();
        call.set_question_id(1);
        call.set_interface_id(<test_more_stuff::Client as HasTypeId>::TYPE_ID);
        call.set_method_id(6); // echo
        call.reborrow()
            .init_target()
            .init_promised_answer()
            .set_question_id(0);
        let mut payload = call.init_params();
        let mut caps = capnp::private::layout::CapTable::new();
        let mut content = payload.reborrow().get_content();
        content.imbue_mut(&mut caps);
        content
            .init_as::<test_more_stuff::echo_params::Builder>()
            .set_cap(
                capnp_rpc::new_broken_cap(capnp::Error::failed("placeholder".into())).cast_to(),
            );
        payload.init_cap_table(1).get(0).set_sender_hosted(23);
    });
    peer.pipelined_sequence(1, 2);
    assert!(peer.received().iter().any(|msg| matches!(
        msg.get_body().unwrap().get_as::<message::Reader>().unwrap().which().unwrap(),
        message::Return(Ok(ret)) if ret.get_answer_id() == 1 && matches!(ret.which(), Ok(return_::Results(_)))
    )));

    peer.send(|msg| {
        let mut dis = msg.init_disembargo();
        let mut target = dis.reborrow().init_target().init_promised_answer();
        target.set_question_id(1);
        target.init_transform(1).get(0).set_get_pointer_field(0);
        dis.init_context().set_sender_loopback(17);
    });
    peer.send(|msg| {
        let mut finish = msg.init_finish();
        finish.set_question_id(1);
        finish.set_release_result_caps(false);
    });
    assert!(peer.received().is_empty());

    // The answer is gone. Its earlier call and the loopback must still reach
    // the original counter, in that order, when the published pipeline drains.
    publish.send(()).unwrap();
    let mut received = Vec::new();
    for msg in peer.received() {
        match msg
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        {
            message::Call(Ok(call)) => {
                assert!(matches!(
                    call.get_target().unwrap().which(),
                    Ok(message_target::ImportedCap(23))
                ));
                received.push("call");
            }
            message::Disembargo(Ok(dis)) => {
                assert!(matches!(
                    dis.get_context().which(),
                    Ok(disembargo::context::ReceiverLoopback(17))
                ));
                assert!(matches!(
                    dis.get_target().unwrap().which(),
                    Ok(message_target::ImportedCap(23))
                ));
                received.push("loopback");
            }
            _ => (),
        }
    }
    assert_eq!(received, ["call", "loopback"]);
}

#[test]
fn canceled_call_sends_return_and_frees_its_answer_id() {
    // Calls on a capability that never resolves stay queued until canceled.
    let (_never, gate) = futures::channel::oneshot::channel::<()>();
    let server: test_interface::Client = capnp_rpc::new_future_client(async move {
        gate.await.map_err(crate::canceled_to_error)?;
        Ok(capnp_rpc::new_client(crate::impls::TestInterface::new()))
    });
    let (mut peer, rpc) = Peer::new(server.client);
    crate::spawn(&mut peer.pool.spawner(), rpc);
    peer.send(|msg| msg.init_bootstrap().set_question_id(10));
    peer.received();

    // The caller may reuse a question ID only after it has seen a Return, and
    // the answer table must accept the ID again afterwards.
    for _ in 0..2 {
        peer.send(|msg| {
            let mut call = msg.init_call();
            call.set_question_id(11);
            call.set_interface_id(<test_interface::Client as HasTypeId>::TYPE_ID);
            call.set_method_id(0); // foo
            call.init_target()
                .init_promised_answer()
                .set_question_id(10);
        });
        assert!(peer.received().is_empty());
        peer.finish(11);
        let messages = peer.received();
        assert_eq!(messages.len(), 1);
        let message::Return(ret) = messages[0]
            .get_body()
            .unwrap()
            .get_as::<message::Reader>()
            .unwrap()
            .which()
            .unwrap()
        else {
            panic!("expected a Return for the canceled call");
        };
        let ret = ret.unwrap();
        assert_eq!(ret.get_answer_id(), 11);
        assert!(!ret.get_release_param_caps());
        assert!(matches!(ret.which().unwrap(), return_::Canceled(())));
    }
}

#[test]
fn call_outliving_finish_sends_one_return_and_frees_its_answer_id() {
    // foo() fails unless i is 123. A call that fails after its Finish reports the
    // exception. One that succeeds reports that it was canceled.
    for (i, expected) in [(0, "exception"), (123, "canceled")] {
        let (release, gate) = futures::channel::oneshot::channel::<()>();
        let server: test_interface::Client = capnp_rpc::new_future_client(async move {
            gate.await.map_err(crate::canceled_to_error)?;
            Ok(capnp_rpc::new_client(crate::impls::TestInterface::new()))
        });
        let (mut peer, rpc) = Peer::new(server.client);
        crate::spawn(&mut peer.pool.spawner(), rpc);
        peer.send(|msg| msg.init_bootstrap().set_question_id(10));
        peer.received();

        // A pipelined call keeps the first call alive past its Finish.
        peer.call_foo(11, i);
        peer.pipelined_sequence(11, 12);
        peer.finish(11);
        assert_eq!(peer.returns(), []);

        release.send(()).unwrap();
        let mut returns = peer.returns();
        returns.sort();
        assert_eq!(returns, [(11, expected), (12, "exception")]);

        // The answer table accepts the ID again.
        peer.call_foo(11, 123);
        assert_eq!(peer.returns(), [(11, "results")]);
    }
}

#[test]
fn redirected_call_acknowledges_once_when_it_completes_first() {
    let server: test_interface::Client = capnp_rpc::new_client(crate::impls::TestInterface::new());
    let (mut peer, mut rpc) = Peer::new(server.client);
    let remote: test_interface::Client = rpc.bootstrap(Side::Server);
    crate::spawn(&mut peer.pool.spawner(), rpc);
    peer.send(|msg| msg.init_bootstrap().set_question_id(10));
    peer.received();

    for _ in 0..2 {
        // The call completes before anyone claims its result.
        peer.forward(11, 123);
        assert_eq!(peer.returns(), [(11, "resultsSentElsewhere")]);

        let response = remote.foo_request().send().promise;
        let original = peer
            .received()
            .iter()
            .find_map(|msg| {
                match msg
                    .get_body()
                    .unwrap()
                    .get_as::<message::Reader>()
                    .unwrap()
                    .which()
                    .unwrap()
                {
                    message::Call(call) => Some(call.unwrap().get_question_id()),
                    _ => None,
                }
            })
            .expect("outgoing call");
        peer.send(|msg| {
            let mut ret = msg.init_return();
            ret.set_answer_id(original);
            ret.set_take_from_other_question(11);
        });
        peer.finish(11);
        assert_eq!(peer.returns(), []);

        let result = response.now_or_never().expect("redirected call stalled");
        assert_eq!(result.unwrap().get().unwrap().get_x().unwrap(), "foo");
    }
}
