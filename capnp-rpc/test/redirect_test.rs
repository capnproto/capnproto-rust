// A normal Rust peer currently forwards with an ordinary call. Act as a peer
// that instead forwards back to us with Call.sendResultsTo.yourself.
use crate::test_capnp::test_interface;
use capnp::traits::HasTypeId;
use capnp_rpc::rpc_capnp::{message, return_};
use capnp_rpc::rpc_twoparty_capnp::Side;
use capnp_rpc::{Connection, RpcSystem, VatNetwork, twoparty};
use futures::{FutureExt, executor::LocalPool};

struct Peer {
    pool: LocalPool,
    connection: Box<dyn Connection<Side>>,
    incoming: capnp::capability::Promise<Option<Box<dyn capnp_rpc::IncomingMessage>>, capnp::Error>,
}

impl Peer {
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
    let (client_out, peer_in) = async_byte_channel::channel();
    let (peer_out, client_in) = async_byte_channel::channel();
    let mut network =
        twoparty::VatNetwork::new(peer_in, peer_out, Side::Server, Default::default());
    let pool = LocalPool::new();
    let mut connection = network.connect(Side::Client).unwrap();
    crate::spawn(&mut pool.spawner(), network.drive_until_shutdown());

    // Keep the callback unresolved until its answer ID has been finished. The
    // original caller must still own enough of the computation to get its result.
    let (release, gate) = futures::channel::oneshot::channel::<()>();
    let mut release = Some(release);
    let server: test_interface::Client = capnp_rpc::new_future_client(async move {
        gate.await.map_err(crate::canceled_to_error)?;
        Ok(capnp_rpc::new_client(crate::impls::TestInterface::new()))
    });
    let network =
        twoparty::VatNetwork::new(client_in, client_out, Side::Client, Default::default());
    let mut rpc = RpcSystem::new(Box::new(network), Some(server.client));
    let remote: test_interface::Client = rpc.bootstrap(Side::Server);
    crate::spawn(&mut pool.spawner(), rpc);
    let incoming = connection.receive_incoming_message();
    let mut peer = Peer {
        pool,
        connection,
        incoming,
    };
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
