use crate::mesh::invite::{AcceptOutcome, AcceptRefusal, InviteCode, ReplyCode, TOKEN_LEN};
use crate::mesh::message::{
    OutboundPeer, PeerKind, PeerMessage, PeerRouting, PeerSurface, PeerVia, SendError, SendOutcome,
    from_request_body, is_received_reply, peer_lxmf_message, to_request_body,
};
use crate::mesh::propagation_fetch::{Delivery, InboundMessage, InboundSink, LoggingInboundSink};
use crate::mesh::request::MESSAGE_PATH;
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{TrustList, wait_for_peer};
use crate::mesh::trust::IdentityStanding;
use crate::supervisor::mailbox::{Envelope, EnvelopePayload};

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HOUR: Duration = Duration::from_secs(3600);
const NO_OPEN_INVITE: &str = "That reply code does not match an open invite. Invites expire, get used up and can be cancelled; make a new one with `.mesh invite` and send it to them.";
const OWN_SESSION: &str =
    "That reply code names this session; a session cannot accept its own invite.";

fn only_peer(envelopes: &[Envelope]) -> &PeerMessage {
    assert_eq!(envelopes.len(), 1, "exactly one envelope: {envelopes:?}");
    match &envelopes[0].payload {
        EnvelopePayload::Peer(message) => message,
        other => panic!("not a peer envelope: {other:?}"),
    }
}

fn message(content: &str) -> OutboundPeer {
    OutboundPeer::new(PeerKind::Message, content, None, None, None).unwrap()
}

/// Node B's instance and user ID as hex.
fn b_hashes(rig: &InvitePair) -> (String, String) {
    let desc = &rig.pair.responder.desc;
    (
        desc.address_hash.to_hex_string(),
        desc.identity.address_hash.to_hex_string(),
    )
}

/// Once the invite is accepted, node B's message over a link lands in node A's inbox,
/// and A's message to B goes over a link B's dispatcher admits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_invite_lets_both_sessions_message_each_other_over_a_link() {
    let rig = invite_pair("invite-link").await;
    let (b_instance, b_identity) = b_hashes(&rig);
    let hello = message("hello from B");

    let answer = rig
        .pair
        .b_asks_a(
            MESSAGE_PATH,
            to_request_body(&hello, 1_700_000_000.5),
            short_options(),
        )
        .await;

    assert!(is_received_reply(&answer, &hello.id), "{answer:?}");
    let (envelopes, dropped) = rig.slot_a.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let received = only_peer(&envelopes);
    assert_eq!(received.source_identity, b_identity);
    assert_eq!(received.source_destination, b_instance);
    assert_eq!(received.via, PeerVia::Direct);
    assert_eq!(received.content, "hello from B");

    rig.pair.recorder_b.queue(Script::Acknowledge);
    let back = message("hello from A");
    let sent = rig.pair.node_a.send_peer(&b_instance, &back).await.unwrap();

    assert_eq!(
        sent,
        SendOutcome {
            id: back.id.clone(),
            via: PeerVia::Direct,
            departed: None,
        }
    );
    let seen = rig.pair.recorder_b.seen_on(MESSAGE_PATH);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0.destination, Some(rig.pair.a_desc.address_hash));
    assert_eq!(
        from_request_body(&seen[0].1).unwrap().content,
        "hello from A"
    );
    rig.pair.stop_node_a().await;
}

/// Node A already trusts node B, but until B connects to A's invite B's dispatcher
/// refuses A's message; after the connect the same send is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_it_connects_the_invited_session_refuses_the_inviters_message() {
    let tag = "invite-link-before-connect";
    let rig = InvitePair::over(NodePair::start_with(tag, |_| {}, trusting_b).await, tag).await;
    let (b_instance, _) = b_hashes(&rig);
    wait_for_peer(&rig.pair.node_a, &b_instance).await;

    let err = rig
        .pair
        .node_a
        .send_peer(&b_instance, &message("too early"))
        .await
        .unwrap_err();

    assert!(matches!(err, SendError::Declined(_)), "{err:?}");
    assert!(rig.pair.recorder_b.seen_on(MESSAGE_PATH).is_empty());

    let now = SystemTime::now();
    rig.connect(&rig.mint(1, HOUR, now), now).unwrap();
    rig.pair.recorder_b.queue(Script::Acknowledge);
    let sent = rig
        .pair
        .node_a
        .send_peer(&b_instance, &message("after the connect"))
        .await
        .unwrap();

    assert_eq!(sent.via, PeerVia::Direct);
    assert_eq!(rig.pair.recorder_b.seen_on(MESSAGE_PATH).len(), 1);
    rig.pair.stop_node_a().await;
}

/// Node B never answers the link, so node A's message to B is uploaded to the
/// propagation node. What B would fetch passes B's trust list into B's inbox, and a
/// trust list that never connected to A's invite drops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_message_to_the_invited_session_passes_its_trust_list() {
    let (rig, mut node) = invite_pair_via_propagation("invite-stored-to-b").await;
    let (b_instance, _) = b_hashes(&rig);
    rig.pair.recorder_b.queue(Script::Hang);
    let held = message("held for B");

    let sent = rig
        .pair
        .node_a
        .send_peer_with(&b_instance, &held, peer_send_options())
        .await
        .unwrap();

    assert_eq!(
        sent,
        SendOutcome {
            id: held.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: None,
        }
    );
    let received = node.next_received().await;
    let fetched = stored_inbound(
        received.bytes(),
        &rig.pair.responder.identity,
        &rig.pair.a_desc.identity,
    );
    let surface_b = Some(rig.slot_b.clone() as Arc<dyn PeerSurface>);

    let (unconnected, _tmp) = TrustList::default().open("invite-stored-to-b-unconnected");
    let unconnected = PeerRouting {
        trust: &unconnected,
        surface: surface_b.clone(),
        inner: &LoggingInboundSink,
    };
    assert_eq!(unconnected.deliver(fetched.clone()), Delivery::Dropped);
    assert!(rig.slot_b.peer_inbox().drain().0.is_empty());

    let routing = PeerRouting {
        trust: &rig.trust_b,
        surface: surface_b,
        inner: &LoggingInboundSink,
    };
    assert_eq!(routing.deliver(fetched), Delivery::Delivered);
    let (envelopes, dropped) = rig.slot_b.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let delivered = only_peer(&envelopes);
    assert_eq!(
        delivered.source_identity,
        rig.pair.a_desc.identity.address_hash.to_hex_string()
    );
    assert_eq!(
        delivered.source_destination,
        rig.pair.a_desc.address_hash.to_hex_string()
    );
    assert_eq!(delivered.via, PeerVia::StoreAndForward);
    assert_eq!(delivered.message_id, held.id);
    assert_eq!(delivered.content, "held for B");
    node.nothing_else_received();
    rig.pair.stop_node_a().await;
    node.stop().await;
}

/// A stored message from node B, as node A's fetch would hand it on, passes A's trust
/// list into A's inbox. Node B is a bare responder with no store-and-forward sender, so
/// this direction is checked at the fetch seam rather than over the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_message_from_the_invited_session_passes_the_inviters_trust_list() {
    let rig = invite_pair("invite-stored-to-a").await;
    let (b_instance, b_identity) = b_hashes(&rig);
    let held = message("held for A");
    let stored = peer_lxmf_message(&held, &rig.pair.responder.origin());
    let fetched = InboundMessage {
        transient_id: [0u8; 32],
        message_id: [0u8; 32],
        source_identity_hash: b_identity.clone(),
        source_delivery_hash: String::new(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64(),
        title: stored.title,
        content: Some(stored.content),
        fields: stored.fields,
        raw_fields: None,
        stamp_value: None,
    };
    let trust_a = rig.pair.node_a.trust();
    let routing = PeerRouting {
        trust: &trust_a,
        surface: Some(rig.slot_a.clone() as Arc<dyn PeerSurface>),
        inner: &LoggingInboundSink,
    };

    assert_eq!(routing.deliver(fetched), Delivery::Delivered);

    let (envelopes, dropped) = rig.slot_a.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let delivered = only_peer(&envelopes);
    assert_eq!(delivered.source_identity, b_identity);
    assert_eq!(delivered.source_destination, b_instance);
    assert_eq!(delivered.via, PeerVia::StoreAndForward);
    assert_eq!(delivered.message_id, held.id);
    assert_eq!(delivered.content, "held for A");
    rig.pair.stop_node_a().await;
}

/// A reply to an invite that expired at exactly its `expires`, was cancelled, was
/// never made or is used up gets the one refusal text, trusts nobody and leaves the
/// open invites as they were. Only the first accept of the used invite trusts node B.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_to_an_invite_that_is_not_open_is_refused_with_one_text() {
    let tag = "invite-not-open";
    let rig = InvitePair::over(NodePair::start_as_started(tag).await, tag).await;
    let (b_instance, b_identity) = b_hashes(&rig);
    let trust_a = rig.pair.node_a.trust();
    let real_now = SystemTime::now();
    let t0 =
        UNIX_EPOCH + Duration::from_secs(real_now.duration_since(UNIX_EPOCH).unwrap().as_secs());
    let expires = t0 + Duration::from_secs(60);
    let expired = rig.mint(1, Duration::from_secs(60), t0);
    let cancelled = rig.mint(1, HOUR, t0);
    let used = rig.mint(1, HOUR, t0);
    assert!(rig.invites_a.cancel(cancelled.token(), t0).unwrap());
    assert_eq!(
        rig.invites_a
            .list(expires - Duration::from_nanos(1))
            .unwrap()
            .len(),
        2,
        "the expiring invite is open until its expiry"
    );
    assert_eq!(rig.invites_a.list(expires).unwrap().len(), 1);

    let refused = |name: &str, reply: &ReplyCode, now: SystemTime| {
        let open = rig.invites_a.list(now).unwrap();
        let trusted = rig.pair.trust_records_of_others();
        match rig.accept(reply, now).unwrap() {
            AcceptOutcome::Refused(refusal) => {
                assert_eq!(refusal, AcceptRefusal::NoOpenInvite, "{name}");
                assert_eq!(refusal.to_string(), NO_OPEN_INVITE, "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
        assert_eq!(rig.invites_a.list(now).unwrap(), open, "{name}");
        assert_eq!(rig.pair.trust_records_of_others(), trusted, "{name}");
    };

    let expired_reply = rig.connect(&expired, real_now).unwrap().reply;
    refused("expired", &expired_reply, expires);
    let cancelled_reply = rig.connect(&cancelled, real_now).unwrap().reply;
    refused("cancelled", &cancelled_reply, real_now);
    refused(
        "never made",
        &ReplyCode::new(rig.own_b(), [0x5a; TOKEN_LEN]),
        real_now,
    );
    assert!(rig.pair.trust_records_of_others().is_empty());
    assert_eq!(
        trust_a.identity_standing(&b_identity),
        IdentityStanding::Unknown
    );

    let used_reply = rig.connect(&used, real_now).unwrap().reply;
    assert!(matches!(
        rig.accept(&used_reply, SystemTime::now()).unwrap(),
        AcceptOutcome::Trusted { .. }
    ));
    refused("used up", &used_reply, SystemTime::now());
    assert!(trust_a.is_trusted_destination(&b_identity, &b_instance));
    rig.pair.stop_node_a().await;
}

/// Node B connecting to an invite that names its own session is refused, node A
/// accepting a reply that names its own session is refused, and A accepting the reply
/// of a user it has blocked fails with the blocked text. None of them trusts anyone
/// or spends the invite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_session_and_blocked_user_refusals_trust_nobody_and_keep_the_invite() {
    let tag = "invite-own-and-blocked";
    let rig = InvitePair::over(NodePair::start_as_started(tag).await, tag).await;
    let (b_instance, b_identity) = b_hashes(&rig);
    let trust_a = rig.pair.node_a.trust();
    let now = SystemTime::now();
    let invite = rig.mint(1, HOUR, now);
    let open = rig.invites_a.list(now).unwrap();
    assert_eq!(open.len(), 1);

    let err = rig
        .connect(&InviteCode::new(rig.own_b(), *invite.token()), now)
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "This is your own invite code: the person you are inviting runs `.mesh connect` with it."
    );
    assert!(rig.trust_b.records().is_empty());

    let outcome = rig
        .accept(&ReplyCode::new(rig.own_a(), *invite.token()), now)
        .unwrap();
    assert_eq!(outcome, AcceptOutcome::Refused(AcceptRefusal::OwnSession));
    assert_eq!(AcceptRefusal::OwnSession.to_string(), OWN_SESSION);
    assert!(rig.pair.trust_records_of_others().is_empty());
    assert_eq!(rig.invites_a.list(now).unwrap(), open);

    let reply = rig.connect(&invite, now).unwrap().reply;
    trust_a
        .block_identity(rig.slot_a.as_ref(), &b_identity, None, now)
        .unwrap();
    let err = rig.accept(&reply, SystemTime::now()).unwrap_err();
    let blocked = format!("is blocked. Run `.mesh access unblock user {b_identity}` first");
    assert!(err.to_string().contains(&blocked), "{err}");
    assert_eq!(
        trust_a.identity_standing(&b_identity),
        IdentityStanding::Blocked
    );
    assert!(!trust_a.is_trusted_destination(&b_identity, &b_instance));
    assert_eq!(rig.invites_a.list(now).unwrap(), open);
    rig.pair.stop_node_a().await;
}
