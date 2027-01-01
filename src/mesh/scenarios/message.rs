use crate::mesh::access::{AccessError, AccessMessage, AccessOutcome, AccessRequestOutcome};
use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::decline::PeerDecline;
use crate::mesh::envoy::{ClosedQuestion, EnvoyJob, EnvoySink};
use crate::mesh::idle::NoticeOrigin;
use crate::mesh::knock::{
    KnockError, KnockFallback, KnockIntro, KnockMessage, KnockOutcome, KnockSurface, KnockVia,
};
use crate::mesh::limits::{PeerRefusal, RefusalReason, RefusalWindow};
use crate::mesh::message::{
    Departure, Disposition, LxmfPeer, OutboundPeer, PEER_WIRE_VERSION, Part, PartLimits, PeerKind,
    PeerLxmf, PeerSendOptions, PeerVia, RawPart, Route, SendError, SendOutcome, from_request_body,
    is_received_reply, received_reply, to_request_body,
};
use crate::mesh::node::{FullEnvoy, MeshSlot, RecordingEnvoy};
use crate::mesh::notify::Source;
use crate::mesh::peers::{FarewellTime, LeftMark};
use crate::mesh::pending::{
    CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy, WaitOutcome,
};
use crate::mesh::propagation::PropagationOptions;
use crate::mesh::request as link;
use crate::mesh::request::Reply;
use crate::mesh::request::RequestOptions;
use crate::mesh::request::{ACCESS_PATH, MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH, STATUS_PATH};
use crate::mesh::request::{OriginName, PathHash};
use crate::mesh::request::{RefusalCode, RequestError};
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{INTEROP_TIMEOUT, TrustList, map, wait_until};
use crate::mesh::{Rfc3339, destination_address, hex_lower, short};
use crate::supervisor::mailbox::EnvelopePayload;

use rmpv::Value;
use rns_transport::destination::request::ResponseFrame;
use rns_transport::rand_core::{OsRng, RngCore};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::time::{sleep, timeout};

/// Node B sends `message` to node A's `/message` as itself, naming its own instance.
async fn b_sends_to_a(pair: &NodePair, message: &OutboundPeer) -> Result<Value, RequestError> {
    link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        MESSAGE_PATH,
        pair.responder
            .envelope(to_request_body(message, 1_700_000_000.5)),
        short_options(),
    )
    .await
}

fn only_peer(
    envelopes: &[crate::supervisor::mailbox::Envelope],
) -> &crate::mesh::message::PeerMessage {
    assert_eq!(envelopes.len(), 1, "exactly one envelope: {envelopes:?}");
    match &envelopes[0].payload {
        EnvelopePayload::Peer(message) => message,
        other => panic!("not a peer envelope: {other:?}"),
    }
}

/// The question `ask` opens with node B, filed as the asking tool files it: before
/// the send, so a reply that beats the acknowledgement still matches.
fn pending_for(ask: &OutboundPeer, responder: &Responder) -> PendingRecord {
    let now = SystemTime::now();
    PendingRecord {
        version: PENDING_RECORD_VERSION,
        id: ask.id.clone(),
        peer_destination: responder.desc.address_hash.to_hex_string(),
        peer_identity: responder.desc.identity.address_hash.to_hex_string(),
        thread: ask.id.clone(),
        question: ask.content.clone(),
        sent_at: Rfc3339::at(now),
        timeout_at: Rfc3339::at(now + Duration::from_secs(30)),
        state: PendingState::Open,
        reply: None,
        kind: CorrelationKind::Ask,
        profile: None,
        sent_by: SentBy::Human,
    }
}

/// Node B sends node A a message over a link. A's dispatcher admits B's instance, the
/// slot's handler acknowledges by id, and the message lands in the slot's inbox with
/// its routing recomputed from what B proved, a note for the model and one line for
/// the person at the keyboard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_message_over_a_link_lands_in_the_installed_slots_inbox() {
    let pair = NodePair::start_with("request-peer-direct", |_| {}, trusting_b).await;
    let (slot, idle) = installed_slot(&pair);
    let message = OutboundPeer::new(
        PeerKind::Message,
        "hello from B",
        Some("Hi"),
        None,
        Some(serde_json::json!({ "k": "v" })),
    )
    .unwrap();

    let outcome = b_sends_to_a(&pair, &message).await.unwrap();

    assert!(is_received_reply(&outcome, &message.id), "{:?}", outcome);
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let received = only_peer(&envelopes);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(received.source_identity, b_identity);
    assert_eq!(received.source_destination, b_instance);
    assert_eq!(
        received.source_destination,
        destination_address(
            &pair.responder.origin().0,
            &pair.responder.identity.as_identity().address_hash
        )
        .to_hex_string(),
        "the source instance is derived from the origin and the proven identity"
    );
    assert_eq!(received.destination, pair.node_a.current_destination_hash());
    assert_eq!(received.via, PeerVia::Direct);
    assert_eq!(received.kind, PeerKind::Message);
    assert_eq!(received.message_id, message.id);
    assert_eq!(received.title.as_deref(), Some("Hi"));
    assert_eq!(received.content, "hello from B");
    assert_eq!(received.fields, Some(serde_json::json!({ "k": "v" })));
    assert_eq!(received.timestamp, 1_700_000_000.5);
    assert_eq!(envelopes[0].from, b_instance);

    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_message");
    assert_eq!(notes[0].id().unwrap(), format!("peer:{}", &b_instance[..8]));
    assert_eq!(notes[0].next_action(), "mesh__check_inbox");

    {
        let lines = idle.0.lock();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].source, Source::Message);
        assert_eq!(
            lines[0].origin,
            NoticeOrigin::Peer(b_identity[..8].to_string())
        );
        assert_eq!(
            lines[0].text.plain(),
            format!(
                "{} / {} says: hello from B",
                &b_identity[..8],
                &b_instance[..8]
            ),
            "nobody named B, so its user and session read as their short hashes"
        );
    }
    pair.stop_node_a().await;
}

/// Node A asks node B a question and files it; B answers with the reply the send tool
/// would build, the question's id as `in_reply_to` and no thread of its own, so the
/// slot answers the correlation, wakes the waiter and hands the answer over once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ask_is_answered_by_a_reply_that_resolves_the_correlation() {
    let pair = NodePair::start_with("request-peer-ask-reply", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, _idle) = installed_slot(&pair);
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let ask = OutboundPeer::new(PeerKind::Ask, "what is up", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&ask.id))));
    slot.correlations()
        .open(pending_for(&ask, &pair.responder))
        .unwrap();

    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &ask, peer_send_options())
        .await
        .unwrap();
    assert_eq!(
        sent,
        SendOutcome {
            id: ask.id.clone(),
            via: PeerVia::Direct,
            departed: None,
        }
    );
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
    assert!(slot.correlations().is_open(&ask.id));

    let reply =
        OutboundPeer::new(PeerKind::Reply, "all good here", None, Some(&ask.id), None).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    let outcome = b_sends_to_a(&pair, &reply).await.unwrap();
    assert!(is_received_reply(&outcome, &reply.id));

    let waited = slot
        .correlations()
        .wait(&ask.id, Duration::from_secs(5))
        .await;
    let WaitOutcome::Replied(answer) = waited else {
        panic!("the reply must answer the question: {waited:?}");
    };
    assert_eq!(answer.message_id, reply.id);
    assert_eq!(answer.in_reply_to.as_deref(), Some(ask.id.as_str()));
    assert_eq!(answer.content, "all good here");
    assert_eq!(answer.source_destination, b_instance);

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(only_peer(&envelopes).message_id, reply.id);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_reply");
    assert_eq!(notes[0].id().unwrap(), ask.id);
    assert_eq!(
        notes[0].next_action(),
        format!("mesh__collect --id {}", ask.id)
    );
    assert_eq!(
        slot.correlations()
            .take_answer(&ask.id)
            .map(|answer| answer.message_id),
        Some(reply.id.clone())
    );
    assert_eq!(
        slot.correlations().take_answer(&ask.id),
        None,
        "an answer is handed over once"
    );
    pair.stop_node_a().await;
}

/// Node A asks in thread `t-1`; node B answers with the reply the send tool would
/// build, the question's id as `in_reply_to` and no thread of its own. B knows
/// nothing of the ask beyond its id, so `inherit_reply_thread` finds no thread and
/// the wire carries none.
/// A files the answer under `t-1` from its own correlation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_naming_no_thread_lands_in_the_thread_the_ask_was_sent_in() {
    let pair = NodePair::start_with("request-peer-reply-thread", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, _idle) = installed_slot(&pair);
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let ask = OutboundPeer::new(PeerKind::Ask, "which thread", None, None, None)
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&ask.id))));
    slot.correlations()
        .open(PendingRecord {
            thread: "t-1".into(),
            ..pending_for(&ask, &pair.responder)
        })
        .unwrap();
    pair.node_a
        .send_peer_with(&b_instance, &ask, peer_send_options())
        .await
        .unwrap();

    let reply = MeshSlot::default()
        .inherit_reply_thread(
            OutboundPeer::new(PeerKind::Reply, "this one", None, Some(&ask.id), None).unwrap(),
        )
        .unwrap();
    assert_eq!(reply.thread, None, "B knows no thread to put on the wire");
    let outcome = b_sends_to_a(&pair, &reply).await.unwrap();
    assert!(is_received_reply(&outcome, &reply.id));

    let waited = slot
        .correlations()
        .wait(&ask.id, Duration::from_secs(5))
        .await;
    let WaitOutcome::Replied(answer) = waited else {
        panic!("the reply must answer the question: {waited:?}");
    };
    assert_eq!(answer.thread(), "t-1");
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(only_peer(&envelopes).thread.as_deref(), Some("t-1"));
    assert_eq!(
        slot.correlations()
            .take_answer(&ask.id)
            .and_then(|answer| answer.thread),
        Some("t-1".to_string())
    );
    pair.stop_node_a().await;
}

/// Node B sends node A a threaded message with an inline file. A's slot stages the
/// bytes under its own instance's inbox, keyed by B's instance, and the inbox
/// envelope carries the thread, the staged path and no dropped count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_threaded_message_with_an_inline_file_is_staged_under_the_installed_slots_inbox() {
    let pair = NodePair::start_with("request-peer-file-part", |_| {}, trusting_b).await;
    let (slot, _idle) = installed_slot(&pair);
    let bytes = b"# notes\n".to_vec();
    let message = OutboundPeer::with_parts(
        PeerKind::Message,
        "see attached",
        None,
        None,
        None,
        vec![RawPart::File {
            name: "docs/notes.md".into(),
            size: bytes.len() as u64,
            sha256: Sha256::digest(&bytes).into(),
            bytes: Some(bytes.clone()),
            reference: None,
        }],
        &PartLimits::default(),
    )
    .unwrap()
    .with_thread(Some("t-1".into()))
    .unwrap();

    let outcome = b_sends_to_a(&pair, &message).await.unwrap();

    assert!(is_received_reply(&outcome, &message.id));
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let received = only_peer(&envelopes);
    assert_eq!(received.thread.as_deref(), Some("t-1"));
    assert_eq!(received.dropped_parts, 0);
    let [
        Part::File {
            name,
            size,
            sha256,
            staged: Some(staged),
            reference: None,
        },
    ] = received.parts.as_slice()
    else {
        panic!("one staged file part: {:?}", received.parts);
    };
    assert_eq!(name, "docs/notes.md");
    assert_eq!(*size, bytes.len() as u64);
    assert_eq!(*sha256, hex_lower(&Sha256::digest(&bytes)));
    let inbox_root = dunce::canonicalize(
        pair.node_a
            .cache_dir()
            .join("mesh")
            .join("inbox")
            .join(pair.node_a.current_instance_id()),
    )
    .unwrap();
    assert!(
        staged.starts_with(&inbox_root),
        "{staged:?} under {inbox_root:?}"
    );
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    assert!(
        staged.ends_with(
            PathBuf::from(b_instance.to_lowercase())
                .join("docs")
                .join("notes.md")
        ),
        "{staged:?}"
    );
    assert_eq!(fs::read(staged).unwrap(), bytes);
    pair.stop_node_a().await;
}

/// An envoy whose queue is always full, so every message offered to it comes back as
/// a typed refusal and the slot tells the peer.
struct BusyEnvoy;

impl EnvoySink for BusyEnvoy {
    fn accept(&self, _job: EnvoyJob) -> Result<(), PeerRefusal> {
        Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy))
    }

    fn answer_closed(&self, closed: ClosedQuestion, _text: &str) -> Result<(), ClosedQuestion> {
        Err(closed)
    }

    fn holds(&self, _id: &str) -> bool {
        false
    }

    fn interrupt(&self) {}
}

/// Node A's envoy refuses node B's message, so A files it and sends B a reply that
/// closes the message with the refusal: its thread, a `budget_exhausted` disposition
/// and how long to wait, with the typed reason still in `fields`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_message_is_answered_with_a_budget_exhausted_disposition_and_retry_after() {
    let pair = NodePair::start_with("request-peer-refusal-reply", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, _idle) = installed_slot(&pair);
    slot.set_envoy(Arc::new(BusyEnvoy) as Arc<dyn EnvoySink>);
    let message = OutboundPeer::new(PeerKind::Message, "anyone free?", None, None, None)
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap();

    let outcome = b_sends_to_a(&pair, &message).await.unwrap();

    assert!(is_received_reply(&outcome, &message.id));
    wait_until("node A to send node B the refusal", || {
        pair.recorder_b.seen_on(MESSAGE_PATH).len() == 1
    })
    .await;
    pair.recorder_b
        .assert_only_a_card_fetch_besides(MESSAGE_PATH);
    let (_, body) = pair.recorder_b.seen_on(MESSAGE_PATH).remove(0);
    let reply = from_request_body(&body).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    assert_eq!(reply.in_reply_to.as_deref(), Some(message.id.as_str()));
    assert_eq!(reply.thread.as_deref(), Some("t-1"));
    assert_eq!(reply.disposition, Some(Disposition::BudgetExhausted));
    assert!(reply.retry_after.is_some_and(|secs| secs >= 1), "{reply:?}");
    let refusal = PeerRefusal::capacity(RefusalReason::EnvoyBusy);
    assert_eq!(reply.fields, Some(refusal.fields()));
    assert_eq!(
        reply.content,
        RefusalReason::EnvoyBusy.peer_text(RefusalWindow::Hour)
    );
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(only_peer(&envelopes).message_id, message.id);
    pair.stop_node_a().await;
}

/// Node B's identity as node A's limiter keys it.
fn b_identity(pair: &NodePair) -> String {
    pair.responder.desc.identity.address_hash.to_hex_string()
}

/// A message refused on its link left no trace on node A: nothing in the inbox or
/// the pending store, nothing counted against the sender's hour, nothing sent back
/// beyond the code itself.
fn nothing_filed(pair: &NodePair, slot: &MeshSlot) {
    assert_eq!(slot.peer_inbox().len(), 0);
    let pending = slot
        .inbound_store()
        .unwrap()
        .list(SystemTime::now())
        .unwrap();
    assert!(pending.is_empty(), "{pending:?}");
    assert_eq!(
        slot.limits()
            .window_of(&b_identity(pair), Instant::now())
            .unwrap()
            .messages,
        0,
        "a refused message is not counted"
    );
    assert_eq!(pair.recorder_b.seen_count(), 0, "no reply follows the code");
}

/// Node B already has a run with node A's envoy, so B's next message is refused on
/// its link with the bare `Throttled` code before any acknowledgement: nothing is
/// filed, nothing counted, no reply sent, and the person at the keyboard gets the
/// one folded line. Once the run ends the same message is acknowledged and handed
/// to the envoy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_message_from_an_identity_with_a_run_in_flight_is_refused_before_the_ack() {
    let pair = NodePair::start_with("request-peer-link-in-flight", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let held = slot
        .limits()
        .try_reserve(&b_identity(&pair), Instant::now())
        .unwrap();
    let message = OutboundPeer::new(PeerKind::Message, "still there?", None, None, None).unwrap();

    let refused = b_sends_to_a(&pair, &message).await.unwrap_err();

    assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
    assert!(envoy.job_ids().is_empty());
    nothing_filed(&pair, &slot);
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("peer_concurrency"), "{lines:?}");

    drop(held);
    let outcome = b_sends_to_a(&pair, &message).await.unwrap();
    assert!(is_received_reply(&outcome, &message.id));
    wait_until("the envoy to take the message", || {
        envoy.job_ids() == [message.id.clone()]
    })
    .await;
    assert_eq!(
        pair.recorder_b.seen_on(MESSAGE_PATH).len(),
        0,
        "no reply followed the refusal while the run was in flight"
    );
    pair.recorder_b
        .assert_only_a_card_fetch_besides(MESSAGE_PATH);
    pair.stop_node_a().await;
}

/// Node A's envoy queue is full, so node B's question is refused on its link with the
/// bare `Throttled` code before any acknowledgement and nothing is filed; the envoy
/// is never offered it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_message_is_refused_before_the_ack_while_the_envoy_queue_is_full() {
    let pair = NodePair::start_with("request-peer-link-queue-full", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    slot.set_envoy(Arc::new(FullEnvoy) as Arc<dyn EnvoySink>);
    let ask = OutboundPeer::new(PeerKind::Ask, "anyone free?", None, None, None).unwrap();

    let refused = b_sends_to_a(&pair, &ask).await.unwrap_err();

    assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
    sleep(Duration::from_millis(500)).await;
    nothing_filed(&pair, &slot);
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("envoy_busy"), "{lines:?}");
    pair.stop_node_a().await;
}

/// Node B has already spent its hour's token ceiling at node A, so B's next message
/// is refused on its link with the bare `Throttled` code before any acknowledgement
/// and nothing is filed; the overshoot reply belongs to the run that crossed the
/// ceiling, not to a message that never ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_message_from_an_identity_whose_token_window_is_spent_is_refused_before_the_ack() {
    let pair = NodePair::start_with("request-peer-link-tokens-spent", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let ceiling = slot.limits().config().tokens_per_hour;
    slot.limits()
        .debit(&b_identity(&pair), ceiling, None, Instant::now());
    let message = OutboundPeer::new(PeerKind::Message, "one more", None, None, None).unwrap();

    let refused = b_sends_to_a(&pair, &message).await.unwrap_err();

    assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
    assert!(envoy.job_ids().is_empty());
    sleep(Duration::from_millis(500)).await;
    nothing_filed(&pair, &slot);
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("token_ceiling"), "{lines:?}");
    pair.stop_node_a().await;
}

/// The gates before the acknowledgement are for what the envoy would run. With node
/// B's run in flight at node A, B's bulletin, its interim notice on a question (a
/// message carrying `in_reply_to`) and its reply to a question A asked are all
/// acknowledged and filed as ever; only the hourly count saw the first two, and the
/// correlated reply not even that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_flight_does_not_refuse_bulletins_notices_or_correlated_replies_on_the_link() {
    let pair = NodePair::start_with("request-peer-link-not-for-envoy", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let identity = b_identity(&pair);
    let _held = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    let ask = OutboundPeer::new(PeerKind::Ask, "what is up", None, None, None).unwrap();
    slot.correlations()
        .open(pending_for(&ask, &pair.responder))
        .unwrap();

    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
    let notice = OutboundPeer::new(
        PeerKind::Message,
        "still thinking",
        None,
        Some("a-question-of-yours"),
        None,
    )
    .unwrap();
    let reply =
        OutboundPeer::new(PeerKind::Reply, "all good here", None, Some(&ask.id), None).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    for message in [&bulletin, &notice, &reply] {
        let outcome = b_sends_to_a(&pair, message).await.unwrap();
        assert!(
            is_received_reply(&outcome, &message.id),
            "{:?}: {:?}",
            message.kind,
            outcome
        );
    }
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert!(
        lines.iter().all(|line| !line.contains("refus")),
        "{lines:?}"
    );

    let question = OutboundPeer::new(PeerKind::Message, "and this one?", None, None, None).unwrap();
    assert_eq!(
        b_sends_to_a(&pair, &question).await.unwrap_err(),
        RequestError::Refused(RefusalCode::Throttled),
        "the same identity's own message is still gated"
    );

    assert!(envoy.job_ids().is_empty());
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let filed: Vec<&str> = envelopes
        .iter()
        .map(|envelope| match &envelope.payload {
            EnvelopePayload::Peer(message) => message.message_id.as_str(),
            other => panic!("not a peer envelope: {other:?}"),
        })
        .collect();
    assert_eq!(filed, [&bulletin.id, &notice.id, &reply.id]);
    assert_eq!(
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages,
        2,
        "the bulletin and the notice are counted, the correlated reply is not"
    );
    pair.stop_node_a().await;
}

/// The cost window gates a link message before the acknowledgement like the token
/// window does. Node B has spent its hour's cost ceiling at node A, so
/// B's next question is refused on its link with the bare `Throttled` code before any
/// acknowledgement and nothing is filed or counted; a bulletin from the same identity,
/// which no envoy would run, is still acknowledged and filed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_message_from_an_identity_whose_cost_window_is_spent_is_refused_before_the_ack() {
    let pair = NodePair::start_with(
        "request-peer-link-cost-spent",
        |config| config.peer_max_cost_usd_per_hour = 0.5,
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    assert_eq!(slot.limits().config().cost_usd_per_hour, 0.5);
    slot.limits()
        .debit(&b_identity(&pair), 1, Some(0.5), Instant::now());
    let ask = OutboundPeer::new(PeerKind::Ask, "how much?", None, None, None).unwrap();

    let refused = b_sends_to_a(&pair, &ask).await.unwrap_err();

    assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
    assert!(envoy.job_ids().is_empty());
    sleep(Duration::from_millis(500)).await;
    nothing_filed(&pair, &slot);
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("cost_ceiling"), "{lines:?}");
    assert!(lines[0].contains("refused on its connection"), "{lines:?}");

    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "fyi", None, None, None).unwrap();
    let outcome = b_sends_to_a(&pair, &bulletin).await.unwrap();
    assert!(is_received_reply(&outcome, &bulletin.id));
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(only_peer(&envelopes).message_id, bulletin.id);
    assert_eq!(
        slot.limits()
            .window_of(&b_identity(&pair), Instant::now())
            .unwrap()
            .messages,
        1,
        "the bulletin is counted, the refused question never was"
    );
    assert!(envoy.job_ids().is_empty());
    pair.stop_node_a().await;
}

/// The gates before the acknowledgement exist for what the envoy would run,
/// so with no envoy attached a spent token window refuses nothing.
/// Node B's question is acknowledged, filed for the human and counted against the
/// hour like any message, and no refusal line is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_an_envoy_a_spent_token_window_refuses_nothing_on_the_link() {
    let pair = NodePair::start_with("request-peer-link-no-envoy-spent", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let identity = b_identity(&pair);
    let ceiling = slot.limits().config().tokens_per_hour;
    slot.limits()
        .debit(&identity, ceiling, None, Instant::now());
    assert!(
        slot.limits()
            .check_run_admissible(&identity, Instant::now())
            .is_err(),
        "the window really is spent"
    );
    let ask = OutboundPeer::new(PeerKind::Ask, "anyone there?", None, None, None).unwrap();

    let outcome = b_sends_to_a(&pair, &ask).await.unwrap();

    assert!(is_received_reply(&outcome, &ask.id), "{:?}", outcome);
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(only_peer(&envelopes).message_id, ask.id);
    assert_eq!(
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages,
        1
    );
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert!(
        lines.iter().all(|line| !line.contains("refus")),
        "{lines:?}"
    );
    pair.stop_node_a().await;
}

/// A full envoy queue gates only what the envoy would run. With node
/// A's queue full, node B's bulletin and its interim notice are acknowledged, filed
/// and counted; B's question is refused `Throttled` before the acknowledgement and
/// never offered to the envoy; a message from B that is a correlated reply to A's own
/// question is acknowledged and not counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_envoy_queue_gates_only_what_the_envoy_would_run() {
    let pair = NodePair::start_with("request-peer-link-queue-full-kinds", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    slot.set_envoy(Arc::new(FullEnvoy) as Arc<dyn EnvoySink>);
    let identity = b_identity(&pair);
    let ours = OutboundPeer::new(PeerKind::Ask, "from A", None, None, None).unwrap();
    slot.correlations()
        .open(pending_for(&ours, &pair.responder))
        .unwrap();

    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
    let notice = OutboundPeer::new(
        PeerKind::Message,
        "still thinking",
        None,
        Some("a-question-of-yours"),
        None,
    )
    .unwrap();
    let reply =
        OutboundPeer::new(PeerKind::Reply, "here you go", None, Some(&ours.id), None).unwrap();
    for message in [&bulletin, &notice, &reply] {
        let outcome = b_sends_to_a(&pair, message).await.unwrap();
        assert!(
            is_received_reply(&outcome, &message.id),
            "{:?}: {:?}",
            message.kind,
            outcome
        );
    }
    let question = OutboundPeer::new(PeerKind::Message, "and this?", None, None, None).unwrap();
    assert_eq!(
        b_sends_to_a(&pair, &question).await.unwrap_err(),
        RequestError::Refused(RefusalCode::Throttled)
    );

    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    let filed: Vec<&str> = envelopes
        .iter()
        .map(|envelope| match &envelope.payload {
            EnvelopePayload::Peer(message) => message.message_id.as_str(),
            other => panic!("not a peer envelope: {other:?}"),
        })
        .collect();
    assert_eq!(filed, [&bulletin.id, &notice.id, &reply.id]);
    assert_eq!(
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages,
        2,
        "the bulletin and the notice are counted; the reply and the refused question are not"
    );
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    let refusals: Vec<&String> = lines.iter().filter(|line| line.contains("refus")).collect();
    assert_eq!(refusals.len(), 1, "{lines:?}");
    assert!(refusals[0].contains("envoy_busy"), "{lines:?}");
    pair.stop_node_a().await;
}

/// The gate before the acknowledgement counts the sender's runs against
/// `peer_max_concurrent`, not against one. With node A allowing two
/// runs per identity and one of node B's in flight, B's question is acknowledged and
/// handed to the envoy; with two in flight the next is refused on its link with the
/// bare `Throttled` code, nothing filed and nothing counted, and the keyboard hears
/// one `peer_concurrency` line. Once a run ends, B is admitted again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_gate_admits_a_second_run_when_two_are_allowed() {
    let pair = NodePair::start_with(
        "request-peer-link-two-allowed",
        |config| config.peer_max_concurrent = 2,
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    assert_eq!(slot.limits().config().concurrency, 2);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let identity = b_identity(&pair);
    let first = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();

    let ask = OutboundPeer::new(PeerKind::Ask, "room for one more?", None, None, None).unwrap();
    let outcome = b_sends_to_a(&pair, &ask).await.unwrap();
    assert!(
        is_received_reply(&outcome, &ask.id),
        "one run in flight under a cap of two is acknowledged: {:?}",
        outcome
    );
    wait_until("the envoy to take the question", || {
        envoy.job_ids() == [ask.id.clone()]
    })
    .await;
    let messages = || {
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages
    };
    assert_eq!(messages(), 1);

    let second = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    let again = OutboundPeer::new(PeerKind::Ask, "and another?", None, None, None).unwrap();
    assert_eq!(
        b_sends_to_a(&pair, &again).await.unwrap_err(),
        RequestError::Refused(RefusalCode::Throttled),
        "two in flight under a cap of two is refused before the ack"
    );
    sleep(Duration::from_millis(500)).await;
    assert_eq!(
        envoy.job_ids(),
        std::slice::from_ref(&ask.id),
        "the envoy is not offered it"
    );
    assert_eq!(messages(), 1, "a refused message is not counted");
    assert_eq!(
        pair.recorder_b.seen_on(MESSAGE_PATH).len(),
        0,
        "no reply follows the code"
    );
    pair.recorder_b
        .assert_only_a_card_fetch_besides(MESSAGE_PATH);
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    let refusals: Vec<&String> = lines.iter().filter(|line| line.contains("refus")).collect();
    assert_eq!(refusals.len(), 1, "{lines:?}");
    assert!(refusals[0].contains("peer_concurrency"), "{lines:?}");
    assert!(
        refusals[0].contains("refused on its connection"),
        "{lines:?}"
    );

    drop(second);
    let outcome = b_sends_to_a(&pair, &again).await.unwrap();
    assert!(is_received_reply(&outcome, &again.id));
    assert_eq!(messages(), 2);
    drop(first);
    pair.stop_node_a().await;
}

/// `peer_max_concurrent: 0` lifts the concurrency gate before the ack.
/// With three of node B's runs already in flight at node A, B's next question is
/// acknowledged, handed to the envoy and counted, and no refusal line is folded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_gate_acknowledges_a_run_under_unlimited_concurrency() {
    let pair = NodePair::start_with(
        "request-peer-link-unlimited-concurrency",
        |config| config.peer_max_concurrent = 0,
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    assert_eq!(slot.limits().config().concurrency, 0);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let identity = b_identity(&pair);
    let held: Vec<_> = (0..3)
        .map(|_| {
            slot.limits()
                .try_reserve(&identity, Instant::now())
                .unwrap()
        })
        .collect();
    assert_eq!(
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .in_flight,
        3
    );

    let ask = OutboundPeer::new(PeerKind::Ask, "room for a fourth?", None, None, None).unwrap();
    let outcome = b_sends_to_a(&pair, &ask).await.unwrap();
    assert!(
        is_received_reply(&outcome, &ask.id),
        "three in flight under no cap is acknowledged: {:?}",
        outcome
    );
    wait_until("the envoy to take the question", || {
        envoy.job_ids() == [ask.id.clone()]
    })
    .await;
    assert_eq!(
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages,
        1
    );
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert!(
        lines.iter().all(|line| !line.contains("refus")),
        "{lines:?}"
    );
    drop(held);
    pair.stop_node_a().await;
}

/// `peer_max_tokens_per_hour: 0` lifts the token gate before the ack. A
/// window already charged far past any default ceiling still has B's message
/// acknowledged and handed to the envoy, where the default refuses it with
/// `token_ceiling` (`a_link_message_from_an_identity_whose_token_window_is_spent_is_refused_before_the_ack`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_gate_acknowledges_a_run_under_unlimited_tokens() {
    let pair = NodePair::start_with(
        "request-peer-link-unlimited-tokens",
        |config| config.peer_max_tokens_per_hour = 0,
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    assert_eq!(slot.limits().config().tokens_per_hour, 0);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    slot.limits()
        .debit(&b_identity(&pair), 10_000_000, None, Instant::now());
    let message = OutboundPeer::new(PeerKind::Message, "one more", None, None, None).unwrap();

    let outcome = b_sends_to_a(&pair, &message).await.unwrap();

    assert!(is_received_reply(&outcome, &message.id), "{:?}", outcome);
    wait_until("the envoy to take the message", || {
        envoy.job_ids() == [message.id.clone()]
    })
    .await;
    let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
    assert!(
        lines.iter().all(|line| !line.contains("token_ceiling")),
        "{lines:?}"
    );
    pair.stop_node_a().await;
}

/// Both timers at the cap `validate` allows (one year) carry a live
/// request to its reply. Node A, configured at the cap, sends node B a message and
/// asks for its status over real links: both complete, the deadlines node A handed
/// its client are the one-year ones on both governed paths, and the link opened,
/// identified and answered under them with no clock arithmetic giving out. The
/// unit-level `timers_at_the_cap_still_make_a_deadline` only builds the `Deadline`;
/// this drives it through `link_to` and `request_on_link`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timers_at_the_cap_carry_a_live_request_to_its_reply() {
    use crate::config::mesh_config::MAX_TIMEOUT_SECS;

    let pair = NodePair::start_with(
        "request-peer-timers-at-cap",
        |config| {
            config.request_timeout_secs = Some(MAX_TIMEOUT_SECS);
            config.link_timeout_secs = Some(MAX_TIMEOUT_SECS);
        },
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();

    pair.recorder_b.queue(Script::Acknowledge);
    let message =
        OutboundPeer::new(PeerKind::Message, "a year to answer", None, None, None).unwrap();
    let sent = pair.node_a.send_peer(&b_instance, &message).await.unwrap();
    assert_eq!(
        sent.via,
        PeerVia::Direct,
        "answered on the link, not stored"
    );
    assert_eq!(sent.id, message.id);

    let served = FixtureSource::secretive().card(SystemTime::now());
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(served.to_value())));
    let status = pair
        .node_a
        .request_status(Route::unasked(pair.responder.desc))
        .await
        .unwrap();
    assert_eq!(timeless(status), timeless(served));

    let year = RequestOptions {
        request_timeout: Duration::from_secs(MAX_TIMEOUT_SECS),
        link_timeout: Duration::from_secs(MAX_TIMEOUT_SECS),
        path_requested: false,
        foreground: false,
        first_contact: false,
    };
    assert_eq!(
        pair.node_a.requests_made(),
        vec![
            (MESSAGE_PATH.to_string(), year),
            (STATUS_PATH.to_string(), year)
        ],
        "both governed paths ran under the one-year deadlines"
    );
    assert_eq!(pair.recorder_b.seen_count(), 2);
    assert_eq!(
        pair.recorder_b.last().identity,
        Some(pair.a_desc.identity.address_hash),
        "the link identified node A before the request under the capped link deadline"
    );
    pair.stop_node_a().await;
}

/// Trust is checked before anything touches the wire: a destination node A has heard
/// but does not trust, or has never heard at all, is refused as not trusted and node
/// B sees no request. The unheard one is offered the trust command only once it has
/// been heard, since the command refuses an unheard session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_to_an_untrusted_destination_never_touches_the_wire() {
    let pair = NodePair::start_as_started("request-peer-untrusted-send").await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let message = OutboundPeer::new(PeerKind::Message, "hi", None, None, None).unwrap();

    let err = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap_err();
    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: b_instance.clone(),
            heard: true,
        }
    );
    assert!(
        err.to_string()
            .contains(&format!(".mesh access trust session {b_instance}")),
        "{err}"
    );

    let stranger = "5e".repeat(16);
    let err = pair
        .node_a
        .send_peer_with(&stranger, &message, peer_send_options())
        .await
        .unwrap_err();
    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: stranger,
            heard: false,
        }
    );
    assert!(
        err.to_string()
            .contains("has not been heard on the mesh yet; once it shows in `.mesh people list`"),
        "{err}"
    );
    assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
    pair.stop_node_a().await;
}

/// Node B has a path but never answers, so the direct attempt times out and node A
/// stores the message with the propagation node: typed as a peer message, signed by
/// A, decryptable by B alone, and naming A's origin so B recomputes A's instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_peer_message_is_stored_with_the_propagation_node_as_coyote_peer() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-fallback", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    pair.recorder_b.queue(Script::Hang);
    let message = OutboundPeer::new(
        PeerKind::Message,
        "are you there",
        Some("ping"),
        None,
        Some(serde_json::json!({ "n": 1 })),
    )
    .unwrap();

    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: None,
        }
    );
    let received = node.next_received().await;
    let stored = stored_peer(
        received.bytes(),
        &pair.responder.identity,
        &pair.a_desc.identity,
    );
    assert_eq!(
        stored,
        PeerLxmf::Peer(Box::new(LxmfPeer {
            name_hash: OriginName::of(&pair.a_desc.name).0,
            kind: PeerKind::Message,
            id: message.id.clone(),
            in_reply_to: None,
            title: Some("ping".to_string()),
            content: "are you there".to_string(),
            content_lossy: false,
            fields: Some(serde_json::json!({ "n": 1 })),
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        }))
    );
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node A holds node B's description but its path to B has expired. B is still up,
/// so the send's link asks the network once, B answers, and the message goes over the
/// link: delivered directly, with nothing stored on the propagation node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_whose_path_expired_is_asked_for_and_the_message_goes_direct() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-expired-direct", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    assert!(!transport.has_path(&b_hash).await);
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

    let asked = Instant::now();
    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();
    let waited = asked.elapsed();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::Direct,
            departed: None,
        }
    );
    assert!(
        waited < PATH_REQUEST_TIMEOUT,
        "B answered the path request: {waited:?}"
    );
    assert_eq!(pair.recorder_b.seen_count(), 1);
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// The same expired path with node B gone while node A and the propagation node stay
/// up: the send's one path request goes unanswered, so the message is stored with the
/// propagation node after one `PATH_REQUEST_TIMEOUT`, not at once, and the outcome
/// says B has no route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_whose_path_expired_and_who_is_gone_is_stored_after_one_path_request() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-expired-stored", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    let last_seen = pair.node_a.peers().get(&b_instance).unwrap().last_seen;
    pair.stop_b().await;
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();

    let asked = Instant::now();
    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();
    let waited = asked.elapsed();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::NoRoute { last_seen }),
        }
    );
    assert!(
        waited >= PATH_REQUEST_TIMEOUT && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
        "the send waited {waited:?} before storing the message"
    );
    node.next_received().await;
    assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// The same expired path to a gone node B with no propagation node known: the send
/// has nowhere to hold the message and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_whose_path_expired_and_who_is_gone_with_no_propagation_node_is_not_sent() {
    let pair = NodePair::start_with("request-peer-expired-no-node", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    pair.stop_b().await;
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();

    let err = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap_err();

    assert_eq!(err, SendError::NoPropagationNode);
    assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
    pair.stop_node_a().await;
}

/// Node B said it was leaving and A's path to it has expired: node A tries no link to
/// it, though B is still up and would answer, and waits for no path, since it still
/// holds B's description. The message goes to the propagation node at once, and the
/// outcome says B left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_said_it_left_is_not_tried_and_its_message_is_held_at_once() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-left-held", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    let left_at = SystemTime::now();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
        LeftMark::Marked
    );
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

    let asked = Instant::now();
    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();
    let waited = asked.elapsed();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::Left(left_at)),
        }
    );
    assert!(
        waited < PATH_REQUEST_TIMEOUT,
        "a held description is not waited on: {waited:?}"
    );
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    node.next_received().await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Drops A's path to B and asks the network for it again, so the path A then holds
/// was heard after anything done before; B's mark, if any, is left in place.
async fn path_to_b_heard_again(pair: &NodePair) {
    let b_hash = pair.responder.desc.address_hash;
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    assert!(
        transport
            .await_path(&b_hash, PATH_REQUEST_TIMEOUT, None)
            .await,
        "B answered A's path request"
    );
    assert!(
        pair.node_a
            .peers()
            .get(&b_hash.to_hex_string())
            .is_some_and(|row| row.left_at.is_some()),
        "a path response does not lift B's mark"
    );
}

/// Node B said it was leaving, and A still holds the path it heard before then: that
/// path says nothing of whether B is still there, so no link is tried and nothing
/// waits for one. The message goes to the propagation node at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_said_it_left_with_a_path_from_before_is_held_at_once() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-left-old-path", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let left_at = SystemTime::now();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
        LeftMark::Marked
    );
    assert!(pair.node_a.path_known(&b_instance).await);
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

    let asked = Instant::now();
    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();
    let waited = asked.elapsed();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::Left(left_at)),
        }
    );
    assert!(waited < PATH_REQUEST_TIMEOUT, "{waited:?}");
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    node.next_received().await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B said it was leaving, but A has heard a path to it since: the message goes
/// over the link and nothing reaches the propagation node. Delivering to B does not
/// lift its mark; only a request from B does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_said_it_left_with_a_path_heard_since_is_reached_over_the_link() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-left-routed", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    path_to_b_heard_again(&pair).await;
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap();

    assert_eq!(
        sent,
        SendOutcome {
            id: message.id.clone(),
            via: PeerVia::Direct,
            departed: None,
        }
    );
    assert_eq!(pair.recorder_b.seen_count(), 1);
    assert!(
        pair.node_a
            .peers()
            .get(&b_instance)
            .is_some_and(|row| row.left_at.is_some()),
        "a delivery to B leaves its mark"
    );
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// The same peer with no path held and no propagation node known: nothing is tried
/// and nothing is queued, and the sender gets the unreachable wording it gets for any
/// peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_said_it_left_with_no_propagation_node_reads_when_it_left() {
    let pair = NodePair::start_with("request-peer-left-no-node", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

    let err = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap_err();

    let who = pair
        .node_a
        .owner_namer()
        .who(pair.node_a.identity_at(&b_instance).as_deref(), &b_instance)
        .to_string();
    assert!(
        matches!(&err, SendError::LeftNoPropagationNode { who: named, .. } if *named == who),
        "{err:?}"
    );
    assert_eq!(err.class(), "no_propagation_node");
    let text = err.to_string();
    let age = text
        .strip_prefix(&format!("{who} left "))
        .and_then(|rest| rest.strip_suffix(" ago and no mailbox server is known to hold the message, so it was not sent. It is delivered once a mailbox server is seen or that session is back; .mesh people list shows both."))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        age.ends_with('s') && age[..age.len() - 1].parse::<u64>().is_ok(),
        "{text}"
    );
    assert!(!err.log_text().contains(&who), "{}", err.log_text());
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    pair.stop_node_a().await;
}

/// A bulletin is still tried over a link to a peer that said it left: its fan-out
/// reports each recipient on its own row, so B, up and answering, gets it directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bulletin_is_still_tried_over_a_link_to_a_peer_that_said_it_left() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-bulletin-left-direct", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "news", None, None, None).unwrap();
    pair.recorder_b
        .queue(Script::Reply(Reply::Value(received_reply(&bulletin.id))));

    let sent = pair
        .node_a
        .send_peer_with(&b_instance, &bulletin, peer_send_options())
        .await
        .unwrap();

    assert_eq!(sent.via, PeerVia::Direct);
    assert_eq!(pair.recorder_b.seen_count(), 1);
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// An access request to a peer that said it left, with A's path to it expired, is not
/// tried over a link either: it is stored with the propagation node at once and reads
/// pending, saying B left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_to_a_peer_that_said_it_left_is_held_without_a_link() {
    let (pair, mut node) = pair_with_propagation_node("request-access-left-held").await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    let left_at = SystemTime::now();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
        LeftMark::Marked
    );
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let request = access_request("acc-left", &["src/x.rs"], "need it");

    let outcome = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap();

    assert_eq!(
        outcome,
        AccessRequestOutcome {
            id: "acc-left".to_string(),
            status: AccessOutcome::Pending,
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::Left(left_at)),
        }
    );
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    node.next_received().await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// An access request to a peer that said it left, while A holds only the path it
/// heard before then, is stored with the propagation node at once with no link tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_to_a_peer_that_said_it_left_with_a_path_from_before_is_held() {
    let (pair, mut node) = pair_with_propagation_node("request-access-left-old-path").await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let left_at = SystemTime::now();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
        LeftMark::Marked
    );
    assert!(pair.node_a.path_known(&b_instance).await);
    let request = access_request("acc-left-old", &["src/x.rs"], "need it");

    let asked = Instant::now();
    let outcome = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap();
    let waited = asked.elapsed();

    assert_eq!(
        outcome,
        AccessRequestOutcome {
            id: "acc-left-old".to_string(),
            status: AccessOutcome::Pending,
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::Left(left_at)),
        }
    );
    assert!(waited < PATH_REQUEST_TIMEOUT, "{waited:?}");
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    node.next_received().await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// An access request to a peer that said it left, once A has heard a path to it
/// since, goes over the link and reads the peer's own answer; nothing is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_to_a_peer_that_said_it_left_with_a_path_heard_since_goes_over_the_link()
{
    let (pair, mut node) = pair_with_propagation_node("request-access-left-routed").await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    path_to_b_heard_again(&pair).await;
    pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
        ("v", Value::from(PEER_WIRE_VERSION)),
        ("id", Value::from("acc-left-routed")),
        ("status", Value::from("pending")),
    ]))));
    let request = access_request("acc-left-routed", &["src/x.rs"], "need it");

    let outcome = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap();

    assert_eq!(
        outcome,
        AccessRequestOutcome {
            id: "acc-left-routed".to_string(),
            status: AccessOutcome::Pending,
            via: PeerVia::Direct,
            departed: None,
        }
    );
    assert_eq!(pair.recorder_b.seen_count(), 1);
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// The same request with no path held and no propagation node known: no link is
/// tried and nothing is queued; the requester gets the unreachable wording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_to_a_peer_that_said_it_left_with_no_node_reads_unreachable() {
    let pair = NodePair::start("request-access-left-no-node").await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    assert_eq!(
        pair.node_a
            .peers()
            .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let request = access_request("acc-left-none", &["src/x.rs"], "need it");

    let err = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap_err();

    assert_eq!(err, AccessError::NoPropagationNode);
    assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
    pair.stop_node_a().await;
}

/// An access request to a gone peer whose path expired is stored with the propagation
/// node once no path comes back when asked for, and says B has no route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_to_a_gone_peer_with_no_path_is_held_saying_it_has_no_route() {
    let (pair, mut node) = pair_with_propagation_node("request-access-no-route-held").await;
    pair.introduce_b_to_a().await;
    let b_hash = pair.responder.desc.address_hash;
    let b_instance = b_hash.to_hex_string();
    let last_seen = pair.node_a.peers().get(&b_instance).unwrap().last_seen;
    pair.stop_b().await;
    let transport = pair.node_a.transport_handle().await.unwrap();
    assert!(transport.expire_path(&b_hash).await, "A held a path to B");
    let request = access_request("acc-no-route", &["src/x.rs"], "need it");

    let outcome = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap();

    assert_eq!(
        outcome,
        AccessRequestOutcome {
            id: "acc-no-route".to_string(),
            status: AccessOutcome::Pending,
            via: PeerVia::StoreAndForward,
            departed: Some(Departure::NoRoute { last_seen }),
        }
    );
    node.next_received().await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

mod stalled_upload_fallback_tests {
    use super::*;

    /// What a request sent as a resource ends with when its upload never completes,
    /// as `a_request_whose_upload_never_completes_is_not_silence` stages it on a bare
    /// link. A live node's requests always fit one packet, so the tests here hand the
    /// node that error in place of the wire.
    fn stalled_upload(path: &str) -> RequestError {
        RequestError::RequestIncomplete {
            path: path.to_string(),
            after: SHORT_REQUEST_TIMEOUT,
        }
    }

    fn hello() -> OutboundPeer {
        OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap()
    }

    /// The peer never had the whole message, so storing it with the propagation node
    /// cannot deliver it twice: the send reads as store-and-forward, not the retry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_whose_upload_stalled_is_stored_with_the_propagation_node() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-stalled-upload", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let message = hello();
        pair.node_a.fail_next_request(stalled_upload("/message"));

        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::StoreAndForward,
                departed: None,
            }
        );
        let received = node.next_received().await;
        let stored = stored_peer(
            received.bytes(),
            &pair.responder.identity,
            &pair.a_desc.identity,
        );
        assert!(
            matches!(stored, PeerLxmf::Peer(ref peer) if peer.id == message.id),
            "{stored:?}"
        );
        assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// The first link never came up and the retry's carried the message, unanswered:
    /// the send says it may have arrived, names the session and where a reply shows,
    /// and stores nothing with the propagation node, which would deliver it twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_sent_on_a_late_link_may_have_arrived_and_is_not_stored() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-late-link", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.node_a
            .fail_next_request(RequestError::LateLinkUnanswered {
                path: "/message".to_string(),
                after: Duration::from_secs(30),
            });

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &hello(), peer_send_options())
            .await
            .unwrap_err();

        let who = pair
            .node_a
            .owner_namer()
            .who(pair.node_a.identity_at(&b_instance).as_deref(), &b_instance)
            .to_string();
        assert_eq!(
            err,
            SendError::MayHaveArrived {
                destination: b_instance.clone(),
                who: who.clone(),
                after: Duration::from_secs(30),
            }
        );
        assert_eq!(
            err.to_string(),
            format!(
                "Sent to {who} but no acknowledgement came within 30 s; it may have arrived - .mesh messaging inbox shows a reply"
            )
        );
        assert_eq!(err.class(), "may_have_arrived");
        assert!(
            err.log_text().contains(short(&b_instance)) && !err.log_text().contains(&who),
            "{}",
            err.log_text()
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// With no propagation node known, a stalled upload says nothing was queued
    /// rather than that the peer stayed silent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_whose_upload_stalled_with_no_node_reports_no_propagation_node() {
        let pair = NodePair::start_with("request-peer-stalled-no-node", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.node_a.fail_next_request(stalled_upload("/message"));

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &hello(), peer_send_options())
            .await
            .unwrap_err();

        assert_eq!(err, SendError::NoPropagationNode);
        pair.stop_node_a().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_whose_upload_stalled_is_stored_with_the_propagation_node() {
        let (pair, mut node) = pair_with_propagation_node("request-access-stalled-upload").await;
        let (ghost, ghost_desc) = ghost_destination();
        let request = access_request("acc-1", &["src/x.rs"], "need the struct");
        pair.node_a.fail_next_request(stalled_upload("/access"));

        let outcome = pair
            .node_a
            .request_access_wire(&ghost_desc, &request, fallback_access_options())
            .await
            .unwrap();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-1".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::StoreAndForward,
                departed: None,
            }
        );
        let received = node.next_received().await;
        let stored = stored_access(received.bytes(), &ghost, &pair.a_desc.identity);
        assert!(
            matches!(stored, AccessMessage::Access { request: ref got, .. } if *got == request),
            "{stored:?}"
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A knock the peer never had whole drew no answer, as a silent link does, so it
    /// is stored as unanswered rather than read as the peer being out of reach.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knock_whose_upload_stalled_is_stored_as_unanswered() {
        let (pair, mut node) = pair_with_propagation_node("request-knock-stalled-upload").await;
        let (ghost, ghost_desc) = ghost_destination();
        pair.node_a.fail_next_request(stalled_upload("/knock"));

        let outcome = pair
            .node_a
            .knock_with(
                &ghost_desc,
                &KnockIntro::new("anyone home").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            KnockOutcome {
                via: KnockVia::StoreAndForward,
                fallback: Some(KnockFallback::Unanswered),
            }
        );
        let received = node.next_received().await;
        let knock = stored_knock(received.bytes(), &ghost, &pair.a_desc.identity);
        assert!(
            matches!(knock, KnockMessage::Knock { intro: Some(ref intro), .. } if intro == "anyone home"),
            "{knock:?}"
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knock_whose_upload_stalled_with_no_node_is_unanswered() {
        let pair = NodePair::start("request-knock-stalled-no-node").await;
        let (_, ghost_desc) = ghost_destination();
        pair.node_a.fail_next_request(stalled_upload("/knock"));

        let err = pair
            .node_a
            .knock_with(
                &ghost_desc,
                &KnockIntro::new("anyone home").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap_err();

        assert_eq!(
            err,
            KnockError::Unanswered {
                who: pair
                    .node_a
                    .who_at(&ghost_desc.address_hash.to_hex_string())
                    .to_string(),
            }
        );
        pair.stop_node_a().await;
    }
}

/// Node B answers the message with a response frame one byte over the path cap, sent
/// as a Resource. The library refuses the advertisement, so the send fails as
/// `ResponseOversize` naming the cap; the exchange reached the peer, so it is
/// a direct failure with nothing stored, and the propagation node known to A is never
/// posted to.
///
/// The over-cap reply is the only way to reach a direct failure from this surface. A
/// request from a live node never travels as a Resource: nodes join at the TCP client
/// default MTU, so the link MDU is far above every per-field cap on a message. And a
/// packet-form request over the responder's cap is dropped by the library without an
/// answer, which times out and does fall back. So a rejected request advertisement
/// cannot be pinned here; the over-cap reply pins the same class.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversize_peer_message_reply_is_a_direct_failure_and_never_stored() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-oversize-no-fallback", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    pair.recorder_b.queue(Script::Hang);
    let message = OutboundPeer::new(
        PeerKind::Message,
        "are you there",
        Some("ping"),
        None,
        Some(serde_json::json!({ "n": 1 })),
    )
    .unwrap();
    let before = pair.recorder_b.seen_count();

    let node_a = pair.node_a.clone();
    let in_flight = tokio::spawn(async move {
        node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
    });
    wait_until("node B to hold the request", || {
        pair.recorder_b.seen_count() > before
    })
    .await;
    let seen = pair.recorder_b.last();
    let body = compressible_response_body(MAX_REQUEST_PAYLOAD_BYTES);
    answer_pair_as_resource(
        &pair,
        &seen,
        oversize_response(seen.request_id, body, MAX_REQUEST_PAYLOAD_BYTES),
    )
    .await;
    let answered = Instant::now();
    let err = timeout(INTEROP_TIMEOUT, in_flight)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        answered.elapsed() < SHORT_REQUEST_TIMEOUT,
        "the refusal is immediate, not a timeout"
    );
    assert_eq!(
        err,
        SendError::Direct(RequestError::ResponseOversize {
            max: MAX_REQUEST_PAYLOAD_BYTES,
        })
    );
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B offers the reply as a resource and cancels it straight after, both while
/// node A's interface manager is held, so A reads the advertisement and the cancel
/// back to back once the hold lifts: it takes the reply on, then sees it fail. A live
/// node's link MDU is wide enough that a reply under the cap crosses in one part, so
/// there is no mid-transfer moment to cancel in; this ordering is the one way a reply
/// resource fails on a node after it was accepted. Returns the instant the hold lifted.
async fn answer_pair_as_resource_then_cancel(
    pair: &NodePair,
    seen: &Seen,
    bytes: Vec<u8>,
) -> Instant {
    let transport = pair.node_a.transport().await.unwrap();
    let manager = transport.iface_manager();
    let held = manager.lock().await;
    let hash = pair
        .responder
        .transport
        .send_response_resource(
            &seen.link_id,
            seen.request_id.to_bytes().to_vec(),
            bytes,
            None,
        )
        .await
        .unwrap();
    let cancelled = pair
        .responder
        .transport
        .cancel_resource(&seen.link_id, hash)
        .await
        .unwrap();
    assert!(cancelled, "the reply was still being sent");
    let lifted = Instant::now();
    drop(held);
    lifted
}

/// Node B offers the message's reply as a resource and gives it up before node A has
/// it, which is how a peer that goes away mid-answer looks from A. The failed transfer
/// is a link failure, one of the three classes that mean the peer may not have heard,
/// so the send falls back: the message is stored with the propagation node, the
/// sender hears `StoreAndForward`, and it hears it when the transfer fails rather
/// than when the direct budget runs out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_resource_that_fails_mid_transfer_stores_the_message_with_the_propagation_node() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-reply-failed-fallback", trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    pair.recorder_b.queue(Script::Hang);
    let message = OutboundPeer::new(
        PeerKind::Message,
        "are you there",
        Some("ping"),
        None,
        Some(serde_json::json!({ "n": 1 })),
    )
    .unwrap();
    let expected_id = message.id.clone();
    let options = PeerSendOptions {
        request: RequestOptions {
            request_timeout: TRANSFER_REQUEST_TIMEOUT,
            ..RequestOptions::default()
        },
        propagation: PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..Default::default()
        },
        store_and_forward: true,
    };
    let before = pair.recorder_b.seen_count();

    let node_a = pair.node_a.clone();
    let in_flight =
        tokio::spawn(async move { node_a.send_peer_with(&b_instance, &message, options).await });
    wait_until("node B to hold the request", || {
        pair.recorder_b.seen_count() > before
    })
    .await;
    let seen = pair.recorder_b.last();
    let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
    RngCore::fill_bytes(&mut OsRng, &mut random);
    let bytes = ResponseFrame::new(seen.request_id, Value::Binary(random)).encode();
    assert!(bytes.len() <= MAX_REQUEST_PAYLOAD_BYTES);
    let cancelling = answer_pair_as_resource_then_cancel(&pair, &seen, bytes).await;
    let sent = timeout(INTEROP_TIMEOUT, in_flight)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let settled_in = cancelling.elapsed();
    assert_eq!(
        sent,
        SendOutcome {
            id: expected_id.clone(),
            via: PeerVia::StoreAndForward,
            departed: None,
        }
    );
    assert!(
        settled_in < TRANSFER_REQUEST_TIMEOUT / 2,
        "the send waited out its direct budget instead of the failed transfer: {settled_in:?}"
    );
    let received = node.next_received().await;
    let stored = stored_peer(
        received.bytes(),
        &pair.responder.identity,
        &pair.a_desc.identity,
    );
    match stored {
        PeerLxmf::Peer(peer) => {
            assert_eq!(peer.kind, PeerKind::Message);
            assert_eq!(peer.id, expected_id);
            assert_eq!(peer.content, "are you there");
        }
        other => panic!("the node stored something other than the message: {other:?}"),
    }
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B answers the message with a resource whose bytes are no response frame at
/// all. The reply reached node A, so this is not one of the peer-unreachable classes:
/// the send fails directly as `Decode` naming the response frame, and the
/// propagation node known to A is never posted to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undecodable_peer_message_reply_is_a_direct_failure_and_never_stored() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-undecodable-no-fallback", trusting_b)
            .await;
    pair.introduce_b_to_a().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    pair.recorder_b.queue(Script::Hang);
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    let before = pair.recorder_b.seen_count();

    let node_a = pair.node_a.clone();
    let in_flight = tokio::spawn(async move {
        node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
    });
    wait_until("node B to hold the request", || {
        pair.recorder_b.seen_count() > before
    })
    .await;
    let seen = pair.recorder_b.last();
    // 0xc1 is the one byte msgpack never assigns, so no decoder reads a frame here.
    answer_pair_as_resource(&pair, &seen, vec![0xc1; 64]).await;
    let answered = Instant::now();
    let err = timeout(INTEROP_TIMEOUT, in_flight)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        answered.elapsed() < SHORT_REQUEST_TIMEOUT,
        "the failure is immediate, not a timeout"
    );
    assert_eq!(
        err,
        SendError::Direct(RequestError::Decode("response frame".to_string()))
    );
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B's dispatcher knows node A's identity but trusts none of its instances, so
/// the message is refused over the link; a refusal is the peer saying no, and nothing
/// is stored behind its back even with a propagation node known. The refused request
/// is itself A's knock on B, surfaced there without an intro. A reads which side has
/// not trusted whom, by B's announced name and A's own full hash, never the wire code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_peer_message_is_never_stored() {
    let (pair, mut node) =
        pair_with_propagation_node_trusting("request-peer-refused", trusting_b).await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default().identity(&a_identity, false),
        "request-peer-refused-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let message = OutboundPeer::new(PeerKind::Message, "let me in", None, None, None).unwrap();

    let err = pair
        .node_a
        .send_peer_with(&b_instance, &message, peer_send_options())
        .await
        .unwrap_err();

    // Pins the decline's kind; keep it an exact comparison, not a matches!.
    assert_eq!(
        err,
        SendError::Declined(PeerDecline::refused(
            &b_instance,
            Some(&unnamed_who(
                &pair.responder.desc.identity.address_hash.to_hex_string(),
                &b_instance
            )),
            a_instance.clone(),
        ))
    );
    let text = err.to_string();
    assert!(
        text.starts_with(&format!(
            "\"{}\" refused the request: it has not trusted this session ({a_instance}).",
            unnamed_who(
                &pair.responder.desc.identity.address_hash.to_hex_string(),
                &b_instance
            )
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(".mesh access trust session {a_instance}")),
        "{text}"
    );
    assert!(text.ends_with("(You do trust them.)"), "{text}");
    assert!(!text.contains("0xf1"), "{text}");
    assert!(!text.contains("no access"), "{text}");
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    wait_until("node B to surface the refused request as a knock", || {
        surface.count() == 1
    })
    .await;
    let (source, origin, text) = surface.only();
    assert_eq!(source, Source::Knock);
    assert_eq!(origin, NoticeOrigin::Peer(a_identity[..8].to_string()));
    assert!(
        !text.contains("let me in"),
        "the message body never reaches the knock gate: {text}"
    );
    rig.cancel.cancel();
    pair.stop_node_a().await;
    node.stop().await;
}
