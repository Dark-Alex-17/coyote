use crate::mesh::announce::AnnounceAppData;
use crate::mesh::decline::DeclineKind;
use crate::mesh::message::{OutboundPeer, PeerKind, RecipientOutcome, SendError, received_reply};
use crate::mesh::request::MESSAGE_PATH;
use crate::mesh::request::PathHash;
use crate::mesh::request::RefusalCode;
use crate::mesh::request::Reply;
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::wait_until;

use rns_transport::iface::tcp_server::TcpServer;
use std::sync::Arc;

/// A broadcast goes to every trusted peer node A has a path to. Node B acknowledges;
/// node C has a path but never answers and no propagation node is known, so its
/// report says unreachable while B's says delivered. Once C is on record as speaking
/// another protocol, a second broadcast reports it refused without asking it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_reaches_the_reachable_peer_and_reports_no_answer_from_the_silent_one() {
    let recorder_c = Arc::new(Recorder::default());
    let responder_c = Responder::listen(recorder_c.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
    let c_port = responder_c.port;
    let c_instance = responder_c.desc.address_hash.to_hex_string();
    let c_identity = responder_c.desc.identity.address_hash.to_hex_string();
    let pair = NodePair::start_via_relay("request-peer-broadcast", &[c_port], |responder| {
        trusting_b(responder).destination(&c_instance, &c_identity)
    })
    .await;
    pair.introduce_b_to_a().await;
    let c_app_data = AnnounceAppData {
        version: 1,
        display_name: Some("Cy".to_string()),
    }
    .encode()
    .unwrap();
    // Heard already in A's run, as `introduce_b_to_a` has B, so its announce starts no
    // background card fetch.
    pair.node_a.card_cadence().note_heard(&c_instance);
    responder_c.announce(Some(&c_app_data)).await;
    let peers = pair.node_a.peers();
    wait_until("node A to file node C as a peer", || {
        peers
            .snapshot()
            .iter()
            .any(|peer| peer.destination_hash == c_instance)
    })
    .await;
    assert!(
        pair.node_a
            .propagation_nodes()
            .select_for_posting()
            .is_err()
    );
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let message = OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));
    recorder_c.queue(Script::Hang);

    let outcome = pair
        .node_a
        .broadcast_with(&message, peer_send_options())
        .await
        .unwrap();

    assert_eq!(outcome.id, message.id);
    assert_eq!(outcome.recipients.len(), 2, "{:?}", outcome.recipients);
    let report = |instance: &str| {
        outcome
            .recipients
            .iter()
            .find(|report| report.destination == instance)
            .unwrap_or_else(|| panic!("no report for {instance}: {:?}", outcome.recipients))
    };
    let b_report = report(&b_instance);
    assert_eq!(b_report.outcome, RecipientOutcome::Delivered);
    assert_eq!(b_report.display_name.as_deref(), Some("Bea"));
    let c_report = report(&c_instance);
    // Pins the variant-to-kind pairing; keep it an exact comparison, not a matches!.
    assert_eq!(
        c_report.outcome,
        RecipientOutcome::NoAnswer(pair.node_a.decline(DeclineKind::Silent, &c_instance))
    );
    assert_eq!(c_report.display_name.as_deref(), Some("Cy"));
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
    assert_eq!(
        recorder_c.seen_count(),
        1,
        "C heard the request it never answered"
    );

    peers.mark_incompatible(&c_instance, 2);
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));
    let outcome = pair
        .node_a
        .broadcast_with(&message, peer_send_options())
        .await
        .unwrap();

    assert_eq!(outcome.recipients.len(), 2, "{:?}", outcome.recipients);
    let report = |instance: &str| {
        outcome
            .recipients
            .iter()
            .find(|report| report.destination == instance)
            .unwrap_or_else(|| panic!("no report for {instance}: {:?}", outcome.recipients))
    };
    assert_eq!(report(&b_instance).outcome, RecipientOutcome::Delivered);
    let RecipientOutcome::Refused { reason } = &report(&c_instance).outcome else {
        panic!("C was not refused: {:?}", report(&c_instance).outcome);
    };
    assert!(reason.contains("1..=1"), "{reason}");
    assert_eq!(
        recorder_c.seen_count(),
        1,
        "the gate refused C before any link was opened"
    );
    pair.stop_node_a().await;
    responder_c.stop().await;
}

mod broadcast_throttle_tests {
    use super::*;

    /// A peer answering `Throttled` reads the same in a broadcast as in a single send:
    /// its own row carrying the single send's sentence, counted throttled and never
    /// refused or unreachable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_throttled_peer_is_its_own_broadcast_row_as_in_a_single_send() {
        let pair = NodePair::start_with("request-broadcast-throttled", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let message = OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));
        let single = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap_err();
        assert!(matches!(single, SendError::Throttled { .. }), "{single:?}");
        pair.recorder_b
            .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));

        let outcome = pair
            .node_a
            .broadcast_with(&message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(outcome.recipients.len(), 1, "{:?}", outcome.recipients);
        assert_eq!(
            outcome.recipients[0].outcome,
            RecipientOutcome::Throttled {
                reason: single.to_string()
            }
        );
        let tally = outcome.tally();
        assert_eq!(
            (tally.throttled, tally.refused, tally.unreachable),
            (1, 0, 0)
        );
        pair.stop_node_a().await;
    }
}
