use crate::mesh::card::{
    CardSource, OBJECTIVE_MAX_CHARS, STATE_IDLE, StatusCard, StatusError, StatusHandler, build_card,
};
use crate::mesh::decline::{DeclineKind, PeerDecline};
use crate::mesh::destination_address;
use crate::mesh::file_share::FileShareError;
use crate::mesh::message::Route;
use crate::mesh::node::MeshSlot;
use crate::mesh::request::Reply;
use crate::mesh::request::open_link;
use crate::mesh::request::{
    AdmittedRequest, DispatchError, Dispatcher, Handler, LoggingKnockSink, STATUS_PATH,
};
use crate::mesh::request::{RefusalCode, RequestError};
use crate::mesh::snapshot::MeshSnapshot;
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{
    TempDir, TrustList, contains_bytes, snapshot_fixture, started_runtime,
};

use async_trait::async_trait;
use rmpv::Value;
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::rand_core::OsRng;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// The real status provider behind a call counter, so a test can prove it never ran.
struct CountingStatus {
    inner: StatusHandler,
    calls: AtomicUsize,
}

impl CountingStatus {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Handler for CountingStatus {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.handle(request).await
    }
}

/// Puts the real dispatcher over `list` in front of `responder`, serving `STATUS_PATH`
/// from `source` through a counting wrapper.
fn status_gate(
    responder: &Responder,
    source: &Arc<FixtureSource>,
    list: &TrustList,
    tag: &str,
) -> (Arc<CountingStatus>, TempDir) {
    let (trust, tmp) = list.open(tag);
    let dispatcher = Dispatcher::new(trust, Arc::new(LoggingKnockSink));
    let handler = Arc::new(CountingStatus {
        inner: StatusHandler::new(Arc::downgrade(source) as Weak<dyn CardSource>),
        calls: AtomicUsize::new(0),
    });
    assert!(
        dispatcher
            .register(STATUS_PATH, handler.clone())
            .unwrap()
            .is_none()
    );
    responder.adapter.set_handler(Arc::new(dispatcher));
    (handler, tmp)
}

const CARD_SECRETS: [&str; 3] = ["Zed Quill", "OBJ-SECRET-7", "REPO-SECRET-8"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_is_never_served_to_unknown_or_untrusted_requesters() {
    let source = Arc::new(FixtureSource::secretive());
    let (responder, requester, desc) = pair(Arc::new(Recorder::default())).await;
    let identity = identity_hex(&requester);
    let destination = requester_destination_hex(&requester);

    let (handler, _tmp) = status_gate(
        &responder,
        &source,
        &TrustList::default().destination(&destination, &identity),
        "request-status-unidentified",
    );
    let mut events = requester.transport.out_link_events();
    let anonymous = open_link(&requester.transport, &desc, STATUS_PATH, link_deadline())
        .await
        .unwrap();
    let err = request_on(
        &requester,
        &anonymous,
        STATUS_PATH,
        Value::Nil,
        SHORT_REQUEST_TIMEOUT,
    )
    .await
    .unwrap_err();
    assert_eq!(err, timed_out(STATUS_PATH));
    assert_eq!(
        handler.calls(),
        0,
        "a link with no proven identity never reaches the provider"
    );
    assert!(
        response_payloads(&mut events).is_empty(),
        "an unidentified link hears nothing"
    );

    let (handler, _tmp) = status_gate(
        &responder,
        &source,
        &TrustList::default(),
        "request-status-unknown",
    );
    let mut events = requester.transport.out_link_events();
    let link = identified_link(&requester, &responder, &desc).await;
    let err = request_on(
        &requester,
        &link,
        STATUS_PATH,
        Value::Nil,
        SHORT_REQUEST_TIMEOUT,
    )
    .await
    .unwrap_err();
    assert_eq!(err, timed_out(STATUS_PATH));
    assert_eq!(
        handler.calls(),
        0,
        "an unknown identity never reaches the provider"
    );
    assert!(
        response_payloads(&mut events).is_empty(),
        "an unknown identity hears nothing"
    );

    let (handler, _tmp) = status_gate(
        &responder,
        &source,
        &TrustList::default().block(&identity),
        "request-status-blocked",
    );
    let mut events = requester.transport.out_link_events();
    let err = request_on(
        &requester,
        &link,
        STATUS_PATH,
        Value::Nil,
        SHORT_REQUEST_TIMEOUT,
    )
    .await
    .unwrap_err();
    assert_eq!(err, timed_out(STATUS_PATH));
    assert_eq!(
        handler.calls(),
        0,
        "a blocked identity never reaches the provider"
    );
    assert!(
        response_payloads(&mut events).is_empty(),
        "a blocked identity hears nothing"
    );

    let (handler, _tmp) = status_gate(
        &responder,
        &source,
        &TrustList::default().identity(&identity, false),
        "request-status-untrusted",
    );
    let mut events = requester.transport.out_link_events();
    let err = requester
        .request(&desc, STATUS_PATH, Value::Nil)
        .await
        .unwrap_err();
    assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
    assert_eq!(
        handler.calls(),
        0,
        "an untrusted instance never reaches the provider"
    );
    let payloads = awaited_response_payloads(&mut events, 1).await;
    assert_eq!(payloads.len(), 1, "one refusal per request");
    let payload = &payloads[0];
    assert_eq!(&payload[payload.len() - 2..], &[0xcc, 0xf1]);
    for secret in CARD_SECRETS {
        assert!(!contains_bytes(payload, secret), "{secret} left the node");
    }

    let (handler, _tmp) = status_gate(
        &responder,
        &source,
        &TrustList::default().destination(&destination, &identity),
        "request-status-trusted",
    );
    let mut events = requester.transport.out_link_events();
    let now = SystemTime::now();
    let outcome = requester
        .request(&desc, STATUS_PATH, Value::Nil)
        .await
        .unwrap();
    assert_eq!(handler.calls(), 1);
    let card = StatusCard::from_value(&outcome).unwrap();
    assert_eq!(timeless(card.clone()), timeless(source.card(now)));
    assert_eq!(card.display_name.as_deref(), Some("Zed Quill"));
    assert_eq!(
        card.repo.as_ref().map(|repo| repo.name.as_str()),
        Some("REPO-SECRET-8")
    );
    assert!(card.served_at_secs > 0);
    let payloads = awaited_response_payloads(&mut events, 1).await;
    assert!(!payloads.is_empty(), "the served card crossed the wire");
    for payload in &payloads {
        assert!(
            !contains_bytes(payload, "/home/u"),
            "the repo path left the node inside a served card"
        );
    }
    requester.stop().await;
    responder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversize_status_card_round_trips_as_a_resource() {
    let source = Arc::new(FixtureSource::maximal());
    let (responder, requester, desc) = pair(Arc::new(Recorder::default())).await;
    let list = TrustList::default().destination(
        &requester_destination_hex(&requester),
        &identity_hex(&requester),
    );
    let (handler, _tmp) = status_gate(&responder, &source, &list, "request-status-oversize");

    let now = SystemTime::now();
    let outcome = requester
        .request(&desc, STATUS_PATH, Value::Nil)
        .await
        .unwrap();
    assert_eq!(handler.calls(), 1);
    let card = StatusCard::from_value(&outcome).unwrap();
    assert_eq!(timeless(card.clone()), timeless(source.card(now)));
    assert_eq!(
        card.objective.as_ref().map(|text| text.chars().count()),
        Some(OBJECTIVE_MAX_CHARS)
    );

    let minimal = Arc::new(FixtureSource::default());
    let (handler, _tmp) = status_gate(&responder, &minimal, &list, "request-status-minimal");
    let outcome = requester
        .request(&desc, STATUS_PATH, Value::Nil)
        .await
        .unwrap();
    assert_eq!(handler.calls(), 1);
    let card = StatusCard::from_value(&outcome).unwrap();
    assert_eq!(
        timeless(card),
        timeless(build_card(None, None, None, None, None, &[], now))
    );
    requester.stop().await;
    responder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_status_is_typed_and_never_store_and_forward() {
    let pair = NodePair::start("request-status-client").await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_destination = pair.node_a.destination_hash().await;
    let trusts_a = TrustList::default().destination(&a_destination, &a_identity);
    let source = Arc::new(FixtureSource {
        display_name: Some("Bea".into()),
        ..FixtureSource::secretive()
    });

    let (handler, _tmp) = status_gate(
        &pair.responder,
        &source,
        &trusts_a,
        "request-status-client-served",
    );
    let card = pair
        .node_a
        .request_status(Route::unasked(pair.responder.desc))
        .await
        .unwrap();
    assert_eq!(handler.calls(), 1);
    assert_eq!(card.display_name.as_deref(), Some("Bea"));
    assert_eq!(card.objective.as_deref(), Some("OBJ-SECRET-7"));
    // The card a peer last answered with is kept for completion, keyed by destination.
    let b_hex = pair.responder.desc.address_hash.to_hex_string();
    assert_eq!(pair.node_a.last_card(&b_hex), Some(card));
    assert_eq!(
        pair.node_a.last_card("0000000000000000000000000000dead"),
        None
    );

    let (handler, _tmp) = status_gate(
        &pair.responder,
        &source,
        &TrustList::default(),
        "request-status-client-stranger",
    );
    let err = pair
        .node_a
        .request_status_with(&pair.responder.desc, short_options())
        .await
        .unwrap_err();
    // Pins the decline's kind; keep it an exact comparison, not a matches!.
    assert_eq!(
        err,
        StatusError::Declined(pair.node_a.decline(DeclineKind::Silent, &b_hex))
    );
    assert_eq!(handler.calls(), 0);

    let (trust, _tmp) = trusts_a.open("request-status-client-placeholder");
    pair.responder
        .adapter
        .set_handler(Arc::new(Dispatcher::new(trust, Arc::new(LoggingKnockSink))));
    let err = pair
        .node_a
        .request_status(Route::unasked(pair.responder.desc))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        StatusError::NotServed(DispatchError::NoProvider {
            path: STATUS_PATH.to_string(),
        })
    );

    let slot = Arc::new(MeshSlot::default());
    slot.install(pair.node_a.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    let err = pair
        .node_a
        .request_status(Route::unasked(pair.responder.desc))
        .await
        .unwrap_err();
    assert_eq!(err, StatusError::Transport(RequestError::NotRunning));
    pair.responder.stop().await;
}

/// Node A trusts node B and asks for its card; B has A's identity on its list but not
/// this instance, so it answers `NoAccess`. A reads which side has not trusted whom,
/// B by its announced name and A by the full hash B's owner would trust, and that a
/// status request is never queued; the wire code appears nowhere in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_refusal_by_a_peer_that_has_not_trusted_this_instance_names_both_sides() {
    let pair = NodePair::start_with("request-status-not-trusted-by-peer", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let source = Arc::new(FixtureSource {
        display_name: Some("Bea".into()),
        ..FixtureSource::secretive()
    });
    let (handler, _tmp) = status_gate(
        &pair.responder,
        &source,
        &TrustList::default().identity(&a_identity, false),
        "request-status-not-trusted-by-peer-gate",
    );

    let err = pair
        .node_a
        .request_status_with(&pair.responder.desc, short_options())
        .await
        .unwrap_err();

    assert_eq!(handler.calls(), 0);
    // Pins the decline's kind; keep it an exact comparison, not a matches!.
    assert_eq!(
        err,
        StatusError::Declined(PeerDecline::refused(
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
    assert!(
        text.contains("(You do trust them.) A status request"),
        "{text}"
    );
    assert!(
        text.ends_with(
            "A status request is answered live or not at all; nothing queues it for later."
        ),
        "{text}"
    );
    assert!(!text.contains("0xf1"), "{text}");
    assert_eq!(pair.node_a.last_card(&b_instance), None);
    pair.responder.stop().await;
}

/// The listing and fetch twin of the status refusal: node B has node A's identity on
/// its list but not this instance, so its dispatcher answers `/list` and `/fetch` with
/// `NoAccess` before any provider is asked. A reads the same refusal from both, naming
/// B by its announced name and A by the full hash B's owner would trust; a transport
/// error it is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_and_fetch_refusals_by_a_peer_that_has_not_trusted_this_instance_name_both_sides() {
    let pair = NodePair::start_with("request-files-not-trusted-by-peer", |_| {}, trusting_b).await;
    pair.introduce_b_to_a().await;
    let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
    let a_instance = pair.node_a.destination_hash().await;
    let b_instance = pair.responder.desc.address_hash.to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .identity(&a_identity, false)
        .open("request-files-not-trusted-by-peer-gate");
    pair.responder
        .adapter
        .set_handler(Arc::new(Dispatcher::new(trust, Arc::new(LoggingKnockSink))));
    let b_who = unnamed_who(
        &pair.responder.desc.identity.address_hash.to_hex_string(),
        &b_instance,
    );
    let expected = PeerDecline::refused(&b_instance, Some(&b_who), a_instance.clone());

    let listed = pair
        .node_a
        .list_shares(Route::unasked(pair.responder.desc), Some("docs/"), None)
        .await
        .unwrap_err();
    let fetched = pair
        .node_a
        .fetch_file(Route::unasked(pair.responder.desc), "docs/a.md", None)
        .await
        .unwrap_err();

    for err in [listed, fetched] {
        // Pins the decline's kind; keep the exact payload comparison, not a matches!.
        let FileShareError::Declined(refusal) = &err else {
            panic!("a peer's refusal is not a transport failure: {err:?}");
        };
        assert_eq!(*refusal, expected);
        let text = err.to_string();
        assert!(
            text.starts_with(&format!(
                "\"{b_who}\" refused the request: it has not trusted this session ({a_instance})."
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access trust session {a_instance}")),
            "{text}"
        );
        assert!(!text.contains("0xf1"), "{text}");
        assert!(!text.contains("no access"), "{text}");
    }
    assert!(pair.node_a.last_listing(&b_instance).is_none());
    pair.responder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installing_a_runtime_registers_the_status_provider() {
    let started = started_runtime("request-status-install").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();

    assert!(
        started
            .runtime
            .dispatcher()
            .register(STATUS_PATH, Arc::new(Recorder::default()))
            .unwrap()
            .is_some(),
        "install must have put a provider where the placeholder was"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The production path end to end: node A serves `/status` through the dispatcher
/// `start` installed, from the slot it was installed into, over a trust list that
/// admits node B's instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slot_installed_runtime_serves_the_published_snapshot_with_the_override() {
    let b_identity = TransportIdentity::new_from_rand(OsRng);
    let b_identity_hash = b_identity.as_identity().address_hash;
    let pair = NodePair::start_with(
        "request-status-slot",
        |config| config.display_name = Some("Ada".into()),
        |responder| {
            let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
            TrustList::default().destination(
                &b_destination.to_hex_string(),
                &b_identity_hash.to_hex_string(),
            )
        },
    )
    .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(pair.node_a.clone()).unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.objective = Some("from the todo goal".into());
    snapshot.captured_at = SystemTime::now() - Duration::from_secs(5);
    slot.publish(snapshot);
    slot.set_objective_override(Some("from the override".into()));

    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.objective.as_deref(), Some("from the override"));
    assert_eq!(card.display_name.as_deref(), Some("Ada"));
    assert!(
        card.snapshot_age_secs.is_some_and(|age| age >= 5),
        "{:?} must be the age of the published snapshot",
        card.snapshot_age_secs
    );
    assert_eq!(card.state.code, STATE_IDLE);

    slot.set_objective_override(None);
    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.objective.as_deref(), Some("from the todo goal"));

    let with_body = pair.status_of_a(&b_identity, Value::from("ping")).await;
    assert_eq!(
        timeless(with_body),
        timeless(card),
        "the status provider ignores the request body"
    );

    assert!(slot.stop().await.unwrap());
    pair.responder.stop().await;
}

/// On the production path: node A started from a config with `mesh.about` serves a
/// card whose `about` is that text through the one `display_text` sanitiser (trimmed,
/// control sequences stripped) and advertises `fetch` in `caps`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_node_serves_its_configured_about_sanitised_and_advertises_fetch() {
    let b_identity = TransportIdentity::new_from_rand(OsRng);
    let b_identity_hash = b_identity.as_identity().address_hash;
    let pair = NodePair::start_with(
        "request-status-about",
        |config| {
            config.display_name = Some("Ada".into());
            config.about = Some("  Ask me about the \u{1b}[31mmesh\u{1b}[0m  ".into());
        },
        |responder| {
            let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
            TrustList::default().destination(
                &b_destination.to_hex_string(),
                &b_identity_hash.to_hex_string(),
            )
        },
    )
    .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(pair.node_a.clone()).unwrap();
    slot.publish(snapshot_fixture());

    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.display_name.as_deref(), Some("Ada"));
    assert_eq!(card.about.as_deref(), Some("Ask me about the mesh"));
    assert_eq!(card.caps, ["fetch"]);
    let Value::Map(entries) = card.to_value() else {
        panic!("a card is a map");
    };
    assert!(
        entries.iter().any(|(key, _)| key.as_str() == Some("caps")),
        "caps is on the wire"
    );
    assert!(
        entries.iter().any(|(key, _)| key.as_str() == Some("about")),
        "about is on the wire"
    );

    assert!(slot.stop().await.unwrap());
    pair.responder.stop().await;
}

/// On the production path: node A started with `mesh.person_name` and the default
/// `share_session_name` serves both names cleaned. Before a snapshot the session name
/// is read live; once one is published the card carries the name it was published
/// with until the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_node_serves_its_person_name_and_the_session_name_its_snapshot_carries() {
    let b_identity = TransportIdentity::new_from_rand(OsRng);
    let b_identity_hash = b_identity.as_identity().address_hash;
    let pair = NodePair::start_with(
        "request-status-names",
        |config| {
            config.person_name = Some("  Alexandra\u{1b}[1m  ".into());
        },
        |responder| {
            let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
            TrustList::default().destination(
                &b_destination.to_hex_string(),
                &b_identity_hash.to_hex_string(),
            )
        },
    )
    .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(pair.node_a.clone()).unwrap();
    slot.rename_session("first-name");

    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.session.as_deref(), Some("first-name"));
    assert_eq!(card.person_name.as_deref(), Some("Alexandra"));

    slot.publish(MeshSnapshot {
        session: CardSource::shared_session(slot.as_ref()),
        ..snapshot_fixture()
    });
    slot.rename_session("second-name");
    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(
        card.session.as_deref(),
        Some("first-name"),
        "the card is built from the snapshot, which still carries the name it was published with"
    );
    slot.publish(MeshSnapshot {
        session: CardSource::shared_session(slot.as_ref()),
        ..snapshot_fixture()
    });
    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.session.as_deref(), Some("second-name"));
    let Value::Map(entries) = card.to_value() else {
        panic!("a card is a map");
    };
    let keys: Vec<&str> = entries.iter().filter_map(|(key, _)| key.as_str()).collect();
    assert_eq!(&keys[..3], ["v", "session", "person_name"]);

    assert!(slot.stop().await.unwrap());
    pair.responder.stop().await;
}

/// `share_session_name: false` keeps the session name off the card and out of the
/// snapshot; with no `mesh.person_name` there is no `person_name` either, whatever
/// the display name is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_does_not_share_its_session_name_serves_neither_name() {
    let b_identity = TransportIdentity::new_from_rand(OsRng);
    let b_identity_hash = b_identity.as_identity().address_hash;
    let pair = NodePair::start_with(
        "request-status-no-names",
        |config| {
            config.share_session_name = false;
            config.display_name = Some("Ada".into());
        },
        |responder| {
            let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
            TrustList::default().destination(
                &b_destination.to_hex_string(),
                &b_identity_hash.to_hex_string(),
            )
        },
    )
    .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(pair.node_a.clone()).unwrap();
    slot.rename_session("codename");
    assert_eq!(CardSource::shared_session(slot.as_ref()), None);

    let card = pair.status_of_a(&b_identity, Value::Nil).await;
    assert_eq!(card.display_name.as_deref(), Some("Ada"));
    assert_eq!((card.session, card.person_name), (None, None));

    assert!(slot.stop().await.unwrap());
    pair.responder.stop().await;
}
