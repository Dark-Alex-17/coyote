use crate::mesh::Rfc3339;
use crate::mesh::connects::{CONNECT_RECORD_VERSION, ConnectRecord, ConnectStore};
use crate::mesh::invites::InviteScope;
use crate::mesh::message::{OutboundPeer, PeerKind, PeerVia};
use crate::mesh::people::listing::{PeerRow, listing};
use crate::mesh::request::{RefusalCode, Reply, RequestError, STATUS_PATH};
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{MeshOn, started_runtime};
use crate::mesh::trust::TrustOptions;

use rmpv::Value;
use std::collections::HashMap;
use std::time::SystemTime;

/// Whether node A's people list marks node B as waiting on A's reply code.
fn b_awaits_reply(pair: &NodePair, b_hex: &str) -> bool {
    listing(&pair.node_a, pair.node_a.listed_peers(), &HashMap::new())
        .into_iter()
        .find(|row| matches!(&row.row, PeerRow::Heard(peer, ..) if peer.destination_hash == b_hex))
        .expect("node B is a heard row")
        .awaiting_reply
        .is_some()
}

/// Node A replied to node B's invite. A refusal and a request B lets time out say
/// nothing about the reply code, so the wait stays, in the file and in what the people
/// list reads; the first request B answers ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_answer_from_the_inviter_ends_the_wait_on_a_reply_code() {
    let pair = NodePair::start("pending-connect-answered").await;
    pair.introduce_b_to_a().await;
    let b_hex = pair.responder.desc.address_hash.to_hex_string();
    let store = ConnectStore::new(pair.node_a.cache_dir());
    store
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: b_hex.clone(),
            identity: Some(pair.responder.desc.identity.address_hash.to_hex_string()),
            scope: InviteScope::Session,
            created: Rfc3339::at(SystemTime::now()),
        })
        .unwrap();
    assert!(pair.node_a.pending_connect(&b_hex).is_some());
    assert!(b_awaits_reply(&pair, &b_hex));

    pair.recorder_b
        .queue(Script::Reply(Reply::Code(RefusalCode::NoAccess)));
    let refused = pair
        .node_a
        .request(
            &pair.responder.desc,
            STATUS_PATH,
            Value::Nil,
            short_options(),
        )
        .await;
    assert_eq!(refused, Err(RequestError::Refused(RefusalCode::NoAccess)));
    assert_eq!(store.list().unwrap().len(), 1);
    assert!(b_awaits_reply(&pair, &b_hex));

    pair.recorder_b.queue(Script::Hang);
    let unanswered = pair
        .node_a
        .request(
            &pair.responder.desc,
            STATUS_PATH,
            Value::Nil,
            short_options(),
        )
        .await;
    assert_eq!(unanswered, Err(timed_out(STATUS_PATH)));
    assert_eq!(store.list().unwrap().len(), 1);
    assert!(b_awaits_reply(&pair, &b_hex));

    pair.node_a
        .request(
            &pair.responder.desc,
            STATUS_PATH,
            Value::Nil,
            short_options(),
        )
        .await
        .unwrap();
    assert!(store.list().unwrap().is_empty());
    assert_eq!(pair.node_a.pending_connect(&b_hex), None);
    assert!(!b_awaits_reply(&pair, &b_hex));
    pair.responder.stop().await;
}

/// A message node B takes over a link is an answer from B like any other, so it ends the
/// wait on node A's reply code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_message_send_ends_the_wait_on_a_reply_code() {
    let pair = NodePair::start_with("pending-connect-direct-send", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let b_hex = pair.responder.desc.address_hash.to_hex_string();
    let store = ConnectStore::new(pair.node_a.cache_dir());
    store
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: b_hex.clone(),
            identity: Some(pair.responder.desc.identity.address_hash.to_hex_string()),
            scope: InviteScope::Session,
            created: Rfc3339::at(SystemTime::now()),
        })
        .unwrap();
    assert!(b_awaits_reply(&pair, &b_hex));

    pair.recorder_b.queue(Script::Acknowledge);
    let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();
    let sent = pair.node_a.send_peer(&b_hex, &message).await.unwrap();

    assert_eq!(sent.via, PeerVia::Direct);
    assert!(store.list().unwrap().is_empty());
    assert_eq!(pair.node_a.pending_connect(&b_hex), None);
    assert!(!b_awaits_reply(&pair, &b_hex));
    pair.responder.stop().await;
}

/// A user you trusted through their invite, none of whose sessions has been seen yet,
/// still gets a people list row while your reply code waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inviter_not_yet_seen_is_listed_while_your_reply_code_waits() {
    let started = started_runtime("pending-connect-unseen").await;
    let runtime = &started.runtime;
    let identity = "aa".repeat(16);
    let destination = "bb".repeat(16);
    runtime
        .trust()
        .trust_identity(
            &MeshOn(runtime.peers(), Default::default()),
            &identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    ConnectStore::new(runtime.cache_dir())
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: destination.clone(),
            identity: Some(identity.clone()),
            scope: InviteScope::User,
            created: Rfc3339::at(SystemTime::now()),
        })
        .unwrap();

    let rows = listing(runtime, runtime.listed_peers(), &HashMap::new());

    let (listed_identity, trust, awaiting_reply) = rows
        .iter()
        .find_map(|row| match &row.row {
            PeerRow::AwaitingOnly {
                destination: listed,
                identity,
                trust,
            } if *listed == destination => Some((identity.clone(), *trust, row.awaiting_reply)),
            _ => None,
        })
        .expect("the inviter has a row of its own");
    assert_eq!(listed_identity, Some(identity));
    assert_eq!(trust, "trusted");
    assert!(awaiting_reply.is_some());
}
