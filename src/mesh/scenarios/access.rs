use crate::hooks::HookEvent;
use crate::mesh::access::{
    AccessError, AccessMessage, AccessOutcome, AccessRequestOutcome, GrantKind,
};
use crate::mesh::decline::PeerDecline;
use crate::mesh::envoy::EnvoySink;
use crate::mesh::envoy_sessions::{EnvoyRole, EnvoyTurn, RememberedOf};
use crate::mesh::events::{MeshHooks, RecordingHookSink};
use crate::mesh::idle::NoticeOrigin;
use crate::mesh::knock::{
    KnockError, KnockFallback, KnockGate, KnockIntro, KnockMessage, KnockOutcome, KnockSurface,
    KnockVia,
};
use crate::mesh::knocks::KnockCache;
use crate::mesh::message::{
    Disposition, PEER_WIRE_VERSION, Part, PeerKind, PeerLxmf, PeerVia, RawPart, Route,
    from_request_body,
};
use crate::mesh::node::{KnockOptions, MeshSlot};
use crate::mesh::notify::Source;
use crate::mesh::peers::{PeerSighting, PeerTable};
use crate::mesh::pending::{
    CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy,
};
use crate::mesh::propagation::PropagationNode;
use crate::mesh::protocol::MESH_PROTOCOL_VERSION;
use crate::mesh::request as link;
use crate::mesh::request::Reply;
use crate::mesh::request::{
    ACCESS_PATH, Dispatcher, FETCH_PATH, KNOCK_PATH, LIST_PATH, MAX_REQUEST_PAYLOAD_BYTES,
    MESSAGE_PATH, STATUS_PATH,
};
use crate::mesh::request::{OriginName, PathHash};
use crate::mesh::request::{RefusalCode, RequestError};
use crate::mesh::shares::WriteScope;
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{
    INTEROP_TIMEOUT, TrustList, contains_bytes, map, started_runtime, wait_until,
};
use crate::mesh::trust::{IdentityStanding, Rule, ServedBy, TrustChange, TrustOptions};
use crate::mesh::{Rfc3339, destination_address, hex_lower, mesh_config_dir};
use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};

use rmpv::Value;
use std::fs;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, timeout};

fn short_knock_options() -> KnockOptions {
    KnockOptions {
        request: short_options(),
        ..KnockOptions::default()
    }
}

/// Node A knocks node B over a link. B's dispatcher answers `NoAccess`, which is the
/// knock landing: A reports `Direct`, B surfaces one line naming both full hashes and
/// the intro, and files the knock. A second knock lands too but is surfaced no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_knock_over_a_link_lands_as_direct_and_is_surfaced_once() {
    let pair = NodePair::start_as_started("request-knock-direct").await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default().identity(&a_identity, false),
        "request-knock-direct-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );
    assert!(
        pair.node_a.propagation_nodes().select().is_err(),
        "with no node heard, any fallback would have failed rather than reported Direct"
    );

    let outcome = pair
        .node_a
        .knock(
            Route::unasked(pair.responder.desc),
            &KnockIntro::new("hi from A").unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        KnockOutcome {
            via: KnockVia::Direct,
            fallback: None,
        }
    );
    wait_until("node B to surface the knock", || surface.count() == 1).await;
    let (source, origin, text) = surface.only();
    assert_eq!(source, Source::Knock);
    assert_eq!(origin, NoticeOrigin::Peer(a_identity[..8].to_string()));
    assert!(
        text.contains(&format!(
            "{} / {} asks you to trust them: \"hi from A\"",
            &a_identity[..8],
            &a_instance[..8]
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(".mesh access trust session {a_instance}")),
        "{text}"
    );
    assert!(
        text.contains(&format!(".mesh people info {a_instance}")),
        "{text}"
    );
    assert!(
        text.contains(&format!(".mesh access block user {a_identity}")),
        "{text}"
    );
    let cached = rig.gate.cache().list(SystemTime::now()).unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].identity_hash, a_identity);
    assert_eq!(cached[0].destination_hash, a_instance);
    assert_eq!(cached[0].intro.as_deref(), Some("hi from A"));

    let again = pair
        .node_a
        .knock(
            Route::unasked(pair.responder.desc),
            &KnockIntro::new("").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(again.via, KnockVia::Direct);
    wait_until("node B to file the second knock", || {
        rig.gate.cache().list(SystemTime::now()).unwrap().len() == 2
    })
    .await;
    assert_eq!(surface.count(), 1, "one line per instance per session");
    assert_eq!(
        rig.gate.cache().list(SystemTime::now()).unwrap()[0].intro,
        None
    );
    rig.cancel.cancel();
    pair.stop_node_a().await;
}

/// Node B knocks node A, where A is a started runtime with a slot installed over it:
/// the dispatcher `start` wired, the gate `start` built and the surface `install`
/// attached. B's identity is on A's list but its instance is not, so the knock is
/// refused `NoAccess` and the one line it earns reaches the slot's idle sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_knock_at_a_started_node_surfaces_through_its_installed_slot() {
    let pair = NodePair::start_with(
        "request-knock-installed-slot",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (_slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        KNOCK_PATH,
        pair.responder
            .envelope(KnockIntro::new("hello").unwrap().to_request_body()),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
    {
        let notes = idle.0.lock();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].source, Source::Knock);
        assert_eq!(
            notes[0].origin,
            NoticeOrigin::Peer(b_identity[..8].to_string())
        );
        assert!(notes[0].model_note.is_none());
        let text = notes[0].text.plain();
        assert!(
            text.contains(&format!(
                "{} / {} asks you to trust them: \"hello\"",
                &b_identity[..8],
                &b_instance[..8]
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access trust session {b_instance}")),
            "{text}"
        );
    }
    pair.stop_node_a().await;
}

/// Node B knocks node A as itself, naming its own instance.
async fn b_knocks_a(pair: &NodePair) -> Result<Value, RequestError> {
    link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        KNOCK_PATH,
        pair.responder
            .envelope(KnockIntro::new("hello").unwrap().to_request_body()),
        short_options(),
    )
    .await
}

/// How many knocks node A's knock file holds right now.
fn cached_knocks(pair: &NodePair) -> usize {
    pair.node_a
        .knock_gate()
        .cache()
        .list(SystemTime::now())
        .unwrap()
        .len()
}

/// The dispatcher logged `outcome` for a request from `id8`; the two halves are
/// separated by the link id, which the pair does not know.
fn assert_debug_logged_from(id8: &str, outcome: &str) {
    let from = format!("from {id8} on link ");
    let debugs = debug_snapshot();
    assert!(
        debugs
            .iter()
            .any(|message| message.contains(&from) && message.ends_with(outcome)),
        "no debug message from {id8} ends with {outcome:?}"
    );
}

/// B's identity is known to A, so B's first knock is filed and surfaced. Once A denies
/// B's instance, B's next knock is decoded and refused for the deny: nothing more is
/// filed and nothing more reaches the idle sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_of_an_instance_refuses_its_knock_without_filing_or_surfacing_it() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-knock-after-instance-deny",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();

    let err = b_knocks_a(&pair).await.unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the first knock to be filed", || cached_knocks(&pair) == 1).await;
    wait_until("the first knock to surface", || !idle.0.lock().is_empty()).await;
    trust
        .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
        .unwrap();

    let err = b_knocks_a(&pair).await.unwrap_err();

    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    assert_debug_logged_from(&b_identity[..8], "refused: DestinationDenied");
    assert_eq!(
        trust.authorize(&b_identity, &b_instance),
        crate::mesh::trust::Verdict {
            decision: crate::mesh::trust::Decision::Refuse,
            rule: Rule::DestinationDenied,
        }
    );
    assert_eq!(
        cached_knocks(&pair),
        1,
        "a denied instance's knock is not filed"
    );
    assert_eq!(
        idle.0.lock().len(),
        1,
        "a denied instance's knock is not surfaced"
    );
    pair.stop_node_a().await;
}

/// Once A blocks B's identity, B's knock is dropped before decode: it times out on B's
/// side, nothing is filed and nothing reaches the idle sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_of_an_identity_answers_its_knock_with_silence() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-knock-after-identity-block",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    trust
        .block_identity(slot.as_ref(), &b_identity, None, SystemTime::now())
        .unwrap();

    let err = b_knocks_a(&pair).await.unwrap_err();

    assert_eq!(err, timed_out(KNOCK_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: blocked identity");
    assert_eq!(cached_knocks(&pair), 0, "a blocked identity never knocks");
    assert!(idle.0.lock().is_empty());
    assert!(pair.node_a.knock_gate().tracked_identities().is_empty());
    pair.stop_node_a().await;
}

/// B's identity is known to A and its knock has been filed. Forgetting the identity, as
/// the forget verb does, erases the trust record and the knock, and B's next knock is a
/// stranger's: dropped before decode, nothing filed, nothing surfaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_of_an_identity_makes_its_later_knock_silent() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-knock-after-forget",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    let gate = pair.node_a.knock_gate();

    let err = b_knocks_a(&pair).await.unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the first knock to be filed", || cached_knocks(&pair) == 1).await;
    wait_until("the first knock to surface", || !idle.0.lock().is_empty()).await;
    assert_eq!(gate.tracked_identities(), vec![b_identity.clone()]);
    let forgotten = trust
        .forget_identity(slot.as_ref(), &b_identity, false)
        .unwrap();
    assert!(forgotten.identity_record);
    assert_eq!(gate.forget_identity(&b_identity).unwrap(), 1);
    assert_eq!(cached_knocks(&pair), 0);
    assert!(gate.tracked_identities().is_empty());
    assert!(pair.trust_records_of_others().is_empty());

    let err = b_knocks_a(&pair).await.unwrap_err();

    assert_eq!(err, timed_out(KNOCK_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
    assert_eq!(cached_knocks(&pair), 0, "a stranger's knock is not filed");
    assert!(gate.tracked_identities().is_empty());
    assert_eq!(idle.0.lock().len(), 1, "a stranger's knock is not surfaced");
    pair.stop_node_a().await;
}

/// Denying B's instance and then lifting the deny trusts nothing: B's identity is still
/// known, so its knock is filed and surfaced, and the instance is refused default-closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unblock_of_an_instance_leaves_the_peer_untrusted_and_knockable() {
    let pair = NodePair::start_with(
        "request-knock-after-instance-undeny",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    trust
        .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
        .unwrap();
    trust
        .undeny_destination(slot.as_ref(), &b_instance, false)
        .unwrap();
    assert!(trust.denied().is_empty());

    let err = b_knocks_a(&pair).await.unwrap_err();

    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;
    wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
    assert_eq!(
        trust.authorize(&b_identity, &b_instance),
        crate::mesh::trust::Verdict {
            decision: crate::mesh::trust::Decision::Refuse,
            rule: Rule::DefaultClosed,
        }
    );
    let records = pair.trust_records_of_others();
    assert_eq!(records.len(), 1, "{records:#?}");
    assert_eq!(records[0].hash, b_identity);
    assert!(!records[0].all_destinations);
    pair.stop_node_a().await;
}

/// B's identity is trusted for all destinations and B's own instance also carries a
/// bound record. Revoking B as a user, as `.mesh access revoke user` does, takes the
/// grant and the bound record: the identity entry stays on file granting nothing, so
/// B is known but not trusted. B's status request is refused rather than dropped, and
/// B's request to be trusted is filed and surfaced, so `.mesh access requests` lists it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrust_identity_takes_grant_and_record_and_files_the_users_knock() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-untrust-identity-own-record",
        |_| {},
        |responder| {
            let b_identity = responder.desc.identity.address_hash.to_hex_string();
            TrustList::default()
                .identity(&b_identity, true)
                .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();

    pair.status_of_a(&pair.responder.identity, Value::Nil).await;
    assert!(
        debug_snapshot().iter().any(
            |m| m.contains(&format!("from {} on link ", &b_identity[..8]))
                && m.contains("served: ")
        ),
        "B is served before the grant is withdrawn: {:#?}",
        debug_snapshot()
    );

    let revoked = trust
        .untrust_identity(slot.as_ref(), &b_identity, false)
        .unwrap();
    assert!(revoked.was_granting);
    assert_eq!(revoked.removed, vec![b_instance.clone()]);
    let records = trust.records();
    let identity_record = records
        .iter()
        .find(|record| record.hash == b_identity)
        .expect("the identity entry stays, granting nothing");
    assert!(!identity_record.all_destinations, "{identity_record:#?}");
    assert!(
        !records.iter().any(|record| record.hash == b_instance),
        "the bound destination record goes: {records:#?}"
    );
    assert_eq!(
        trust.authorize(&b_identity, &b_instance).rule,
        Rule::DefaultClosed
    );

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        STATUS_PATH,
        pair.responder.envelope(Value::Nil),
        short_options(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        RequestError::Refused(RefusalCode::NoAccess),
        "a known user's request is refused, not dropped"
    );
    let err = b_knocks_a(&pair).await.unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the knock to be filed", || cached_knocks(&pair) >= 1).await;
    wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
    pair.stop_node_a().await;
}

/// B's identity is trusted for all destinations and nothing else of B is on file.
/// Revoking B as a user with no instance bound keeps the identity entry, granting
/// nothing, so B is known, not a stranger: its next status request is refused, and its
/// request to be trusted is filed. Forgetting B makes the stranger whose request is
/// dropped before decode (B times out), with nothing filed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrust_identity_with_nothing_bound_leaves_a_known_user_and_forget_a_stranger() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-untrust-identity-nothing-bound",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let trust = pair.node_a.trust();

    pair.status_of_a(&pair.responder.identity, Value::Nil).await;
    assert_debug_logged_from(&b_identity[..8], "served: IdentityTrusted");

    let revoked = trust
        .untrust_identity(slot.as_ref(), &b_identity, false)
        .unwrap();
    assert!(revoked.was_granting && revoked.removed.is_empty());
    assert_eq!(
        trust.identity_standing(&b_identity),
        IdentityStanding::Trusted {
            all_destinations: false
        }
    );
    let err = b_knocks_a(&pair).await.unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;

    trust
        .forget_identity(slot.as_ref(), &b_identity, false)
        .unwrap();
    pair.node_a
        .knock_gate()
        .forget_identity(&b_identity)
        .unwrap();
    idle.0.lock().clear();
    let records = pair.trust_records_of_others();
    assert!(records.is_empty(), "{records:#?}");
    assert_eq!(
        trust.identity_standing(&b_identity),
        IdentityStanding::Unknown
    );

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        STATUS_PATH,
        pair.responder.envelope(Value::Nil),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(err, timed_out(STATUS_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
    assert_eq!(cached_knocks(&pair), 0);
    assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
    pair.stop_node_a().await;
}

/// Names are display only: B named by A's owner, and by the names B's card
/// advertised (recorded directly here), is still a stranger whose request A drops
/// unanswered; the drop leaves the names on file and logs none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_stranger_is_dropped_as_unknown() {
    install_log_collector();
    let pair =
        NodePair::start_with("request-named-stranger", |_| {}, |_| TrustList::default()).await;
    let (_slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_destination = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    let names = ["Quorra-rq1", "Quorra-rq2", "Quorra-rq3", "Quorra-rq4"];
    trust
        .set_person_alias(&b_identity, Some(names[0]), &[])
        .unwrap();
    trust
        .set_session_alias(&b_identity, &b_destination, Some(names[1]), &[])
        .unwrap();
    assert!(
        trust
            .record_advertised(&b_identity, &b_destination, Some(names[2]), Some(names[3]))
            .unwrap()
    );
    assert_eq!(
        trust.identity_standing(&b_identity),
        IdentityStanding::Unknown
    );

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        STATUS_PATH,
        pair.responder.envelope(Value::Nil),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(err, timed_out(STATUS_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
    assert_eq!(cached_knocks(&pair), 0);
    assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
    assert!(pair.trust_records_of_others().is_empty());
    let people = trust.people(&[]);
    assert_eq!(
        people.person(&b_identity).map(|alias| alias.text.as_str()),
        Some(names[0])
    );
    assert_eq!(
        people
            .session(&b_identity, &b_destination)
            .map(|alias| alias.text.as_str()),
        Some(names[1])
    );
    let logged: Vec<String> = crate::testing::debug_snapshot()
        .into_iter()
        .chain(crate::testing::info_snapshot())
        .chain(crate::testing::warn_snapshot())
        .collect();
    for name in names {
        assert!(
            !logged.iter().any(|line| line.contains(name)),
            "{name} was logged"
        );
    }
    pair.stop_node_a().await;
}

/// B's identity is trusted for all destinations and B's instance carries a bound
/// record, but B has not been heard yet (no peer row). `block <destination>` removes
/// the record and writes the deny; `unblock <destination>` lifts the deny and reports
/// what serves the instance next. With the record gone and no peer row, nothing binds
/// the hash to B's identity, so the lift cannot name the grant; it says so rather than
/// "nothing", since B's very next status request is served under that grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unblock_of_an_unheard_instance_under_a_standing_grant_reports_its_identity_as_unresolved()
{
    install_log_collector();
    let pair = NodePair::start_with(
        "request-unblock-unheard-under-grant",
        |_| {},
        |responder| {
            let b_identity = responder.desc.identity.address_hash.to_hex_string();
            TrustList::default()
                .identity(&b_identity, true)
                .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
        },
    )
    .await;
    let (slot, _idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    assert!(
        pair.node_a.peers().get(&b_instance).is_none(),
        "B has not announced, so A holds no peer row for it"
    );

    trust
        .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
        .unwrap();
    let row = trust
        .records()
        .into_iter()
        .find(|record| record.hash == b_instance)
        .expect("the deny shows as a row");
    assert!(
        row.denied && row.identity.is_none(),
        "block removed the record and left the deny alone: {row:#?}"
    );
    let served_by = trust
        .undeny_destination(slot.as_ref(), &b_instance, false)
        .unwrap();
    assert!(trust.denied().is_empty());

    pair.status_of_a(&pair.responder.identity, Value::Nil).await;
    assert_debug_logged_from(&b_identity[..8], "served: IdentityTrusted");
    assert_eq!(
        served_by,
        ServedBy::Unresolved,
        "the lift must not report a standing the next request contradicts"
    );
    pair.stop_node_a().await;
}

/// Every store node A keeps of B at once: the identity record, a destination record of
/// another instance of B's with a deny over it, a filed knock, the gate's per-identity
/// state and an envoy thread. Forgetting the identity, as the forget verb does, leaves
/// none of them, and the trust file on disk names neither hash. A block is not seeded:
/// a blocked identity's knock is silenced, so no knock could be filed beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_of_an_identity_leaves_no_record_in_any_store() {
    let other_instance = hex_lower(&[0x5b; 16]);
    let pair = NodePair::start_with(
        "request-forget-sweeps-every-store",
        |config| config.envoy_memory.enabled = true,
        |responder| {
            let b_identity = responder.desc.identity.address_hash.to_hex_string();
            TrustList::default()
                .identity(&b_identity, false)
                .destination(&other_instance, &b_identity)
                .deny(&other_instance)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    let gate = pair.node_a.knock_gate();
    let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
    let names_b = |record: &crate::mesh::trust::TrustRecord| {
        record.hash == b_identity
            || record.hash == other_instance
            || record.identity.as_deref() == Some(b_identity.as_str())
    };

    let err = b_knocks_a(&pair).await.unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;
    wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
    pair.node_a
        .envoy_memory()
        .expect("an enabled store is opened at start")
        .save(
            &b_identity,
            crate::mesh::envoy_sessions::TEST_DESTINATION,
            "first",
            vec![
                EnvoyTurn {
                    role: EnvoyRole::User,
                    text: "where were we?".to_string(),
                    answered_by: None,
                    correlation: None,
                    interim: false,
                },
                EnvoyTurn {
                    role: EnvoyRole::Assistant,
                    text: "the build".to_string(),
                    answered_by: None,
                    correlation: None,
                    interim: false,
                },
            ],
            SystemTime::now(),
        )
        .unwrap();
    assert_eq!(
        trust
            .records()
            .iter()
            .filter(|record| names_b(record))
            .count(),
        2
    );
    assert_eq!(trust.denied().len(), 1);
    assert_eq!(gate.tracked_identities(), vec![b_identity.clone()]);
    assert_eq!(
        trust
            .remembered_envoy_threads(&b_identity)
            .unwrap()
            .unwrap(),
        RememberedOf {
            threads: 1,
            unreadable_stores: 0,
        }
    );
    let before = fs::read(&trust_path).unwrap();
    assert!(contains_bytes(&before, &b_identity));
    assert!(contains_bytes(&before, &other_instance));

    let forgotten = trust
        .forget_identity(slot.as_ref(), &b_identity, false)
        .unwrap();
    let knocks = gate.forget_identity(&b_identity).unwrap();

    assert_eq!(
        forgotten,
        crate::mesh::trust::Forgotten {
            identity_record: true,
            instances: vec![other_instance.clone()],
            denies: vec![other_instance.clone()],
            blocked: false,
            names: false,
            delegations: Default::default(),
        }
    );
    assert_eq!(knocks, 1);
    let records = trust.records();
    assert!(!records.iter().any(names_b), "{records:#?}");
    assert!(trust.denied().is_empty());
    assert!(trust.blocked().is_empty());
    assert!(
        gate.cache()
            .list(SystemTime::now())
            .unwrap()
            .iter()
            .all(|knock| knock.identity_hash != b_identity)
    );
    assert!(gate.tracked_identities().is_empty());
    assert_eq!(
        trust
            .remembered_envoy_threads(&b_identity)
            .unwrap()
            .unwrap(),
        RememberedOf {
            threads: 0,
            unreadable_stores: 0,
        }
    );
    let after = fs::read(&trust_path).unwrap();
    assert!(!contains_bytes(&after, &b_identity));
    assert!(!contains_bytes(&after, &other_instance));
    pair.stop_node_a().await;
}

/// B's identity is trusted for all destinations and B's own instance carries a bound
/// record; A has heard B announce. A blocks the instance, then the whole identity, then
/// lifts the instance block alone: the lift names the identity's block as what still
/// refuses the instance, and B's status request is dropped in silence. Lifting the
/// identity block trusts nothing (B is a stranger whose request is dropped), and the
/// remedy the instance line named, `.mesh access trust session <destination>`, is accepted afterwards
/// and serves B's next request on the destination tier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unblock_of_an_instance_under_a_blocked_identity_names_the_block_and_its_remedy_works() {
    install_log_collector();
    let pair = NodePair::start_with(
        "request-unblock-under-identity-block",
        |_| {},
        |responder| {
            let b_identity = responder.desc.identity.address_hash.to_hex_string();
            TrustList::default()
                .identity(&b_identity, true)
                .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let trust = pair.node_a.trust();
    pair.node_a.peers().observe(
        PeerSighting {
            destination_hash: b_instance.clone(),
            identity_hash: b_identity.clone(),
            name_hash: hex_lower(&pair.responder.origin().0),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
        },
        SystemTime::now(),
    );

    trust
        .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
        .unwrap();
    trust
        .block_identity(slot.as_ref(), &b_identity, None, SystemTime::now())
        .unwrap();
    let served_by = trust
        .undeny_destination(slot.as_ref(), &b_instance, false)
        .unwrap();

    assert_eq!(
        served_by,
        ServedBy::IdentityBlocked(b_identity.clone()),
        "the lift names the block that still refuses the instance"
    );
    assert!(trust.denied().is_empty(), "the deny alone went");
    assert_eq!(
        trust.identity_standing(&b_identity),
        IdentityStanding::Blocked,
        "unblocking the instance does not touch the identity's block"
    );
    let status = || {
        link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
    };
    assert_eq!(status().await.unwrap_err(), timed_out(STATUS_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: blocked identity");

    trust
        .unblock_identity(slot.as_ref(), &b_identity, false)
        .unwrap();

    assert_eq!(
        trust.identity_standing(&b_identity),
        IdentityStanding::Unknown,
        "lifting the identity block trusts nothing"
    );
    let records = pair.trust_records_of_others();
    assert!(records.is_empty(), "{records:#?}");
    assert_eq!(status().await.unwrap_err(), timed_out(STATUS_PATH));
    assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
    assert_eq!(cached_knocks(&pair), 0);
    assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());

    let change = trust
        .trust_destination(
            slot.as_ref(),
            &b_instance,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .expect("the remedy the unblock line names is accepted once the identity block is lifted");
    assert_eq!(change.change, TrustChange::Added);

    pair.status_of_a(&pair.responder.identity, Value::Nil).await;

    assert_debug_logged_from(&b_identity[..8], "served: DestinationTrusted");
    pair.stop_node_a().await;
}

/// Node A is already trusted from the instance it knocks from. `/knock` still answers
/// nil, but B's dispatcher hands nothing to its knock sink: no line, no cache file, no
/// gate state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_instance_calling_knock_is_acknowledged_and_never_reaches_the_sink() {
    install_log_collector();
    let pair = NodePair::start_as_started("request-knock-trusted").await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    let (trust, tmp) = TrustList::default()
        .destination(&a_instance, &a_identity)
        .open("request-knock-trusted-gate");
    let sink = Arc::new(SpySink::default());
    pair.responder
        .adapter
        .set_handler(Arc::new(Dispatcher::new(trust.clone(), sink.clone())));
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
    let gate = KnockGate::new(
        trust,
        peers,
        KnockCache::new(&tmp.path, 24),
        MeshHooks::default(),
    );
    let surface = Arc::new(RecordingSurface::default());
    gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);

    let outcome = pair
        .node_a
        .knock(
            Route::unasked(pair.responder.desc),
            &KnockIntro::new("already in").unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.via, KnockVia::Direct);
    assert_eq!(
        sink.count(),
        0,
        "the sink never hears from a trusted instance"
    );
    assert_eq!(surface.count(), 0);
    assert!(!gate.cache().path().exists());
    assert!(gate.tracked_identities().is_empty());
    assert_debug_logged(&format!("Mesh knock from {} on link ", &a_identity[..8]));
    assert_debug_logged(&format!(
        " is not a knock: already trusted from {}",
        &a_instance[..8]
    ));
    pair.stop_node_a().await;
}

/// A blocked identity hears nothing from the dispatcher, so its knock looks like an
/// unanswered knock to the knocker; with no propagation node heard, the knock fails by
/// name as unanswered, never as unreachable. Nothing reaches B's gate: no line, no
/// cache file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_identity_knocking_over_a_link_is_answered_with_silence() {
    let pair = NodePair::start_as_started("request-knock-blocked").await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default()
            .identity(&a_identity, false)
            .block(&a_identity),
        "request-knock-blocked-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );

    let err = pair
        .node_a
        .knock_with(
            &pair.responder.desc,
            &KnockIntro::new("let me in").unwrap(),
            short_knock_options(),
        )
        .await
        .unwrap_err();

    let dest = pair.responder.desc.address_hash.to_hex_string();
    let who = pair.node_a.who_at(&dest).to_string();
    assert!(who.ends_with(&format!(" / {}", &dest[..8])), "{who}");
    assert_eq!(err, KnockError::Unanswered { who });
    assert!(!err.to_string().contains("unreachable"), "{err}");
    assert_eq!(pair.responder.adapter.admitted_count(), 0);
    assert_eq!(surface.count(), 0);
    assert!(!rig.gate.cache().path().exists());
    assert!(rig.gate.tracked_identities().is_empty());
    rig.cancel.cancel();
    pair.stop_node_a().await;
}

/// The live pair with an empty trust list on the receiver: node A is a stranger to B,
/// so B drops the knock before decoding it, records nothing and says nothing, and the
/// link that came up stays silent until A's timeout. With no propagation node heard,
/// A is told the knock went unanswered and what a knock is for; the word
/// "unreachable" never appears, since the path to B was fine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_knocking_over_a_link_is_told_the_knock_went_unanswered() {
    let pair = NodePair::start_as_started("request-knock-stranger").await;
    pair.introduce_b_to_a().await;
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default(),
        "request-knock-stranger-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );
    assert!(pair.node_a.propagation_nodes().select().is_err());

    let err = pair
        .node_a
        .knock_with(
            &pair.responder.desc,
            &KnockIntro::new("anyone home").unwrap(),
            short_knock_options(),
        )
        .await
        .unwrap_err();

    let dest = pair.responder.desc.address_hash.to_hex_string();
    let who = pair.node_a.who_at(&dest).to_string();
    assert!(who.ends_with(&format!(" / {}", &dest[..8])), "{who}");
    assert_eq!(err, KnockError::Unanswered { who: who.clone() });
    assert_eq!(
        err.to_string(),
        format!(
            "Asked {who} to trust you; no answer. A request to be trusted is heard only by a session whose user already knows you (they trusted you, or another session of yours, before); for first contact, exchange session addresses and run `.mesh access trust session <who>` on both sides. No mailbox server is known yet to hold the request for it."
        )
    );
    assert_eq!(pair.responder.adapter.admitted_count(), 0);
    assert_eq!(surface.count(), 0);
    assert!(!rig.gate.cache().path().exists());
    assert!(rig.gate.tracked_identities().is_empty());
    rig.cancel.cancel();
    pair.stop_node_a().await;
}

/// The same silent receiver with a propagation node heard: the knock is stored as
/// before, and the outcome says the link went unanswered rather than that the peer
/// was out of reach, so the caller's report can say what a knock is for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_knock_with_a_propagation_node_is_stored_as_unanswered() {
    install_log_collector();
    let (pair, mut node) = pair_with_propagation_node("request-knock-stranger-fallback").await;
    pair.introduce_b_to_a().await;
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default(),
        "request-knock-stranger-fallback-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );

    let outcome = pair
        .node_a
        .knock_with(
            &pair.responder.desc,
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
    let knock = stored_knock(
        received.bytes(),
        &pair.responder.identity,
        &pair.a_desc.identity,
    );
    assert!(
        matches!(knock, KnockMessage::Knock { intro: Some(ref intro), .. } if intro == "anyone home"),
        "{knock:?}"
    );
    let dest8 = pair.responder.desc.address_hash.to_hex_string()[..8].to_string();
    assert_debug_logged(&format!(
        "Mesh knock to {dest8} drew no answer over the link (No response to the mesh request /knock within "
    ));
    assert!(
        !debug_snapshot()
            .iter()
            .any(|line| line.contains(&format!("Mesh knock to {dest8} could not be delivered"))),
        "a silent peer is not an undeliverable one"
    );
    assert_eq!(surface.count(), 0);
    node.nothing_else_received();
    rig.cancel.cancel();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node A knocks a destination it has no path to, with a propagation node learned:
/// the knock is stored there, signed by A, decryptable by the ghost alone, and names
/// A's origin so the ghost recomputes A's instance from it. A nearer node that takes
/// no posts is passed over, as it is for a peer message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_knock_falls_back_to_the_propagation_node() {
    install_log_collector();
    let (pair, mut node) = pair_with_propagation_node("request-knock-fallback").await;
    let (ghost, ghost_desc) = ghost_destination();
    let (_, decoy_desc) = ghost_destination();
    let table = pair.node_a.propagation_nodes();
    table.observe(
        PropagationNode {
            destination: decoy_desc,
            stamp_cost: 0,
            per_transfer_limit_kb: 256,
            propagation_enabled: false,
        },
        0,
        SystemTime::now(),
    );
    assert_eq!(
        table.select().unwrap().destination.address_hash,
        decoy_desc.address_hash,
        "the fetch picker would take the decoy"
    );

    let outcome = pair
        .node_a
        .knock_with(
            &ghost_desc,
            &KnockIntro::new("let me in").unwrap(),
            fallback_knock_options(),
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        KnockOutcome {
            via: KnockVia::StoreAndForward,
            fallback: Some(KnockFallback::Unreachable),
        }
    );
    let received = node.next_received().await;
    let knock = stored_knock(received.bytes(), &ghost, &pair.a_desc.identity);
    let origin = OriginName::of(&pair.a_desc.name);
    assert_eq!(
        knock,
        KnockMessage::Knock {
            name_hash: origin.0,
            intro: Some("let me in".to_string()),
        }
    );
    assert_eq!(
        destination_address(&origin.0, &pair.a_desc.identity.address_hash).to_hex_string(),
        pair.node_a.destination_hash().await
    );
    let ghost_hex = ghost_desc.address_hash.to_hex_string();
    let dest8 = &ghost_hex[..8];
    assert_debug_logged(&format!(
        "Mesh knock to {dest8} could not be delivered over a link (The mesh connection failed: session {dest8} is not reachable)"
    ));
    let offenders: Vec<String> = debug_snapshot()
        .into_iter()
        .chain(warn_snapshot())
        .filter(|line| line.contains(dest8))
        .collect();
    assert!(
        !offenders.iter().any(|line| line.contains(&ghost_hex)),
        "the fallback line must carry the destination truncated, never as a 32-hex run: {offenders:#?}"
    );
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// A refusal is the knock landing, so a reachable peer's `NoAccess` never reaches the
/// propagation node even when one is known.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_knock_is_direct_and_leaves_the_propagation_node_alone() {
    let (pair, mut node) = pair_with_propagation_node("request-knock-refused-no-fallback").await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let surface = Arc::new(RecordingSurface::default());
    let rig = knock_rig(
        &pair.responder,
        &TrustList::default().identity(&a_identity, false),
        "request-knock-refused-no-fallback-gate",
        Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
    );

    let outcome = pair
        .node_a
        .knock_with(
            &pair.responder.desc,
            &KnockIntro::new("hi from A").unwrap(),
            fallback_knock_options(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.via, KnockVia::Direct);
    wait_until("node B to surface the knock", || surface.count() == 1).await;
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    rig.cancel.cancel();
    pair.stop_node_a().await;
    node.stop().await;
}

/// A reachable peer answering `/knock` with any refusal other than `NoAccess` did not
/// file the knock and is not unreachable either: the knocker gets the refusal back as
/// a direct failure, and the propagation node known to it is never posted to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_other_than_no_access_is_a_direct_failure_and_never_stored() {
    install_log_collector();
    let (pair, mut node) = pair_with_propagation_node("request-knock-throttled-no-fallback").await;
    pair.introduce_b_to_a().await;
    pair.recorder_b
        .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));

    let err = pair
        .node_a
        .knock_with(
            &pair.responder.desc,
            &KnockIntro::new("hi from A").unwrap(),
            fallback_knock_options(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        err,
        KnockError::Direct(RequestError::Refused(RefusalCode::Throttled))
    );
    assert_eq!(
        err.to_string(),
        "The request to be trusted could not be sent: That session refused the request: throttled (0xf6). Wait a minute and try again"
    );
    assert!(!err.to_string().contains(".mesh people list"), "{err}");
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(KNOCK_PATH));
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    // The log collector is process wide, so both lines are matched on this knock's
    // own destination: another test's fallback must not satisfy or spoil them.
    let dest8 = pair.responder.desc.address_hash.to_hex_string()[..8].to_string();
    assert_debug_logged(&format!(
        "Mesh knock to {dest8} was not filed over the link: "
    ));
    assert!(
        !debug_snapshot().iter().any(|line| {
            line.contains(&format!("Mesh knock to {dest8} could not be delivered"))
                || (line.contains(&dest8) && line.contains("storing it with propagation node"))
        }),
        "no fallback may be attempted for a refusal"
    );
    pair.stop_node_a().await;
    node.stop().await;
}

/// With no path to the peer and no propagation node heard, the knock fails by name
/// and points at the command that lists the nodes heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_knock_with_no_propagation_node_fails_by_name() {
    let started = started_runtime("request-knock-no-node").await;
    let (_, ghost_desc) = ghost_destination();
    assert!(started.runtime.propagation_nodes().select().is_err());

    let err = started
        .runtime
        .knock_with(
            &ghost_desc,
            &KnockIntro::new("anyone there").unwrap(),
            fallback_knock_options(),
        )
        .await
        .unwrap_err();

    assert_eq!(err, KnockError::NoPropagationNode);
    assert!(err.to_string().contains(".mesh people list"), "{err}");
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// Node A asks a destination it has no path to for access, with a propagation node
/// learned: the request is stored there, signed by A, decryptable by the ghost alone,
/// carrying the id, the paths and the reason, and naming A's origin so the ghost
/// recomputes A's instance from it. The requester reads it as pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_access_request_falls_back_to_the_propagation_node() {
    let (pair, mut node) = pair_with_propagation_node("request-access-fallback").await;
    let (ghost, ghost_desc) = ghost_destination();
    let request = access_request("acc-1", &["src/x.rs", "docs/y.md"], "need the struct");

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
    let origin = OriginName::of(&pair.a_desc.name);
    assert_eq!(
        stored,
        AccessMessage::Access {
            name_hash: origin.0,
            request,
        }
    );
    assert_eq!(
        destination_address(&origin.0, &pair.a_desc.identity.address_hash).to_hex_string(),
        pair.node_a.destination_hash().await
    );
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// A reachable peer answering `/access` with a refusal code did not file the request
/// and is not unreachable either: the requester gets the refusal back as a typed
/// failure, and the propagation node known to it is never posted to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_access_request_is_a_direct_failure_and_never_stored() {
    let (pair, mut node) = pair_with_propagation_node("request-access-refused-no-fallback").await;
    pair.introduce_b_to_a().await;
    pair.recorder_b
        .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));
    let request = access_request("acc-1", &["src/x.rs"], "");

    let err = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap_err();

    let destination = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(
        err.to_string(),
        format!(
            "{} refused it: it is busy with a request from you (one at a time per user). Try again in a minute.",
            &destination[..8]
        )
    );
    assert_eq!(err, AccessError::Throttled { destination });
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B answers the access request with a response frame one byte over the path
/// cap, sent as a Resource. The library refuses the advertisement, so the request
/// fails as `ResponseOversize` naming the cap; the exchange reached the peer,
/// so it is a direct failure with nothing stored, and the propagation node known to A
/// is never posted to.
///
/// The over-cap reply is the only way to reach a direct failure from this surface. A
/// request from a live node never travels as a Resource: nodes join at the TCP client
/// default MTU, so the link MDU is far above every per-field cap on an access
/// request. And a packet-form request over the responder's cap is dropped by the
/// library without an answer, which times out and does fall back. So a rejected
/// request advertisement cannot be pinned here; the over-cap reply pins the same
/// class.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversize_access_reply_is_a_direct_failure_and_never_stored() {
    let (pair, mut node) = pair_with_propagation_node("request-access-oversize-no-fallback").await;
    pair.introduce_b_to_a().await;
    pair.recorder_b.queue(Script::Hang);
    let request = access_request("acc-1", &["src/x.rs"], "");
    let before = pair.recorder_b.seen_count();

    let node_a = pair.node_a.clone();
    let desc = pair.responder.desc;
    let in_flight = tokio::spawn(async move {
        node_a
            .request_access_wire(&desc, &request, fallback_access_options())
            .await
    });
    wait_until("node B to hold the request", || {
        pair.recorder_b.seen_count() > before
    })
    .await;
    let seen = pair.recorder_b.last();
    assert_eq!(seen.path_hash, PathHash::of(ACCESS_PATH));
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
        AccessError::Direct(RequestError::ResponseOversize {
            max: MAX_REQUEST_PAYLOAD_BYTES,
        })
    );
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// Node B answers the access request with a resource whose bytes are no response
/// frame at all. The reply reached node A, so this is not one of the peer-unreachable
/// classes: the request fails directly as `Decode` naming the response frame, and the
/// propagation node known to A is never posted to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undecodable_access_reply_is_a_direct_failure_and_never_stored() {
    let (pair, mut node) =
        pair_with_propagation_node("request-access-undecodable-no-fallback").await;
    pair.introduce_b_to_a().await;
    pair.recorder_b.queue(Script::Hang);
    let request = access_request("acc-1", &["src/x.rs"], "");
    let before = pair.recorder_b.seen_count();

    let node_a = pair.node_a.clone();
    let desc = pair.responder.desc;
    let in_flight = tokio::spawn(async move {
        node_a
            .request_access_wire(&desc, &request, fallback_access_options())
            .await
    });
    wait_until("node B to hold the request", || {
        pair.recorder_b.seen_count() > before
    })
    .await;
    let seen = pair.recorder_b.last();
    assert_eq!(seen.path_hash, PathHash::of(ACCESS_PATH));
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
        AccessError::Direct(RequestError::Decode("response frame".to_string()))
    );
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// With no path to the peer and no propagation node heard, the request fails by name
/// and points at the command that lists the nodes heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_access_request_with_no_propagation_node_fails_by_name() {
    let started = started_runtime("request-access-no-node").await;
    let (_, ghost_desc) = ghost_destination();
    assert!(started.runtime.propagation_nodes().select().is_err());
    let request = access_request("acc-1", &["src/x.rs"], "");

    let err = started
        .runtime
        .request_access_wire(&ghost_desc, &request, fallback_access_options())
        .await
        .unwrap_err();

    assert_eq!(err, AccessError::NoPropagationNode);
    assert!(err.to_string().contains(".mesh people list"), "{err}");
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

fn fires_of<'a>(
    fired: &'a [(HookEvent, Vec<(&'static str, String)>)],
    event: HookEvent,
) -> Vec<&'a Vec<(&'static str, String)>> {
    fired
        .iter()
        .filter(|(fired, _)| *fired == event)
        .map(|(_, envs)| envs)
        .collect()
}

/// Node B asks node A for a path A does not share: A's human sees one line and B
/// hears `pending`; A's grant reaches B as the decision reply, with no path in it;
/// B's next fetch of the path is served on the grant and the one after is not. The
/// envoy is never consulted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_access_grant_and_fetch_cycle_over_a_live_pair_never_calls_the_envoy() {
    use crate::mesh::events::env_value;

    let pair = NodePair::start_with("request-access-cycle", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = Arc::new(CountingEnvoy::default());
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(&pair, &slot, "request-access-cycle-root");
    let secret = b"struct Secret;\n".to_vec();
    fs::write(workspace.path.join("src").join("secret.rs"), &secret).unwrap();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-1", &["src/secret.rs"], "need the struct"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    assert_eq!(
        wire_field(&asked, "id").and_then(Value::as_str),
        Some("acc-1")
    );
    {
        let notes = idle.0.lock();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].source, Source::Access);
        assert!(
            notes[0]
                .text
                .plain()
                .contains("asks for 1 path:\n  `src/secret.rs` (exists,"),
            "{}",
            notes[0].text
        );
        assert!(
            notes[0].text.plain().contains(".mesh files grant acc-1"),
            "{}",
            notes[0].text
        );
    }

    pair.recorder_b.queue(Script::Acknowledge);
    let report = slot
        .access()
        .grant("acc-1", GrantKind::OneOff { ttl: None })
        .await
        .unwrap();
    assert_eq!(report.via, PeerVia::Direct);
    assert_eq!(pair.recorder_b.seen_count(), 1);
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
    let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    assert_eq!(reply.in_reply_to.as_deref(), Some("acc-1"));
    assert_eq!(reply.thread.as_deref(), Some("acc-1"));
    assert_eq!(reply.disposition, Some(Disposition::Answered));
    assert_eq!(reply.fields, None);
    assert_eq!(reply.parts.len(), 1, "{:?}", reply.parts);
    let RawPart::Data { data } = &reply.parts[0] else {
        panic!("not a data part: {:?}", reply.parts);
    };
    let expires = data["access"]["expires"]
        .as_f64()
        .unwrap_or_else(|| panic!("no expires in {data}"));
    assert_eq!(
        *data,
        serde_json::json!({ "access": { "status": "granted", "expires": expires } })
    );
    assert!(!reply.content.contains("secret"), "{}", reply.content);

    let served = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/secret.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&served), "ok");
    assert_eq!(wire_field(&served, "bytes"), Some(&Value::Binary(secret)));
    let spent = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/secret.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&spent), "not_shared");

    wait_until("the served fetch to fire mesh.fetch.served", || {
        sink.snapshot()
            .iter()
            .any(|(event, _)| *event == HookEvent::MeshFetchServed)
    })
    .await;
    let fired = sink.drain();
    let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
    assert_eq!(requested.len(), 1, "{fired:?}");
    assert_eq!(env_value(requested[0], "COYOTE_MESH_PATH_COUNT"), Some("1"));
    let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
    assert_eq!(decided.len(), 1, "{fired:?}");
    assert_eq!(
        env_value(decided[0], "COYOTE_MESH_DECISION"),
        Some("granted")
    );
    assert_eq!(fires_of(&fired, HookEvent::MeshFetchServed).len(), 1);
    assert_eq!(envoy.0.load(Ordering::SeqCst), 0);
    pair.stop_node_a().await;
}

/// A request for paths the share rules already serve to node B is granted on the
/// wire at once: nothing is filed, nobody is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_already_covered_by_the_share_rules_is_granted_on_the_wire_without_a_record()
 {
    let pair = NodePair::start_with("request-access-covered", |_| {}, trusting_b).await;
    let (slot, idle) = installed_slot(&pair);
    let workspace = share_docs_from_a(&pair, &slot, "request-access-covered-root");
    fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-1", &["docs/a.md"], ""),
        short_options(),
    )
    .await;

    assert_eq!(wire_status(&asked), "granted");
    let expires = wire_field(&asked, "expires")
        .and_then(Value::as_f64)
        .unwrap();
    assert!(
        expires >= before + 15.0 * 60.0 - 1.0 && expires < before + 15.0 * 60.0 + 60.0,
        "{expires}"
    );
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert!(idle.0.lock().is_empty());
    pair.stop_node_a().await;
}

/// A request naming a path that is not a wire path is refused as invalid data, as
/// the fetch of such a path would be.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_request_with_a_bad_path_earns_invalid_data_on_the_wire() {
    let pair = NodePair::start_with("request-access-bad-path", |_| {}, trusting_b).await;
    let (slot, idle) = installed_slot(&pair);
    let _workspace = share_docs_from_a(&pair, &slot, "request-access-bad-path-root");

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        ACCESS_PATH,
        pair.responder
            .envelope(access_body("acc-1", &["../secret.rs"], "")),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(err, RequestError::Refused(RefusalCode::InvalidData));
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert!(idle.0.lock().is_empty());
    pair.stop_node_a().await;
}

/// `/access` is always registered, so an instance whose
/// identity this node has no standing for meets the trust gate, not an unknown-path
/// refusal: silence before a byte of the body is decoded, exactly as on `/status`,
/// `/list` and `/fetch`; nothing filed, no human line, no access hook. A shared path
/// and an unshared one are equally silent, so there is no oracle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_instances_access_request_is_silent_like_status_and_leaves_nothing_behind() {
    let pair = NodePair::start_with(
        "usage-probe-request-access-untrusted",
        |_| {},
        |_| TrustList::default(),
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-untrusted-root");
    fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();

    let shared = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        ACCESS_PATH,
        pair.responder
            .envelope(access_body("acc-1", &["docs/a.md"], "already shared")),
        short_options(),
    )
    .await
    .unwrap_err();
    let unshared = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        ACCESS_PATH,
        pair.responder
            .envelope(access_body("acc-2", &["src/x.rs"], "not shared")),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(shared, timed_out(ACCESS_PATH));
    assert_eq!(unshared, timed_out(ACCESS_PATH));
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert!(
        idle.0
            .lock()
            .iter()
            .all(|note| note.source != Source::Access),
        "{:?}",
        idle.0.lock()
    );
    let fired = sink.drain();
    assert!(
        fires_of(&fired, HookEvent::MeshAccessRequested).is_empty(),
        "{fired:?}"
    );
    assert!(
        fires_of(&fired, HookEvent::MeshAccessDecided).is_empty(),
        "{fired:?}"
    );
    pair.stop_node_a().await;
}

/// A known identity whose instance is not trusted (default closed) hears
/// the one shared `NoAccess` on `/access`, as on every other path; the request is not
/// filed as an access record, no human line is raised and no access hook fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_but_untrusted_instances_access_request_earns_no_access_and_is_never_filed() {
    let pair = NodePair::start_with(
        "usage-probe-request-access-default-closed",
        |_| {},
        |responder| {
            TrustList::default()
                .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
        },
    )
    .await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(
        &pair,
        &slot,
        "usage-probe-request-access-default-closed-root",
    );
    fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();

    let err = link::request(
        &pair.responder.transport,
        &pair.responder.identity,
        &pair.a_desc,
        ACCESS_PATH,
        pair.responder
            .envelope(access_body("acc-1", &["docs/a.md"], "let me in")),
        short_options(),
    )
    .await
    .unwrap_err();

    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert!(
        idle.0
            .lock()
            .iter()
            .all(|note| note.source != Source::Access),
        "{:?}",
        idle.0.lock()
    );
    let fired = sink.drain();
    assert!(
        fires_of(&fired, HookEvent::MeshAccessRequested).is_empty(),
        "{fired:?}"
    );
    pair.stop_node_a().await;
}

/// "Deny wins, always": a request for a built-in denied path is the human's to decide
/// (no on-wire oracle, so it is `pending`), but even a grant cannot make the node
/// serve it. The fetch after the grant is `not_shared`, byte-identical to the fetch
/// of a path that does not exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_on_a_built_in_denied_path_never_serves_it() {
    let pair =
        NodePair::start_with("usage-probe-request-access-deny-wins", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let envoy = Arc::new(CountingEnvoy::default());
    slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-deny-wins-root");
    fs::write(workspace.path.join(".env"), b"SECRET=hunter2\n").unwrap();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-env", &[".env"], "need the secrets"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    assert_eq!(idle.0.lock().len(), 1);

    pair.recorder_b.queue(Script::Acknowledge);
    let granted = slot
        .access()
        .grant("acc-env", GrantKind::OneOff { ttl: None })
        .await;
    assert!(granted.is_ok(), "{granted:?}");

    let fetched = b_asks_a(&pair, FETCH_PATH, fetch_body(".env", None), short_options()).await;
    let missing = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("docs/nope.md", None),
        short_options(),
    )
    .await;

    assert_eq!(wire_status(&fetched), "not_shared");
    assert_eq!(fetched, missing);
    assert_eq!(envoy.0.load(Ordering::SeqCst), 0);
    pair.stop_node_a().await;
}

/// The requester has a path but never answers at decision time, so the decision
/// reply takes the store-and-forward route: typed `scope.peer/1`,
/// signed by A, decryptable by B alone, a `reply` in the access thread marked
/// `answered` with the one `{access: {status, expires}}` data part and no `paths`.
/// Read back on a requester whose pending store still holds the access id (what a
/// restart reloads), it is collected under that id. Takes PEER_REQUEST_TIMEOUT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_for_an_unreachable_requester_is_stored_with_the_propagation_node_and_collects_under_the_access_id()
 {
    let (pair, mut node) = pair_with_propagation_node_trusting(
        "usage-probe-request-access-decision-fallback",
        trusting_b,
    )
    .await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(
        &pair,
        &slot,
        "usage-probe-request-access-decision-fallback-root",
    );
    fs::write(
        workspace.path.join("src").join("secret.rs"),
        b"struct Secret;\n",
    )
    .unwrap();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-sf", &["src/secret.rs"], "need the struct"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    assert_eq!(idle.0.lock().len(), 1);
    let before = SystemTime::now();

    pair.recorder_b.queue(Script::Hang);
    let report = slot
        .access()
        .grant("acc-sf", GrantKind::OneOff { ttl: None })
        .await
        .unwrap();

    assert_eq!(report.via, PeerVia::StoreAndForward);
    let expires = report.expires.unwrap();
    assert!(expires > before, "{expires:?}");
    let received = node.next_received().await;
    let stored = stored_peer(
        received.bytes(),
        &pair.responder.identity,
        &pair.a_desc.identity,
    );
    let PeerLxmf::Peer(stored) = stored else {
        panic!("not a peer message: {stored:?}");
    };
    assert_eq!(stored.name_hash, OriginName::of(&pair.a_desc.name).0);
    assert_eq!(stored.kind, PeerKind::Reply);
    assert_eq!(stored.in_reply_to.as_deref(), Some("acc-sf"));
    assert_eq!(stored.thread.as_deref(), Some("acc-sf"));
    assert_eq!(stored.disposition, Some(Disposition::Answered));
    assert_eq!(stored.fields, None);
    assert_eq!(stored.dropped_parts, 0);
    let expires_secs = expires.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    assert_eq!(
        stored.parts,
        vec![RawPart::Data {
            data: serde_json::json!({ "access": { "status": "granted", "expires": expires_secs } })
        }]
    );
    assert!(!stored.content.contains("secret"), "{}", stored.content);
    node.nothing_else_received();
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty(),
        "the decided request is no longer pending on the responder"
    );
    assert_eq!(pair.node_a.serving().grants().list().unwrap().len(), 1);
    let fired = sink.drain();
    let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
    assert_eq!(decided.len(), 1, "{fired:?}");
    assert_eq!(
        crate::mesh::events::env_value(decided[0], "COYOTE_MESH_DECISION"),
        Some("granted")
    );

    // The requester, up again with the access id still in its pending store, hears
    // the stored reply as a fetched peer message and collects it under the id.
    let requester = MeshSlot::default();
    let now = SystemTime::now();
    requester
        .correlations()
        .open(PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: "acc-sf".to_string(),
            peer_destination: pair.a_desc.address_hash.to_hex_string(),
            peer_identity: pair.a_desc.identity.address_hash.to_hex_string(),
            thread: "acc-sf".to_string(),
            question: "access: src/secret.rs".to_string(),
            sent_at: Rfc3339::at(now),
            timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        })
        .unwrap();
    requester.deliver_peer(crate::mesh::message::PeerMessage::new(
        crate::mesh::message::RawPeerMessage {
            source_identity: pair.a_desc.identity.address_hash.to_hex_string(),
            source_destination: pair.a_desc.address_hash.to_hex_string(),
            destination: pair.responder.desc.address_hash.to_hex_string(),
            title: stored.title.clone(),
            content: stored.content.clone(),
            content_lossy: stored.content_lossy,
            fields: stored.fields.clone(),
            timestamp: 1_700_000_000.0,
            message_id: stored.id.clone(),
            in_reply_to: stored.in_reply_to.clone(),
            kind: stored.kind,
            via: PeerVia::StoreAndForward,
            thread: stored.thread.clone(),
            disposition: stored.disposition,
            retry_after: stored.retry_after,
            parts: stored.parts.clone(),
            dropped_parts: stored.dropped_parts,
        },
    ));
    let answer = requester
        .correlations()
        .take_answer("acc-sf")
        .expect("the decision collects under the access id");
    assert_eq!(answer.kind, PeerKind::Reply);
    assert_eq!(answer.in_reply_to.as_deref(), Some("acc-sf"));
    assert_eq!(answer.disposition, Some(Disposition::Answered));
    assert_eq!(answer.via, PeerVia::StoreAndForward);
    assert_eq!(
        answer.parts,
        vec![Part::Data {
            data: serde_json::json!({ "access": { "status": "granted", "expires": expires_secs } })
        }]
    );
    assert!(requester.correlations().take_answer("acc-sf").is_none());

    pair.stop_node_a().await;
    node.stop().await;
}

/// The msgpack bytes `value` puts on the wire, for byte-for-byte refusal comparisons.
fn wire_bytes(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value).unwrap();
    bytes
}

/// Grant and deny interplay over a real link. A
/// one-off grant makes a path OUTSIDE the share set fetchable exactly once, but a path
/// the share list denies is never served even when granted, and its refusal is the
/// same `not_shared` bytes a missing file gets. Neither granted path shows up in
/// `/list`, which is the effective share set only, and only the served fetch fires
/// the hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_granted_path_is_served_once_and_a_denied_one_never_over_a_live_pair() {
    use crate::mesh::grants::{DEFAULT_GRANT_USES, GrantStore};

    let pair = NodePair::start_with("request-probe-grant-deny", |_| {}, trusting_b).await;
    let (slot, _idle) = installed_slot(&pair);
    let sink = RecordingHookSink::attach(pair.node_a.hooks());
    let workspace = share_docs_from_a(&pair, &slot, "request-probe-grant-deny-root");
    // Tighten the share list written by the helper: docs/** allowed, docs/secret/** denied.
    let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
    fs::write(
        &shares,
        "version: 1\nallow:\n- pattern: 'docs/**'\ndeny:\n- pattern: 'docs/secret/**'\n",
    )
    .unwrap();
    fs::create_dir_all(workspace.path.join("docs").join("secret")).unwrap();
    fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();
    fs::write(
        workspace.path.join("docs").join("secret").join("s.md"),
        b"top secret\n",
    )
    .unwrap();
    let b_destination = pair.responder.desc.address_hash.to_hex_string();
    GrantStore::new(pair.node_a.cache_dir(), &pair.node_a.current_instance_id())
        .grant(
            "0123456789abcdef",
            &b_destination,
            &["docs/secret/s.md".to_string(), "src/x.rs".to_string()],
            None,
            DEFAULT_GRANT_USES,
            SystemTime::now(),
        )
        .unwrap();

    let listed = b_asks_a(
        &pair,
        LIST_PATH,
        map(vec![("v", Value::from(PEER_WIRE_VERSION))]),
        short_options(),
    )
    .await;
    let paths: Vec<&str> = wire_field(&listed, "entries")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|entry| wire_field(entry, "path").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(
        paths,
        ["docs/a.md"],
        "grants and denied files never appear in /list"
    );

    let missing = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("docs/nowhere.md", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&missing), "not_shared");
    let denied_but_granted = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("docs/secret/s.md", None),
        short_options(),
    )
    .await;
    assert_eq!(
        wire_bytes(&denied_but_granted),
        wire_bytes(&missing),
        "a denied-but-granted path is refused byte for byte like a missing one"
    );

    let granted = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/x.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&granted), "ok");
    assert_eq!(
        wire_field(&granted, "bytes"),
        Some(&Value::Binary(b"fn main() {}\n".to_vec()))
    );
    let spent = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/x.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(
        wire_bytes(&spent),
        wire_bytes(&missing),
        "the second fetch of a one-off grant is not_shared byte for byte"
    );
    // The denied path is still refused after the grant's other use was spent.
    let still_denied = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("docs/secret/s.md", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&still_denied), "not_shared");

    wait_until("the one served fetch to fire mesh.fetch.served", || {
        sink.snapshot()
            .iter()
            .any(|(event, _)| *event == HookEvent::MeshFetchServed)
    })
    .await;
    let fires = sink
        .drain()
        .into_iter()
        .filter(|(event, _)| *event == HookEvent::MeshFetchServed)
        .count();
    assert_eq!(fires, 1, "only the granted src/x.rs fetch was served");
    pair.stop_node_a().await;
}

/// Re-sending a PENDING access id is `refused { duplicate }` on
/// the wire (`reason` beside `status`), whatever path set the re-send
/// carries, and the FIRST path set stands: the human saw one line, and a later
/// grant covers only the original path; the smuggled second path is still
/// `not_shared` and byte-identical to a missing file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_sent_access_id_is_refused_duplicate_and_a_grant_covers_only_the_first_paths() {
    let pair = NodePair::start_with("usage-probe-request-access-resend", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-resend-root");
    fs::write(
        workspace.path.join("src").join("secret.rs"),
        b"struct Secret;\n",
    )
    .unwrap();
    fs::write(
        workspace.path.join("src").join("other.rs"),
        b"struct Other;\n",
    )
    .unwrap();

    let first = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-1", &["src/secret.rs"], "need the struct"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&first), "pending");

    let again = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-1", &["src/secret.rs", "src/other.rs"], "and the other"),
        short_options(),
    )
    .await;

    assert_eq!(wire_status(&again), "refused");
    assert_eq!(
        wire_field(&again, "reason").and_then(Value::as_str),
        Some("duplicate")
    );
    assert_eq!(
        wire_field(&again, "id").and_then(Value::as_str),
        Some("acc-1")
    );
    assert_eq!(wire_field(&again, "expires"), None);
    {
        let notes = idle.0.lock();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0]
                .text
                .plain()
                .contains("asks for 1 path:\n  `src/secret.rs`"),
            "{}",
            notes[0].text
        );
        assert!(
            !notes[0].text.plain().contains("other.rs"),
            "{}",
            notes[0].text
        );
    }
    let records = slot
        .inbound_store()
        .unwrap()
        .list(SystemTime::now())
        .unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].paths, vec!["src/secret.rs".to_string()]);

    pair.recorder_b.queue(Script::Acknowledge);
    let report = slot
        .access()
        .grant("acc-1", GrantKind::OneOff { ttl: None })
        .await
        .unwrap();
    assert_eq!(report.path_count, 1);

    let served = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/secret.rs", None),
        short_options(),
    )
    .await;
    let smuggled = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/other.rs", None),
        short_options(),
    )
    .await;
    let missing = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/nope.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&served), "ok");
    assert_eq!(wire_status(&smuggled), "not_shared");
    assert_eq!(wire_bytes(&smuggled), wire_bytes(&missing));

    let fired = sink.drain();
    let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
    assert_eq!(
        requested.len(),
        1,
        "the duplicate fired no second hook: {fired:?}"
    );
    assert_eq!(
        crate::mesh::events::env_value(requested[0], "COYOTE_MESH_PATH_COUNT"),
        Some("1")
    );
    pair.stop_node_a().await;
}

/// A one-off grant is per PATH: one use each, spent independently. Fetching
/// the first path twice spends only that path; the second path is still served
/// once, then not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_off_grant_spends_each_path_independently_on_the_wire() {
    let pair =
        NodePair::start_with("usage-probe-request-access-per-path", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, _idle) = installed_slot(&pair);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-per-path-root");
    fs::write(workspace.path.join("src").join("a.rs"), b"struct A;\n").unwrap();
    fs::write(workspace.path.join("src").join("b.rs"), b"struct B;\n").unwrap();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-2", &["src/a.rs", "src/b.rs"], ""),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    pair.recorder_b.queue(Script::Acknowledge);
    slot.access()
        .grant("acc-2", GrantKind::OneOff { ttl: None })
        .await
        .unwrap();

    let fetch =
        |path: &'static str| b_asks_a(&pair, FETCH_PATH, fetch_body(path, None), short_options());
    let a_first = fetch("src/a.rs").await;
    let a_second = fetch("src/a.rs").await;
    let b_first = fetch("src/b.rs").await;
    let b_second = fetch("src/b.rs").await;

    assert_eq!(wire_status(&a_first), "ok");
    assert_eq!(wire_status(&a_second), "not_shared");
    assert_eq!(
        wire_status(&b_first),
        "ok",
        "a.rs's spend did not touch b.rs"
    );
    assert_eq!(
        wire_field(&b_first, "bytes"),
        Some(&Value::Binary(b"struct B;\n".to_vec()))
    );
    assert_eq!(wire_status(&b_second), "not_shared");
    pair.stop_node_a().await;
}

/// A standing grant as a consumer sees it: it lands as an `allow` entry
/// scoped to the requesting IDENTITY (never an `override`), the decision reply says
/// `granted` with no `expires`, and the peer can then fetch the path again and
/// again; nothing is spent, no one-off grant exists. Asking for the same path a
/// second time is then `granted` on the wire at once with nobody asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standing_grant_serves_the_path_repeatedly_and_makes_the_next_ask_immediate() {
    let pair =
        NodePair::start_with("usage-probe-request-access-standing", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-standing-root");
    fs::write(
        workspace.path.join("src").join("secret.rs"),
        b"struct Secret;\n",
    )
    .unwrap();
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-3", &["src/secret.rs"], "for keeps"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    pair.recorder_b.queue(Script::Acknowledge);
    let report = slot
        .access()
        .grant(
            "acc-3",
            GrantKind::Standing {
                scope: WriteScope::Auto,
            },
        )
        .await
        .unwrap();
    assert!(report.standing);
    assert_eq!(report.expires, None);

    let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
    assert_eq!(reply.in_reply_to.as_deref(), Some("acc-3"));
    assert_eq!(reply.disposition, Some(Disposition::Answered));
    assert_eq!(
        reply.parts,
        vec![RawPart::Data {
            data: serde_json::json!({ "access": { "status": "granted" } })
        }]
    );

    let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(shares).unwrap()).unwrap();
    let allow = yaml["allow"].as_sequence().unwrap();
    let scoped: Vec<(&str, Option<&str>)> = allow
        .iter()
        .map(|entry| (entry["pattern"].as_str().unwrap(), entry["peer"].as_str()))
        .collect();
    assert_eq!(
        scoped,
        vec![
            ("docs/**", None),
            ("src/secret.rs", Some(b_identity.as_str()))
        ],
        "{yaml:?}"
    );
    assert!(
        yaml["override"].as_sequence().is_none_or(Vec::is_empty),
        "{yaml:?}"
    );
    assert!(pair.node_a.serving().grants().list().unwrap().is_empty());

    for round in 0..3 {
        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/secret.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok", "fetch {round}");
    }

    let again = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-4", &["src/secret.rs"], "again"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&again), "granted");
    assert!(
        wire_field(&again, "expires")
            .and_then(Value::as_f64)
            .is_some()
    );
    assert_eq!(idle.0.lock().len(), 1, "the second ask asked nobody");
    pair.stop_node_a().await;
}

/// On the wire, `too_many_pending` is the sixth DISTINCT path set from one
/// identity while five are pending, carried as `status: refused` + sibling
/// `reason`; the human saw exactly five lines and the sixth filed nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sixth_pending_ask_is_refused_too_many_pending_on_the_wire() {
    let pair = NodePair::start_with("usage-probe-request-access-cap", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let _workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-cap-root");

    for n in 0..5 {
        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body(&format!("acc-{n}"), &[&format!("src/{n}.rs")], ""),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending", "ask {n}");
    }
    let sixth = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-5", &["src/5.rs"], ""),
        short_options(),
    )
    .await;

    assert_eq!(wire_status(&sixth), "refused");
    assert_eq!(
        wire_field(&sixth, "reason").and_then(Value::as_str),
        Some("too_many_pending")
    );
    assert_eq!(idle.0.lock().len(), 5);
    let records = slot
        .inbound_store()
        .unwrap()
        .list(SystemTime::now())
        .unwrap();
    assert_eq!(records.len(), 5, "{records:?}");
    assert!(records.iter().all(|record| record.id != "acc-5"));
    pair.stop_node_a().await;
}

/// The refusal half of the cycle over a live pair: B's reason carries ANSI, a carriage
/// return, a line feed and the path's own name, and A's human line shows it stripped;
/// both hooks name B's identity and destination, the id and the count and nothing
/// else, never the path, never a word of the reason; A's refusal reaches B as a
/// `/message` reply answered under the access id with exactly one data part
/// `{access:{status:"denied"}}`, no `expires`, no `paths` anywhere in the body;
/// nothing is granted, the share list is untouched, the fetch is `not_shared`, and the
/// same set may be asked again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_over_a_live_pair_is_denied_without_expires_and_no_hook_or_reply_carries_a_path_or_the_reason()
 {
    use crate::mesh::events::env_value;

    let pair = NodePair::start_with("usage-probe-access-refuse", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-refuse-root");
    fs::write(
        workspace.path.join("src").join("secret.rs"),
        b"struct Secret;\n",
    )
    .unwrap();
    let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
    let shares_before = fs::read_to_string(&shares).unwrap();
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_destination = pair.responder.desc.address_hash.to_hex_string();
    let reason = "\u{1b}[31mneed\r\n`src/secret.rs`\u{7} badly";

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-7", &["src/secret.rs"], reason),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    {
        let notes = idle.0.lock();
        assert_eq!(notes.len(), 1, "{notes:?}");
        // The reason clause: ANSI and the bell stripped, the carriage return and the
        // line feed made spaces, so the reason stays on the verbs' line and the verbs
        // are the last thing on it.
        let text = notes[0].text.plain();
        let (_, reason_clause) = text
            .rsplit_once("\nreason: \"")
            .unwrap_or_else(|| panic!("{text:?}"));
        assert!(reason_clause.starts_with("need  "), "{reason_clause:?}");
        assert!(
            reason_clause.contains(
                " badly\"; grant: .mesh files grant acc-7 [--standing] | refuse: .mesh files refuse acc-7"
            ),
            "{reason_clause:?}"
        );
        assert!(!reason_clause.contains("[31m"), "{reason_clause:?}");
        assert!(!reason_clause.contains('\r'), "{reason_clause:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains('\u{7}'), "{text:?}");
    }

    pair.recorder_b.queue(Script::Acknowledge);
    let report = slot.access().refuse("acc-7").await.unwrap();
    assert_eq!(report.decision, crate::mesh::events::AccessDecision::Denied);
    assert_eq!(report.expires, None);
    assert!(!report.standing);
    assert_eq!(report.path_count, 1);
    assert_eq!(report.peer_destination, b_destination);
    assert_eq!(report.via, PeerVia::Direct);

    assert_eq!(pair.recorder_b.seen_count(), 1);
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
    let raw = pair.recorder_b.last_body();
    let has_key = |value: &Value, key: &str| -> bool {
        fn walk(value: &Value, key: &str) -> bool {
            match value {
                Value::Map(entries) => entries
                    .iter()
                    .any(|(name, inner)| name.as_str() == Some(key) || walk(inner, key)),
                Value::Array(items) => items.iter().any(|item| walk(item, key)),
                _ => false,
            }
        }
        walk(value, key)
    };
    assert!(!has_key(&raw, "paths"), "{raw:?}");
    assert!(!has_key(&raw, "expires"), "{raw:?}");
    let reply = from_request_body(&raw).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    assert_eq!(reply.in_reply_to.as_deref(), Some("acc-7"));
    assert_eq!(reply.thread.as_deref(), Some("acc-7"));
    assert_eq!(reply.disposition, Some(Disposition::Answered));
    assert_eq!(reply.fields, None);
    assert_eq!(reply.dropped_parts, 0);
    assert_eq!(
        reply.parts,
        vec![RawPart::Data {
            data: serde_json::json!({ "access": { "status": "denied" } })
        }]
    );
    assert!(!reply.content.contains('\n'), "{:?}", reply.content);
    assert!(!reply.content.contains("secret"), "{:?}", reply.content);

    assert!(pair.node_a.serving().grants().list().unwrap().is_empty());
    assert_eq!(fs::read_to_string(&shares).unwrap(), shares_before);
    assert!(
        slot.inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
    let fetched = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/secret.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&fetched), "not_shared");

    wait_until("the refusal to fire mesh.access.decided", || {
        sink.snapshot()
            .iter()
            .any(|(event, _)| *event == HookEvent::MeshAccessDecided)
    })
    .await;
    let fired = sink.drain();
    let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
    assert_eq!(requested.len(), 1, "{fired:?}");
    let mut requested_keys: Vec<&str> = requested[0].iter().map(|(key, _)| *key).collect();
    requested_keys.sort_unstable();
    assert_eq!(
        requested_keys,
        vec![
            "COYOTE_MESH_ACCESS_ID",
            "COYOTE_MESH_PATH_COUNT",
            "COYOTE_MESH_PEER_DESTINATION",
            "COYOTE_MESH_PEER_IDENTITY",
        ]
    );
    assert_eq!(
        env_value(requested[0], "COYOTE_MESH_ACCESS_ID"),
        Some("acc-7")
    );
    assert_eq!(env_value(requested[0], "COYOTE_MESH_PATH_COUNT"), Some("1"));
    assert_eq!(
        env_value(requested[0], "COYOTE_MESH_PEER_IDENTITY"),
        Some(b_identity.as_str())
    );
    assert_eq!(
        env_value(requested[0], "COYOTE_MESH_PEER_DESTINATION"),
        Some(b_destination.as_str())
    );
    let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
    assert_eq!(decided.len(), 1, "{fired:?}");
    assert_eq!(
        env_value(decided[0], "COYOTE_MESH_ACCESS_ID"),
        Some("acc-7")
    );
    assert_eq!(
        env_value(decided[0], "COYOTE_MESH_DECISION"),
        Some("denied")
    );
    assert_eq!(
        env_value(decided[0], "COYOTE_MESH_PEER_IDENTITY"),
        Some(b_identity.as_str())
    );
    for (event, envs) in &fired {
        for (key, value) in envs {
            assert!(!value.contains("secret"), "{event:?} {key}={value}");
            assert!(!value.contains("badly"), "{event:?} {key}={value}");
            assert!(!value.contains("need"), "{event:?} {key}={value}");
        }
    }

    let again = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-8", &["src/secret.rs"], "second try"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&again), "pending");
    assert_eq!(idle.0.lock().len(), 2);
    pair.stop_node_a().await;
}

/// A one-off grant for a caller-chosen TTL reaches the peer over the live link with
/// `expires` about now + that TTL, the same instant the report and the grant record
/// carry, and the path is then served once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_ttl_reaches_the_peer_as_the_decisions_expires_over_a_live_pair() {
    let pair = NodePair::start_with("usage-probe-access-ttl", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, _idle) = installed_slot(&pair);
    let workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-ttl-root");
    fs::write(workspace.path.join("src").join("ttl.rs"), b"struct Ttl;\n").unwrap();

    let asked = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-9", &["src/ttl.rs"], "briefly"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&asked), "pending");
    let before = SystemTime::now();
    pair.recorder_b.queue(Script::Acknowledge);
    let report = slot
        .access()
        .grant(
            "acc-9",
            GrantKind::OneOff {
                ttl: Some(Duration::from_secs(90)),
            },
        )
        .await
        .unwrap();

    let expires = report.expires.unwrap();
    let floor = (before + Duration::from_secs(90) - Duration::from_secs(1))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let wire_expires = expires.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    assert!(
        wire_expires >= floor && wire_expires < floor + 61.0,
        "{wire_expires} is not about 90 s after {before:?}"
    );
    let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
    assert_eq!(reply.in_reply_to.as_deref(), Some("acc-9"));
    assert_eq!(
        reply.parts,
        vec![RawPart::Data {
            data: serde_json::json!({ "access": { "status": "granted", "expires": wire_expires } })
        }]
    );
    let grants = pair.node_a.serving().grants().list().unwrap();
    assert_eq!(grants.len(), 1, "{grants:?}");
    assert_eq!(grants[0].expires, crate::mesh::rfc3339_utc(expires));

    let served = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/ttl.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&served), "ok");
    let spent = b_asks_a(
        &pair,
        FETCH_PATH,
        fetch_body("src/ttl.rs", None),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&spent), "not_shared");
    pair.stop_node_a().await;
}

/// A peer that answers `/access` with `no_access` (the requester is known to it but not
/// trusted) has refused, not vanished: the requester gets the typed refusal and never
/// posts the request to the propagation node it knows; only Timeout/LinkFailed/LinkClosed
/// do. The refusal names the peer and the command its owner runs, not the wire code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_access_refusal_of_an_access_request_never_falls_back_to_the_propagation_node() {
    let (pair, mut node) = pair_with_propagation_node("usage-probe-access-no-access").await;
    pair.introduce_b_to_a().await;
    pair.recorder_b
        .queue(Script::Reply(Reply::Code(RefusalCode::NoAccess)));
    let request = access_request("acc-1", &["src/x.rs"], "please");

    let err = pair
        .node_a
        .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
        .await
        .unwrap_err();

    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    // Pins the decline's kind; keep it an exact comparison, not a matches!.
    assert_eq!(
        err,
        AccessError::Declined(PeerDecline::refused(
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
    assert!(!text.contains("0xf1"), "{text}");
    assert_eq!(pair.recorder_b.seen_count(), 1);
    assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
    sleep(Duration::from_millis(500)).await;
    node.nothing_else_received();
    pair.stop_node_a().await;
    node.stop().await;
}

/// An access id that collides with any open record, the same peer's pending question
/// or another identity's pending access request, is `refused { duplicate }` on the
/// wire (the specification's only word for a re-used id),
/// never `too_many_pending` (the peer has nothing pending). Nothing is filed over
/// the colliding record, no human line, no hook, no warn-level log line is earned
/// by the peer, and a fresh id from the same peer is still `pending` afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_access_id_colliding_with_any_open_record_is_duplicate_on_the_wire_without_a_warn() {
    use crate::mesh::pending::{
        EscalationClass, INBOUND_RECORD_VERSION, InboundKind, InboundRecord,
    };

    install_log_collector();
    let pair = NodePair::start_with("usage-probe-access-collide", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let (slot, idle) = installed_slot(&pair);
    let sink = hook_sink_for(&pair, &slot);
    let _workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-collide-root");
    let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
    let b_destination = pair.responder.desc.address_hash.to_hex_string();
    let b_id8 = super::super::short(&b_identity).to_string();
    let other_identity = hex_lower(&[0x5c; 16]);
    let now = SystemTime::now();
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                version: INBOUND_RECORD_VERSION,
                id: "q-same".to_string(),
                peer_destination: b_destination.clone(),
                peer_identity: b_identity.clone(),
                thread: "q-same".to_string(),
                question: "may I?".to_string(),
                envoy_question: String::new(),
                received_at: Rfc3339::at(now),
                kind: InboundKind::Question,
                paths: Vec::new(),
                reason: String::new(),
                session_thread: String::new(),
                class: EscalationClass::Unclassified,
                steer: None,
            },
            now,
        )
        .unwrap();
    store
        .upsert(
            InboundRecord {
                version: INBOUND_RECORD_VERSION,
                id: "acc-other".to_string(),
                peer_destination: hex_lower(&[0x5d; 16]),
                peer_identity: other_identity.clone(),
                thread: "acc-other".to_string(),
                question: String::new(),
                envoy_question: String::new(),
                received_at: Rfc3339::at(now),
                kind: InboundKind::Access,
                paths: vec!["docs/theirs.md".to_string()],
                reason: "theirs".to_string(),
                session_thread: String::new(),
                class: EscalationClass::Unclassified,
                steer: None,
            },
            now,
        )
        .unwrap();
    let warns_before = warn_snapshot()
        .iter()
        .filter(|line| line.contains(&b_id8))
        .count();

    for colliding in ["q-same", "acc-other"] {
        let reply = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body(colliding, &["src/secret.rs"], "probe-leak-reason"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&reply), "refused", "{colliding}");
        assert_eq!(
            wire_field(&reply, "reason").and_then(Value::as_str),
            Some("duplicate"),
            "{colliding}: a re-used id is a duplicate, whatever it collides with"
        );
        assert_eq!(
            wire_field(&reply, "id").and_then(Value::as_str),
            Some(colliding)
        );
        assert_eq!(wire_field(&reply, "expires"), None);
    }

    // The colliding records stand exactly as filed.
    let mut records = store.list(SystemTime::now()).unwrap();
    records.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0].id, "acc-other");
    assert_eq!(records[0].kind, InboundKind::Access);
    assert_eq!(records[0].peer_identity, other_identity);
    assert_eq!(records[0].paths, vec!["docs/theirs.md".to_string()]);
    assert_eq!(records[1].id, "q-same");
    assert_eq!(records[1].kind, InboundKind::Question);
    assert!(records[1].paths.is_empty());
    assert!(idle.0.lock().is_empty(), "no human line for a refusal");
    assert!(
        fires_of(&sink.drain(), HookEvent::MeshAccessRequested).is_empty(),
        "a refusal fires no hook"
    );
    let warns: Vec<String> = warn_snapshot()
        .into_iter()
        .filter(|line| line.contains(&b_id8))
        .skip(warns_before)
        .collect();
    assert!(
        warns.is_empty(),
        "a peer must not be able to earn a warn-level line with a re-used id: {warns:?}"
    );
    assert!(
        !warn_snapshot().iter().any(|line| line.contains(&b_id8)
            && line.contains("/access")
            && line.contains("was not filed")),
        "{:?}",
        warn_snapshot()
    );

    let fresh = b_asks_a(
        &pair,
        ACCESS_PATH,
        access_body("acc-fresh", &["src/secret.rs"], "probe-leak-reason"),
        short_options(),
    )
    .await;
    assert_eq!(wire_status(&fresh), "pending");
    assert_eq!(store.list(SystemTime::now()).unwrap().len(), 3);
    assert_eq!(idle.0.lock().len(), 1);
    pair.stop_node_a().await;
}
