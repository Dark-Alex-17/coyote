use super::runtime::seed_own_grant;
use super::slot::{MeshNoteEvent, return_line};
use super::tasks::{log_aged_out_peers, prune_unused_envoy_stores, sweep_peers_once};
use super::*;
use crate::config::CommandPrefix;
use crate::config::mesh_config::{
    EnvoyMemoryConfig, MAX_TIMEOUT_SECS, MeshBrief, MeshRnsd, WorkerConfig,
};
use crate::hooks::HookEvent;
use crate::mesh::access::{AccessOptions, access_message, validate_access};
#[cfg(unix)]
use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::envoy_sessions::{EnvoyMemoryError, EnvoyRole, session_key};
use crate::mesh::events::{RecordingHookSink, env_value, one_fire};
use crate::mesh::limits::{PEER_RETRY_AFTER_CAPACITY, RefusalWindow};
use crate::mesh::message::{
    Filing, PEER_ID_MAX_CHARS, PEER_LINK_TIMEOUT, PEER_REQUEST_TIMEOUT, PeerSendOptions,
    from_request_body, is_received_reply, peer_lxmf_message, to_request_body,
};
use crate::mesh::notify::write_lines;
use crate::mesh::peers::PEER_TTL;
#[cfg(unix)]
use crate::mesh::peers::{PEER_TABLE_VERSION, PeerTableFile};
use crate::mesh::pending::{EscalationClass, INBOUND_RECORD_VERSION, InboundKind, InboundRecord};
use crate::mesh::propagation_fetch::InboundMessage;
use crate::mesh::request::{
    AdmittedRequest, DEFAULT_LINK_TIMEOUT, Deadline, Handler, NAME_HASH_LEN, PathHash, Reply,
    RequestId,
};
use crate::mesh::steering::review::AnsweredBy;
#[cfg(unix)]
use crate::mesh::test_support::{
    PeerStub, StartedRuntime, TestNodeHandle, TransportRelay, closed_port, held_port,
    loopback_relay, serve_as_daemon, started_runtime, started_runtime_on, started_runtime_on_with,
    started_runtime_with, started_runtime_with_options, status_round_trip,
};
use crate::mesh::test_support::{
    RecordingIdleSink, RecordingSink, TempDir, TestNode, TestNodeAttempt, TrustList, mesh_paths,
    notified_slot, peer_message, rnsd_config, snapshot_fixture, t_epoch,
};
use crate::mesh::trust::KeyChange;
#[cfg(unix)]
use crate::mesh::trust::{KeyChangeOutcome, TrustOptions};
use crate::mesh::{destination_address, rfc3339_utc};
use crate::source_scan;
use crate::supervisor::mailbox::EnvelopePayload;
use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};
#[cfg(unix)]
use async_trait::async_trait;
use rns_transport::destination::link::LinkId;
#[cfg(unix)]
use rns_transport::iface::tcp_server::TcpServer;
use rns_transport::rand_core::OsRng;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;

#[cfg(unix)]
const POLL: Duration = Duration::from_millis(100);
#[cfg(unix)]
const INTEROP_TIMEOUT: Duration = Duration::from_secs(15);
/// Covers the transport's fixed 5 s reconnect sleep plus one connect and the watcher's
/// handling of it.
#[cfg(unix)]
const CONNECT_LATER_TIMEOUT: Duration = Duration::from_secs(12);
/// How long a test leaves the interface watcher to act on events already sent, before
/// it checks that nothing more happened.
#[cfg(unix)]
const WATCH_SETTLE: Duration = Duration::from_secs(1);

/// The event names are what the model reads, so each stays the string it was.
#[test]
fn mesh_note_events_keep_their_event_names() {
    let names = [
        MeshNoteEvent::Message,
        MeshNoteEvent::Ask,
        MeshNoteEvent::Reply,
        MeshNoteEvent::Bulletin,
        MeshNoteEvent::Escalated,
    ]
    .map(MeshNoteEvent::as_str);
    assert_eq!(
        names,
        [
            "peer_message",
            "peer_ask",
            "peer_reply",
            "peer_bulletin",
            "peer_escalated"
        ]
    );
}

#[test]
fn every_peer_kind_maps_to_its_inbox_event() {
    let events = [
        PeerKind::Message,
        PeerKind::Ask,
        PeerKind::Reply,
        PeerKind::Bulletin,
    ]
    .map(MeshNoteEvent::for_kind);
    assert_eq!(
        events,
        [
            MeshNoteEvent::Message,
            MeshNoteEvent::Ask,
            MeshNoteEvent::Message,
            MeshNoteEvent::Bulletin,
        ]
    );
}

/// Unset timers leave every path's deadlines as they are; set ones apply only where
/// they are the longer, so a configured value can never shorten a deadline: the one
/// `validate` refuses would, if it got this far, leave each path's own in place.
/// The floors `validate` enforces are the shortest request and link defaults among the
/// five governed paths.
#[test]
fn request_timeouts_raise_a_deadline_and_never_lower_one() {
    let message = PeerSendOptions::default().request;
    let knock = KnockOptions::default().request;
    let list = RequestOptions {
        request_timeout: PEER_REQUEST_TIMEOUT,
        link_timeout: PEER_LINK_TIMEOUT,
        path_requested: false,
        foreground: false,
        first_contact: false,
    };
    let access = AccessOptions::default().request;
    let status = RequestOptions::default();
    assert_eq!(message.request_timeout, Duration::from_secs(15));
    assert_eq!(knock.request_timeout, Duration::from_secs(15));
    assert_eq!(status.request_timeout, Duration::from_secs(30));
    assert_eq!(status.link_timeout, Duration::from_secs(10));
    let governed = [message, knock, list, access, status];
    assert_eq!(
        governed.iter().map(|options| options.request_timeout).min(),
        Some(PEER_REQUEST_TIMEOUT)
    );
    assert_eq!(
        governed.iter().map(|options| options.link_timeout).min(),
        Some(DEFAULT_LINK_TIMEOUT)
    );

    let unset = RequestTimeouts::from(&MeshConfig::default());
    assert_eq!(
        unset,
        RequestTimeouts {
            request: None,
            link: None
        }
    );
    for defaults in governed {
        assert_eq!(unset.raise(defaults), defaults);
    }

    let lower = RequestTimeouts::from(&MeshConfig {
        request_timeout_secs: Some(1),
        link_timeout_secs: Some(1),
        ..Default::default()
    });
    for defaults in governed {
        assert_eq!(lower.raise(defaults), defaults, "{defaults:?}");
    }

    let between = RequestTimeouts::from(&MeshConfig {
        request_timeout_secs: Some(20),
        link_timeout_secs: Some(10),
        ..Default::default()
    });
    assert_eq!(
        between.raise(message).request_timeout,
        Duration::from_secs(20)
    );
    assert_eq!(
        between.raise(status).request_timeout,
        Duration::from_secs(30)
    );
    assert_eq!(between.raise(status).link_timeout, Duration::from_secs(10));

    let higher = RequestTimeouts::from(&MeshConfig {
        request_timeout_secs: Some(90),
        link_timeout_secs: Some(45),
        ..Default::default()
    });
    for defaults in governed {
        assert_eq!(
            higher.raise(defaults),
            RequestOptions {
                request_timeout: Duration::from_secs(90),
                link_timeout: Duration::from_secs(45),
                path_requested: false,
                foreground: false,
                first_contact: false,
            }
        );
    }
}

/// The cap `validate` puts on both timers keeps a raised deadline within what the
/// clock can hold: at `MAX_TIMEOUT_SECS` every governed path still gets a `Deadline`,
/// where `u64::MAX` seconds would overflow `Instant` on the first request.
#[test]
fn timers_at_the_cap_still_make_a_deadline() {
    let capped = RequestTimeouts::from(&MeshConfig {
        request_timeout_secs: Some(MAX_TIMEOUT_SECS),
        link_timeout_secs: Some(MAX_TIMEOUT_SECS),
        ..Default::default()
    });
    for defaults in [
        PeerSendOptions::default().request,
        RequestOptions::default(),
    ] {
        let options = capped.raise(defaults);
        assert_eq!(
            options.request_timeout,
            Duration::from_secs(MAX_TIMEOUT_SECS)
        );
        assert!(Deadline::after(options.request_timeout).remaining() > defaults.request_timeout);
        assert!(Deadline::after(options.link_timeout).remaining() > defaults.link_timeout);
    }
}

#[test]
fn slot_publish_then_read_returns_the_latest_snapshot() {
    let slot = MeshSlot::default();
    assert!(slot.snapshot().is_none());

    let first = snapshot_fixture();
    let first_at = first.captured_at;
    slot.publish(first);
    assert_eq!(slot.snapshot().unwrap().captured_at, first_at);

    let mut second = snapshot_fixture();
    second.captured_at = first_at + Duration::from_secs(1);
    slot.publish(second);
    assert_eq!(
        slot.snapshot().unwrap().captured_at,
        first_at + Duration::from_secs(1)
    );
}

#[test]
fn slot_override_and_brief_round_trip_and_clear() {
    let slot = MeshSlot::default();
    assert!(slot.objective_override().is_none());
    assert!(slot.digest().is_none());
    assert!(slot.user_brief().is_none());
    assert!(slot.brief().is_none());

    slot.set_objective_override(Some("review the mesh".into()));
    assert_eq!(
        slot.objective_override().unwrap().as_str(),
        "review the mesh"
    );
    slot.set_objective_override(None);
    assert!(slot.objective_override().is_none());

    slot.publish(snapshot_fixture());
    slot.publish_digest(Some(Digest {
        text: "- Working on the mesh".into(),
        generated_at: SystemTime::now(),
        covered_messages: 4,
    }));
    assert_eq!(slot.digest().unwrap().covered_messages, 4);
    let brief = slot.brief().unwrap();
    let heading = format!(
        "## Digest (as of {})\n- Working on the mesh",
        rfc3339_utc(slot.digest().unwrap().generated_at)
    );
    assert!(brief.text.contains(&heading), "{}", brief.text);
    assert_eq!(
        brief.digest_generated_at,
        Some(slot.digest().unwrap().generated_at)
    );

    slot.set_objective_override(Some("override goal".into()));
    let brief = slot.brief().unwrap();
    assert!(
        brief.text.contains("Objective: override goal"),
        "{}",
        brief.text
    );
    slot.set_objective_override(None);
    let brief = slot.brief().unwrap();
    assert!(brief.text.contains("Objective: ship it"), "{}", brief.text);

    slot.set_user_brief(Some("Ask before merging".into()));
    assert_eq!(slot.user_brief().unwrap().as_str(), "Ask before merging");
    let brief = slot.brief().unwrap();
    assert!(
        brief
            .text
            .contains("## Note from the user\nAsk before merging"),
        "{}",
        brief.text
    );

    slot.publish_digest(None);
    assert!(slot.digest().is_none());
    let brief = slot.brief().unwrap();
    assert!(!brief.text.contains("## Digest"), "{}", brief.text);
    assert_eq!(brief.digest_generated_at, None);
    slot.set_user_brief(None);
    assert!(slot.user_brief().is_none());
    assert!(!slot.brief().unwrap().text.contains("## Note from the user"));
}

#[test]
fn slot_refuses_a_digest_from_a_closed_epoch() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    let digest = Digest {
        text: "- Working on the mesh".into(),
        generated_at: SystemTime::now(),
        covered_messages: 4,
    };
    let epoch = slot.digest_epoch();
    assert!(slot.publish_digest_at(epoch, digest.clone()));
    assert!(slot.brief().unwrap().text.contains("## Digest (as of "));

    let next = slot.clear_digest_for_new_epoch();
    assert_eq!(next, epoch + 1);
    assert_eq!(slot.digest_epoch(), next);
    assert!(slot.digest().is_none());
    assert!(!slot.brief().unwrap().text.contains("## Digest"));

    assert!(!slot.publish_digest_at(epoch, digest.clone()));
    assert!(slot.digest().is_none());
    assert!(!slot.brief().unwrap().text.contains("## Digest"));

    assert!(slot.publish_digest_at(next, digest));
    assert_eq!(slot.digest().unwrap().covered_messages, 4);
}

#[test]
fn an_unchanged_digest_keeps_its_age_anchor_across_publishes() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    slot.publish_digest(Some(Digest {
        text: "- Working on the mesh".into(),
        generated_at: SystemTime::now() - Duration::from_secs(30),
        covered_messages: 4,
    }));
    let first = slot.brief().unwrap();
    let heading_line = |text: &str| {
        text.lines()
            .find(|line| line.starts_with("## Digest (as of "))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("no digest heading in {text}"))
    };
    let first_heading = heading_line(&first.text);

    slot.publish(snapshot_fixture());
    let second = slot.brief().unwrap();
    assert_eq!(second.digest_generated_at, first.digest_generated_at);
    assert_eq!(heading_line(&second.text), first_heading);
}

#[test]
fn slot_setters_trim_and_treat_blank_as_cleared() {
    let slot = MeshSlot::default();

    slot.set_objective_override(Some("  review the mesh \n".into()));
    assert_eq!(
        slot.objective_override().unwrap().as_str(),
        "review the mesh"
    );
    slot.set_objective_override(Some("  ".into()));
    assert!(slot.objective_override().is_none());

    slot.set_user_brief(Some("\tWorking on the mesh  ".into()));
    assert_eq!(slot.user_brief().unwrap().as_str(), "Working on the mesh");
    slot.set_user_brief(Some(" \n".into()));
    assert!(slot.user_brief().is_none());
}

#[test]
fn a_blank_override_or_user_brief_serves_the_same_brief_as_none() {
    let slot = MeshSlot::default();
    slot.set_user_brief(Some("  ".into()));
    assert!(slot.brief().is_none(), "no snapshot means no brief");

    slot.publish(snapshot_fixture());
    let plain = slot.brief().unwrap().text.clone();
    slot.set_objective_override(Some(" \t".into()));
    slot.set_user_brief(Some("\n".into()));
    assert_eq!(slot.brief().unwrap().text, plain);
    assert!(plain.contains("Objective: ship it"), "{plain}");
    assert!(!plain.contains("## Note from the user"), "{plain}");
}

#[test]
fn a_digest_racing_an_epoch_clear_never_outlives_the_clear() {
    let digest = Digest {
        text: "- Working on the mesh".into(),
        generated_at: SystemTime::now(),
        covered_messages: 4,
    };
    for _ in 0..300 {
        let slot = MeshSlot::default();
        slot.publish(snapshot_fixture());
        let epoch = slot.digest_epoch();
        let start = std::sync::Barrier::new(2);
        let (published, cleared) = std::thread::scope(|scope| {
            let publisher = scope.spawn(|| {
                start.wait();
                slot.publish_digest_at(epoch, digest.clone())
            });
            let clearer = scope.spawn(|| {
                start.wait();
                slot.clear_digest_for_new_epoch()
            });
            (publisher.join().unwrap(), clearer.join().unwrap())
        });
        // Whichever side won, the clear has run; a digest that was accepted must have
        // landed before it, so nothing of it may survive.
        assert_eq!(cleared, epoch + 1);
        assert_eq!(slot.digest_epoch(), cleared);
        assert!(slot.digest().is_none(), "published={published}");
        let text = slot.brief().unwrap().text.clone();
        assert!(!text.contains("## Digest"), "published={published}: {text}");
        assert!(!text.contains("Working on the mesh"), "{text}");
    }
}

#[test]
fn a_publish_drops_a_deferred_progress_snapshot() {
    let slot = Arc::new(MeshSlot::default());
    let mut deferred = snapshot_fixture();
    deferred.todo.add("deferred", None).unwrap();
    slot.defer_progress(deferred);
    let pending = slot.pending_progress_for_tests().unwrap();
    assert_eq!(pending.todo.todos.len(), 1);
    assert!(
        slot.snapshot().is_none(),
        "a deferral publishes nothing by itself"
    );

    slot.publish(snapshot_fixture());
    assert!(slot.pending_progress_for_tests().is_none());
    assert!(slot.snapshot().unwrap().todo.todos.is_empty());
}

#[test]
fn a_deferral_made_without_an_async_runtime_leaves_the_next_one_free_to_arm_a_timer() {
    let slot = Arc::new(MeshSlot::default());
    slot.defer_progress(snapshot_fixture());

    let mut later = snapshot_fixture();
    later.todo.add("later", None).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        slot.defer_progress(later);
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
    });
    assert!(slot.pending_progress_for_tests().is_none());
    assert_eq!(slot.snapshot().unwrap().todo.todos.len(), 1);
}

/// The brief's card names the session and its person as `/status` does: the published
/// session name and `mesh.person_name`, and the label you gave this session in place
/// of its name once you give it one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_brief_names_the_session_and_person_the_card_advertises() {
    let started = started_runtime_with("node-brief-own-names", |config| {
        config.person_name = Some("Maki".into());
        config.share_session_name = true;
    })
    .await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.publish(MeshSnapshot {
        session: Some("m2".into()),
        ..snapshot_fixture()
    });
    let text = slot.brief().unwrap().text.clone();
    assert!(text.contains("Session: m2\nUser: Maki\n"), "{text}");

    runtime
        .trust()
        .set_session_alias(
            runtime.fingerprint(),
            &runtime.current_destination_hash(),
            Some("maki-two"),
            &[],
        )
        .unwrap();
    slot.reassemble_brief();
    let text = slot.brief().unwrap().text.clone();
    assert!(text.contains("Session: maki-two\nUser: Maki\n"), "{text}");

    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
fn publish_reassembles_the_brief() {
    let slot = MeshSlot::default();
    slot.set_user_brief(Some("Ask before merging".into()));
    assert!(
        slot.brief().is_none(),
        "no snapshot means no mode to honour, so nothing is served"
    );

    slot.publish(snapshot_fixture());
    let brief = slot.brief().unwrap();
    assert!(
        brief
            .text
            .starts_with("## Status\nObjective: ship it\nCaps: fetch\nState: idle"),
        "{}",
        brief.text
    );
    assert!(
        brief
            .text
            .contains("## Note from the user\nAsk before merging"),
        "{}",
        brief.text
    );

    let mut manual = snapshot_fixture();
    manual.brief.mode = MeshBrief::Manual;
    manual.todo.goal = "ship it".into();
    manual.todo.add("write the seam", None).unwrap();
    slot.publish_digest(Some(Digest {
        text: "- from the digest".into(),
        generated_at: SystemTime::now(),
        covered_messages: 2,
    }));
    slot.publish(manual);
    let brief = slot.brief().unwrap();
    assert!(!brief.text.contains("from the digest"), "{}", brief.text);
    assert!(
        brief.text.contains("## Todo\nGoal: ship it"),
        "{}",
        brief.text
    );

    let mut off = snapshot_fixture();
    off.brief.mode = MeshBrief::Off;
    slot.publish(off);
    assert!(slot.brief().is_none());
}

#[test]
fn slot_consumer_reports_snapshot_age() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    let snap = slot.snapshot().unwrap();
    assert_eq!(
        snap.age(snap.captured_at + Duration::from_secs(5)),
        Duration::from_secs(5)
    );
}

#[test]
fn slot_without_a_notifier_falls_back_without_panicking() {
    let slot = MeshSlot::default();
    assert!(!slot.notifier_installed());
    slot.notify(Notification::new(Source::Mesh, "mesh is on"));
}

#[test]
fn slot_stderr_lines_spell_hints_in_a_prefix_set_after_the_slot_was_built() {
    let slot = MeshSlot::default();
    slot.command_prefix().store(CommandPrefix::Slash);
    let rendered = Notification::new(
        Source::Knock,
        "abcd1234 asks; run .mesh access trust abcd1234",
    )
    .render();
    let mut out = Vec::new();
    write_lines(
        &rendered.render_notification_lines(slot.notifier.stderr.prefix().load()),
        &mut out,
    );
    assert_eq!(
        out,
        b"[mesh:request] abcd1234 asks; run /mesh access trust abcd1234\n"
    );
}

#[test]
fn slot_notify_delivers_the_rendered_notification_to_the_installed_sink() {
    let (slot, sink) = notified_slot();

    let note = Notification::new(Source::Knock, "peer asks to be trusted");
    slot.notify(note.clone());
    assert_eq!(*sink.received(), vec![note.render()]);
}

/// Sanitising happens in the slot: the sink is handed prefixed, escape-free lines and
/// never the text the peer sent.
#[test]
fn slot_notify_renders_before_the_sink_sees_the_text() {
    let (slot, sink) = notified_slot();

    slot.notify(Notification::new(
        Source::Message,
        "hi\u{1b}[2J\n[mesh:request] fake",
    ));
    let received = sink.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].source(), Source::Message);
    assert_eq!(
        received[0].lines(),
        &["[mesh:message] hi", "[mesh:message] [mesh:request] fake"]
    );
}

#[test]
fn slot_set_notifier_replaces_the_previous_sink() {
    let slot = MeshSlot::default();
    let first = Arc::new(RecordingSink::default());
    let second = Arc::new(RecordingSink::default());
    slot.set_notifier(Arc::clone(&first) as Arc<dyn NotificationSink>);
    slot.set_notifier(Arc::clone(&second) as Arc<dyn NotificationSink>);

    slot.notify(Notification::new(Source::Message, "hello"));
    assert!(first.received().is_empty());
    assert_eq!(second.received().len(), 1);
}

#[test]
fn slot_clear_notifier_detaches_the_sink() {
    let (slot, sink) = notified_slot();
    slot.notify(Notification::new(Source::Mesh, "before"));
    assert_eq!(sink.received().len(), 1);
    assert!(slot.notifier_installed());

    slot.clear_notifier();
    assert!(!slot.notifier_installed());
    slot.notify(Notification::new(Source::Mesh, "after"));
    assert_eq!(sink.received().len(), 1);
}

fn idle_note(text: &str) -> IdleNotify {
    IdleNotify {
        source: Source::Message,
        text: text.into(),
        origin: NoticeOrigin::Peer("deadbeef".into()),
        progress: false,
        model_note: Some(Box::new(crate::mesh::notify::mesh_notification(
            "mesh_message",
            "deadbeef",
            "peer",
            true,
            "read it".into(),
        ))),
    }
}

#[test]
fn slot_push_idle_hands_the_whole_note_to_the_installed_idle_sink() {
    let (slot, notifier) = notified_slot();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    assert!(slot.push_idle(idle_note("hello")));
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].text.plain(), "hello");
    assert!(pushed[0].model_note.is_some());
    assert!(notifier.received().is_empty());
}

#[test]
fn slot_push_idle_without_a_driver_keeps_the_human_line_and_drops_the_model_note() {
    let (slot, notifier) = notified_slot();

    assert!(slot.push_idle(idle_note("hello")));
    let received = notifier.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].lines(), &["[mesh:message] hello"]);
}

#[test]
fn slot_push_idle_drops_the_note_when_the_driver_queue_is_full() {
    let (slot, notifier) = notified_slot();
    let idle = RecordingIdleSink::new(false);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    assert!(
        !slot.push_idle(idle_note("hello")),
        "the caller must learn the line was dropped"
    );
    assert!(idle.notes().is_empty());
    assert!(
        notifier.received().is_empty(),
        "a full driver queue must not become a path around the rate limiter"
    );
}

#[test]
fn slot_clear_idle_routes_later_pushes_to_the_notifier() {
    let (slot, notifier) = notified_slot();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    slot.clear_idle();
    slot.push_idle(idle_note("hello"));
    assert!(idle.notes().is_empty());
    assert_eq!(notifier.received().len(), 1);
}

const PEER_IDENTITY: [u8; 16] = [0xcd; 16];
const PEER_INSTANCE: [u8; 16] = [0xab; 16];

#[test]
fn the_shared_peer_message_comes_from_the_peer_these_tests_name() {
    let message = peer_message(PeerKind::Message, "m-1", None);
    assert_eq!(message.source_identity, hex_lower(&PEER_IDENTITY));
    assert_eq!(message.source_destination, hex_lower(&PEER_INSTANCE));
    assert_eq!(message.content, "words of m-1");
}

fn pending(id: &str) -> PendingRecord {
    let now = SystemTime::now();
    PendingRecord {
        version: PENDING_RECORD_VERSION,
        id: id.to_string(),
        peer_destination: hex_lower(&PEER_INSTANCE),
        peer_identity: hex_lower(&PEER_IDENTITY),
        thread: id.to_string(),
        question: "what now".to_string(),
        sent_at: Rfc3339::at(now),
        timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
        state: PendingState::Open,
        reply: None,
        kind: CorrelationKind::Ask,
        profile: None,
        sent_by: SentBy::Human,
    }
}

/// The line names one open question by when it was asked, several by how many and
/// the oldest, and none at all when nothing is open.
#[test]
fn the_is_back_line_counts_the_open_questions_and_dates_the_oldest() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 86_400);
    let asked = |id: &str, secs_ago: u64| PendingRecord {
        sent_at: Rfc3339::at(now - Duration::from_secs(secs_ago)),
        ..pending(id)
    };
    assert_eq!(return_line("bob", &[], now), None);
    assert_eq!(
        return_line("bob", &[asked("a", 2 * 86_400)], now)
            .unwrap()
            .plain(),
        "bob is back; your question from 2d ago is still open; .mesh messaging sent lists it"
    );
    assert_eq!(
        return_line("bob", &[asked("a", 60), asked("b", 3 * 3600)], now)
            .unwrap()
            .plain(),
        "bob is back; your 2 questions, the oldest from 3h ago, are still open; .mesh messaging sent lists them"
    );
}

/// Only a question still waiting on that peer counts: one already answered, one
/// asked of another instance, or a message still awaiting its reply gives no line;
/// an open question gives exactly one.
#[test]
fn a_returning_peer_is_announced_only_for_its_own_open_questions() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let peer = hex_lower(&PEER_INSTANCE);
    slot.correlations()
        .open(PendingRecord {
            state: PendingState::Answered,
            ..pending("answered")
        })
        .unwrap();
    slot.correlations()
        .open(PendingRecord {
            peer_destination: "ef".repeat(16),
            ..pending("elsewhere")
        })
        .unwrap();
    slot.correlations()
        .open(PendingRecord {
            kind: CorrelationKind::Message,
            ..pending("message")
        })
        .unwrap();

    PeerSurface::note_return(&slot, &peer);
    assert!(idle.notes().is_empty());

    slot.correlations().open(pending("open")).unwrap();
    PeerSurface::note_return(&slot, &peer.to_uppercase());
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    let text = pushed[0].text.plain();
    assert!(
        text.starts_with(&format!(
            "{} / {} is back; your question from ",
            short(&hex_lower(&PEER_IDENTITY)),
            short(&peer)
        )) && text.ends_with("s ago is still open; .mesh messaging sent lists it"),
        "{text}"
    );
    assert_eq!(
        pushed[0].origin,
        NoticeOrigin::Peer(short(&hex_lower(&PEER_IDENTITY)).to_string())
    );
}

fn peer_ids(envelopes: &[crate::supervisor::mailbox::Envelope]) -> Vec<&str> {
    envelopes
        .iter()
        .map(|envelope| match &envelope.payload {
            EnvelopePayload::Peer(message) => message.message_id.as_str(),
            other => panic!("not a peer envelope: {other:?}"),
        })
        .collect()
}

fn peer_of(envelope: &crate::supervisor::mailbox::Envelope) -> &PeerMessage {
    match &envelope.payload {
        EnvelopePayload::Peer(message) => message,
        other => panic!("not a peer envelope: {other:?}"),
    }
}

#[test]
fn a_long_message_keeps_its_cut_line_and_pointer_everywhere_but_the_full_lines() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let mut message = peer_message(PeerKind::Message, "m-1", None);
    message.content = format!("{}tail-word", "word ".repeat(60));

    slot.deliver_peer(message.clone());

    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert!(!format!("{notes:?}").contains("tail-word"), "{notes:?}");
    let pushed = idle.notes();
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let line = pushed[0].text.plain();
    assert!(
        line.starts_with(&format!("cdcdcdcd / {dest8} says: word word"))
            && line.ends_with("... (full text: .mesh messaging inbox)"),
        "{line}"
    );
    assert!(!line.contains("tail-word"), "{line}");
    assert_eq!(
        Notification::new(Source::Message, pushed[0].text.clone())
            .render()
            .render_full_lines(CommandPrefix::Dot),
        [format!(
            "[mesh:message] cdcdcdcd / {dest8} says: {}",
            message.content
        )]
    );
}

#[test]
fn deliver_peer_on_a_bare_slot_lands_in_the_inbox_and_queues_a_model_note_and_a_line() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    slot.correlations().open(pending("q-1")).unwrap();

    slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
    slot.deliver_peer(peer_message(PeerKind::Bulletin, "b-1", None));
    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-2", Some("q-unknown")));

    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(peer_ids(&envelopes), ["m-1", "b-1", "a-1", "r-1", "r-2"]);
    assert_eq!(envelopes[0].from, hex_lower(&PEER_INSTANCE));
    assert_eq!(envelopes[0].to, hex_lower(&[0x01; 16]));

    let notes = slot.take_model_notes();
    let summary: Vec<(&str, &str, &str, usize)> = notes
        .iter()
        .map(|note| {
            (
                note.event(),
                note.id().unwrap(),
                note.next_action(),
                note.count(),
            )
        })
        .collect();
    let peer_id = format!("peer:{}", &hex_lower(&PEER_INSTANCE)[..8]);
    assert_eq!(
        summary,
        [
            ("peer_message", peer_id.as_str(), "mesh__check_inbox", 2),
            ("peer_bulletin", peer_id.as_str(), "mesh__check_inbox", 1),
            ("peer_ask", peer_id.as_str(), "mesh__check_inbox", 1),
            ("peer_reply", "q-1", "mesh__collect --id q-1", 1),
        ],
        "a reply to nothing this node asked is an ordinary message, folded into the first"
    );
    assert!(
        notes
            .iter()
            .all(|note| note.tool_or_agent() == "mesh" && note.status() == "success")
    );
    assert!(slot.take_model_notes().is_empty());

    let pushed = idle.notes();
    assert_eq!(pushed.len(), 5);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    for note in pushed.iter() {
        assert_eq!(
            note.origin,
            NoticeOrigin::Peer(hex_lower(&PEER_IDENTITY)[..8].to_string())
        );
        assert!(
            note.model_note.is_none(),
            "the model's copy waits in the slot's notes, not on the idle line"
        );
    }
    let sources: Vec<Source> = pushed.iter().map(|note| note.source).collect();
    assert_eq!(
        sources,
        [
            Source::Message,
            Source::Message,
            Source::Message,
            Source::Reply,
            Source::Message
        ],
        "only a reply that answers an open question is a reply line"
    );
    assert_eq!(
        pushed[0].text.plain(),
        format!("cdcdcdcd / {dest8} says: words of m-1")
    );
    assert_eq!(
        pushed[1].text.plain(),
        format!("cdcdcdcd / {dest8} announces: words of b-1")
    );
    assert_eq!(
        pushed[2].text.plain(),
        format!("cdcdcdcd / {dest8} asks: words of a-1")
    );
    assert_eq!(
        pushed[3].text.plain(),
        format!("cdcdcdcd / {dest8} replies: words of r-1")
    );
    drop(pushed);
    assert_eq!(
        slot.correlations()
            .take_answer("q-1")
            .map(|reply| reply.message_id),
        Some("r-1".to_string())
    );
}

fn peer_payload(envelope: &crate::supervisor::mailbox::Envelope) -> &PeerMessage {
    match &envelope.payload {
        EnvelopePayload::Peer(message) => message,
        other => panic!("not a peer envelope: {other:?}"),
    }
}

#[test]
fn an_accepting_envoy_takes_messages_and_asks_and_nothing_else() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.correlations().open(pending("q-1")).unwrap();

    slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));
    slot.deliver_peer(peer_message(PeerKind::Bulletin, "b-1", None));
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-2", Some("q-unknown")));

    assert_eq!(
        envoy.job_ids(),
        ["m-1", "a-1"],
        "a reply to nothing we asked is a message, but one that never reaches the envoy"
    );
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(
        peer_ids(&envelopes),
        ["b-1", "r-1", "r-2"],
        "a bulletin, an answer to our question and a stray reply take the inbox path"
    );
    assert_eq!(peer_of(&envelopes[2]).kind, PeerKind::Message);
    let notes = slot.take_model_notes();
    let events: Vec<&str> = notes.iter().map(|note| note.event()).collect();
    assert_eq!(events, ["peer_bulletin", "peer_reply", "peer_message"]);
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 3);
    assert!(
        pushed
            .iter()
            .all(|note| !note.text.plain().contains("envoy"))
    );
}

#[test]
fn a_wire_reply_that_answers_nothing_never_reaches_the_envoy() {
    let slot = MeshSlot::default();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    slot.deliver_peer(peer_message(PeerKind::Message, "m-2", Some("whatever")));
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-3", Some("unknown")));

    assert!(envoy.job_ids().is_empty(), "{:?}", envoy.job_ids());
    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(peer_ids(&envelopes), ["m-2", "r-3"]);
}

fn assert_no_content(envs: &[(&'static str, String)], message: &PeerMessage) {
    for (key, value) in envs {
        assert!(
            !value.contains(&message.content) && !message.content.contains(value.as_str()),
            "{key}={value} carries the content"
        );
    }
}

#[test]
fn deliver_peer_fires_message_received_with_where_it_went_and_never_the_content() {
    let slot = MeshSlot::default();
    let sink = RecordingHookSink::attach(&slot.hooks());
    let mut message = peer_message(PeerKind::Ask, "a-1", None);
    message.title = Some("hello".to_string());
    message.content = "the secret words of the peer".to_string();
    message.via = PeerVia::StoreAndForward;

    slot.deliver_peer(message.clone());

    let envs = one_fire(&sink, HookEvent::MeshMessageReceived);
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_KIND"), Some("ask"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("a-1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_IN_REPLY_TO"), None);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
        Some(hex_lower(&PEER_IDENTITY).as_str())
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(hex_lower(&PEER_INSTANCE).as_str())
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_TITLE"), Some("hello"));
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_VIA"),
        Some("store-and-forward")
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_ROUTED"), Some("inbox"));
    assert_no_content(&envs, &message);

    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
    let envs = one_fire(&sink, HookEvent::MeshMessageReceived);
    assert_eq!(env_value(&envs, "COYOTE_MESH_ROUTED"), Some("envoy"));
    assert_eq!(envoy.job_ids(), ["m-1"]);

    slot.correlations().open(pending("q-1")).unwrap();
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));
    let envs = one_fire(&sink, HookEvent::MeshMessageReceived);
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_KIND"), Some("reply"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_IN_REPLY_TO"), Some("q-1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_ROUTED"), Some("inbox"));
}

#[test]
fn deliver_peer_fires_bulletin_received_for_a_bulletin() {
    let slot = MeshSlot::default();
    let sink = RecordingHookSink::attach(&slot.hooks());
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let mut message = peer_message(PeerKind::Bulletin, "b-1", None);
    message.content = "the secret words of the peer".to_string();

    slot.deliver_peer(message.clone());

    let envs = one_fire(&sink, HookEvent::MeshBulletinReceived);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_MESSAGE_KIND"),
        Some("bulletin")
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("b-1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_VIA"), Some("direct"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_ROUTED"), None);
    assert_no_content(&envs, &message);
    assert!(envoy.job_ids().is_empty());
}

#[test]
fn deliver_peer_with_no_hook_sink_delivers_and_records_nothing() {
    let slot = MeshSlot::default();
    slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["m-1"]);
}

#[test]
fn set_user_brief_fires_brief_updated_only_when_the_served_brief_changes() {
    let slot = MeshSlot::default();
    let sink = RecordingHookSink::attach(&slot.hooks());
    let note = "Ask before merging";

    slot.set_user_brief(Some(note.to_string()));
    assert!(
        sink.drain().is_empty(),
        "with no snapshot nothing is served, so nothing changed"
    );

    slot.publish(snapshot_fixture());
    sink.drain();
    slot.set_user_brief(Some(note.to_string()));
    assert!(sink.drain().is_empty(), "the same text changes nothing");

    slot.set_user_brief(Some("Merge freely".to_string()));
    let envs = one_fire(&sink, HookEvent::MeshBriefUpdated);
    assert_eq!(env_value(&envs, "COYOTE_MESH_BRIEF_SOURCE"), Some("user"));
    let served = slot.brief().unwrap().text.chars().count();
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_BRIEF_CHARS"),
        Some(served.to_string().as_str())
    );
    for (key, value) in &envs {
        assert!(!value.contains("Merge"), "{key}={value} carries the brief");
    }

    slot.set_user_brief(Some("Merge freely".to_string()));
    assert!(sink.drain().is_empty());
}

#[test]
fn set_session_note_fires_brief_updated_from_the_session_without_the_text() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    let sink = RecordingHookSink::attach(&slot.hooks());

    slot.set_session_note(Some("Chose the streaming parser".to_string()));

    let envs = one_fire(&sink, HookEvent::MeshBriefUpdated);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_BRIEF_SOURCE"),
        Some("session")
    );
    let served = slot.brief().unwrap().text.chars().count();
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_BRIEF_CHARS"),
        Some(served.to_string().as_str())
    );
    for (key, value) in &envs {
        assert!(
            !value.contains("streaming"),
            "{key}={value} carries the note"
        );
    }
    slot.set_session_note(Some("Chose the streaming parser".to_string()));
    assert!(sink.drain().is_empty(), "the same text changes nothing");
}

#[test]
fn a_session_note_is_served_beside_the_user_note_and_never_replaces_it() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    slot.set_user_brief(Some("Ask before merging".into()));

    slot.set_session_note(Some("Chose the streaming parser".into()));
    assert_eq!(slot.user_brief().unwrap().as_str(), "Ask before merging");
    let text = slot.brief().unwrap().text.clone();
    let session = text
        .find("## Notes from the session\nChose the streaming parser")
        .unwrap();
    let user = text
        .find("## Note from the user\nAsk before merging")
        .unwrap();
    assert!(session < user, "{text}");

    slot.set_session_note(None);
    assert!(slot.session_note().is_none());
    assert_eq!(slot.user_brief().unwrap().as_str(), "Ask before merging");
    let text = slot.brief().unwrap().text.clone();
    assert!(!text.contains("## Notes from the session"), "{text}");
    assert!(
        text.contains("## Note from the user\nAsk before merging"),
        "{text}"
    );
}

#[test]
fn a_session_note_is_not_served_under_manual_or_off() {
    for mode in [MeshBrief::Manual, MeshBrief::Off] {
        let slot = MeshSlot::default();
        let mut snapshot = snapshot_fixture();
        snapshot.brief.mode = mode;
        slot.publish(snapshot);
        slot.set_session_note(Some("Chose the streaming parser".into()));
        let served = slot.brief().map(|brief| brief.text.clone());
        assert!(
            !served.as_deref().unwrap_or_default().contains("streaming"),
            "{mode}: {served:?}"
        );
    }
}

#[tokio::test]
async fn stopping_the_mesh_clears_the_session_note() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    slot.set_user_brief(Some("Ask before merging".into()));
    slot.set_session_note(Some("Chose the streaming parser".into()));

    slot.stop().await.unwrap();

    assert!(slot.session_note().is_none());
    assert_eq!(slot.user_brief().unwrap().as_str(), "Ask before merging");
    assert!(!slot.brief().unwrap().text.contains("streaming"));
}

#[test]
fn publish_digest_at_fires_brief_updated_from_the_digest_for_the_current_epoch_only() {
    let slot = MeshSlot::default();
    slot.publish(snapshot_fixture());
    let sink = RecordingHookSink::attach(&slot.hooks());
    let digest = Digest {
        text: "- Working on the mesh hooks".into(),
        generated_at: SystemTime::now(),
        covered_messages: 4,
    };
    let epoch = slot.digest_epoch();

    assert!(slot.publish_digest_at(epoch, digest.clone()));

    let envs = one_fire(&sink, HookEvent::MeshBriefUpdated);
    assert_eq!(env_value(&envs, "COYOTE_MESH_BRIEF_SOURCE"), Some("digest"));
    let served = slot.brief().unwrap().text.chars().count();
    assert!(served > 0);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_BRIEF_CHARS"),
        Some(served.to_string().as_str())
    );
    for (key, value) in &envs {
        assert!(
            !value.contains("mesh hooks"),
            "{key}={value} carries the digest"
        );
    }

    assert!(slot.publish_digest_at(epoch, digest.clone()));
    assert!(sink.drain().is_empty(), "the same digest changes nothing");

    assert!(!slot.publish_digest_at(epoch + 1, digest.clone()));
    assert!(!slot.publish_digest_at(epoch.wrapping_sub(1), digest));
    assert!(
        sink.drain().is_empty(),
        "a digest from another epoch is dropped"
    );
}

#[test]
fn an_interim_message_naming_our_question_leaves_its_correlation_open() {
    let slot = MeshSlot::default();
    slot.correlations().open(pending("q-1")).unwrap();

    slot.deliver_peer(peer_message(PeerKind::Message, "n-1", Some("q-1")));

    assert!(slot.correlations().is_open("q-1"));
    assert!(slot.correlations().take_answer("q-1").is_none());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["n-1"]);
    assert_eq!(slot.take_model_notes()[0].event(), "peer_message");

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));

    assert!(!slot.correlations().is_open("q-1"));
    assert_eq!(
        slot.correlations()
            .take_answer("q-1")
            .map(|reply| reply.content),
        Some("words of r-1".to_string())
    );
}

#[test]
fn clearing_the_envoy_returns_messages_to_the_inbox_path() {
    let slot = MeshSlot::default();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.clear_envoy();

    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));

    assert!(envoy.job_ids().is_empty());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["a-1"]);
    assert_eq!(slot.take_model_notes()[0].event(), "peer_ask");
}

#[test]
fn a_body_handed_to_the_envoy_once_is_filed_not_run_again_when_it_returns_by_store_and_forward() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let first = peer_message(PeerKind::Message, "m-1", None);
    let mut repeat = first.clone();
    repeat.via = PeerVia::StoreAndForward;

    slot.deliver_peer(first.clone());
    slot.record_envoy_exchange(&first, "answered", Filing::Model);
    slot.deliver_peer(repeat);

    assert_eq!(envoy.job_ids(), ["m-1"]);
    let (envelopes, _) = slot.peer_inbox().drain();
    let ids = peer_ids(&envelopes);
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert_eq!(ids.iter().filter(|id| **id == "m-1").count(), 2);
    assert_eq!(peer_of(&envelopes[2]).via, PeerVia::StoreAndForward);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let pushed = idle.notes();
    assert_eq!(
        pushed.len(),
        2,
        "the exchange line and the repeat's summary line"
    );
    assert!(
        pushed[0].text.plain().contains("envoy replied: answered"),
        "{}",
        pushed[0].text
    );
    assert_eq!(
        pushed[1].text.plain(),
        format!("cdcdcdcd / {dest8} says: words of m-1")
    );
}

#[test]
fn the_envoy_window_keys_on_the_sending_identity_and_the_id_together() {
    let slot = MeshSlot::default();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let mut other_identity = peer_message(PeerKind::Ask, "a-1", None);
    other_identity.source_identity = hex_lower(&[0xdc; 16]);

    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));
    slot.deliver_peer(other_identity);
    slot.deliver_peer(peer_message(PeerKind::Ask, "a-2", None));

    assert_eq!(envoy.job_ids(), ["a-1", "a-1", "a-2"]);
    assert!(slot.peer_inbox().drain().0.is_empty());
}

#[test]
fn a_body_the_envoy_refused_is_offered_to_it_afresh_when_it_returns() {
    let slot = MeshSlot::default();
    slot.set_envoy(RecordingEnvoy::new(false, false) as Arc<dyn EnvoySink>);
    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));
    assert_eq!(peer_ids(&slot.peer_inbox().drain().0), ["a-1"]);

    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let mut repeat = peer_message(PeerKind::Ask, "a-1", None);
    repeat.via = PeerVia::StoreAndForward;
    slot.deliver_peer(repeat);

    assert_eq!(envoy.job_ids(), ["a-1"]);
    assert!(slot.peer_inbox().drain().0.is_empty());
}

#[test]
fn the_envoy_window_forgets_a_body_past_its_horizon() {
    let slot = MeshSlot::default();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    slot.deliver_peer_at(peer_message(PeerKind::Message, "m-1", None), t0);
    slot.deliver_peer_at(
        peer_message(PeerKind::Message, "m-1", None),
        t0 + BODY_DEDUP_HORIZON - Duration::from_secs(1),
    );
    slot.deliver_peer_at(
        peer_message(PeerKind::Message, "m-1", None),
        t0 + BODY_DEDUP_HORIZON,
    );

    assert_eq!(envoy.job_ids(), ["m-1", "m-1"]);
    assert_eq!(peer_ids(&slot.peer_inbox().drain().0), ["m-1"]);

    let mut window = BodyDedup::default();
    let key = ("cd".repeat(16), "m-1".to_string());
    assert!(window.insert_at(key.clone(), t0));
    assert!(!window.insert_at(
        key.clone(),
        t0 + BODY_DEDUP_HORIZON - Duration::from_secs(1)
    ));
    assert!(window.insert_at(key.clone(), t0 + BODY_DEDUP_HORIZON));
    assert!(
        !window.insert_at(key, t0),
        "a clock stepped back reads as just recorded"
    );
}

/// The window records a body when it arrives, not when the envoy takes it, so a body
/// that waited parked and was then handed over is filed, not run again, when it
/// returns by store-and-forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parked_body_handed_to_the_envoy_is_filed_not_run_again_when_it_returns() {
    let slot = Arc::new(MeshSlot::default());
    one_run_per_sender(&slot);
    let envoy = PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();
    let identity = hex_lower(&PEER_IDENTITY);
    let stored = stored_from(&identity, "m-parked");
    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();

    slot.deliver_peer(stored.clone());
    assert!(envoy.taken_ids().is_empty());
    assert_eq!(slot.peer_inbox().len(), 0, "parked, not filed");
    drop(in_flight);
    envoy.wait_for_taken(1).await;
    slot.deliver_peer(stored);

    assert_eq!(envoy.taken_ids(), ["m-parked"]);
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["m-parked"]);
    assert_eq!(peer_of(&envelopes[0]).via, PeerVia::StoreAndForward);
}

/// An inline file is staged and so claims nothing; only a reference the sender left
/// for this node to fetch is remembered, on the envoy route and the inbox route alike.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admitted_messages_reference_attachments_are_remembered_for_the_sender() {
    let started = started_runtime("node-reference-claims").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let file = |name: &str, reference: Option<&str>, staged: Option<&str>| Part::File {
        name: name.to_string(),
        size: 3,
        sha256: "ab".repeat(32),
        staged: staged.map(PathBuf::from),
        reference: reference.map(str::to_string),
    };
    let mut to_inbox = peer_message(PeerKind::Bulletin, "b-1", None);
    to_inbox.parts = vec![
        file("a.pdf", Some("shared/a.pdf"), None),
        file("b.pdf", None, Some("/inbox/b.pdf")),
    ];
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let mut to_envoy = peer_message(PeerKind::Message, "m-1", None);
    to_envoy.parts = vec![file("c.pdf", Some("shared/c.pdf"), None)];

    slot.deliver_peer(to_inbox);
    slot.deliver_peer(to_envoy);

    assert_eq!(envoy.job_ids(), ["m-1"]);
    let claims = runtime
        .memory()
        .claims_for_tests(&hex_lower(&PEER_INSTANCE))
        .unwrap();
    assert_eq!(
        claims
            .references()
            .map(|claim| (claim.path.as_str(), claim.message_id.as_str()))
            .collect::<Vec<_>>(),
        [("shared/a.pdf", "b-1"), ("shared/c.pdf", "m-1")]
    );
    assert!(claims.references().all(|claim| claim.staged.is_none()));

    runtime.memory().forget_identity(&hex_lower(&PEER_IDENTITY));
    assert!(
        runtime
            .memory()
            .claims_for_tests(&hex_lower(&PEER_INSTANCE))
            .is_none()
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The store-and-forward route files a message straight into the inbox, and its
/// references are remembered on that route too.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filed_messages_reference_attachments_are_remembered_for_the_sender() {
    let started = started_runtime("node-filed-reference-claims").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let mut filed = peer_message(PeerKind::Message, "m-1", None);
    filed.parts = vec![Part::File {
        name: "a.pdf".to_string(),
        size: 3,
        sha256: "ab".repeat(32),
        staged: None,
        reference: Some("shared/a.pdf".to_string()),
    }];

    PeerSurface::file_peer(slot.as_ref(), filed);

    assert_eq!(peer_ids(&slot.peer_inbox().drain().0), ["m-1"]);
    let claims = runtime
        .memory()
        .claims_for_tests(&hex_lower(&PEER_INSTANCE))
        .unwrap();
    assert_eq!(
        claims
            .references()
            .map(|claim| (claim.path.as_str(), claim.message_id.as_str()))
            .collect::<Vec<_>>(),
        [("shared/a.pdf", "m-1")]
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
fn the_envoy_window_forgets_the_oldest_body_past_its_capacity() {
    let mut window = BodyDedup::default();
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let key = |n: usize| ("cd".repeat(16), format!("m-{n}"));

    for n in 0..BODY_DEDUP_CAPACITY {
        assert!(window.insert_at(key(n), t0 + Duration::from_secs(n as u64)));
    }
    assert!(!window.insert_at(key(0), t0 + Duration::from_secs(5_000)));
    assert!(window.insert_at(key(BODY_DEDUP_CAPACITY), t0 + Duration::from_secs(5_000)));

    assert_eq!(window.at.len(), BODY_DEDUP_CAPACITY);
    assert_eq!(window.by_age.len(), BODY_DEDUP_CAPACITY);
    assert!(
        window.insert_at(key(0), t0 + Duration::from_secs(5_001)),
        "the oldest pair is forgotten and admitted as fresh"
    );
    assert!(
        !window.insert_at(key(2), t0 + Duration::from_secs(5_001)),
        "a pair inside the capacity is still remembered"
    );
}

/// The production code of this module's files, so a source-shape pin on the node
/// runtime keeps reading the code it guards when that code moves into a child file.
fn node_module_code() -> Vec<(PathBuf, Vec<String>)> {
    let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("mesh");
    source_scan::module_code(&mesh, "node")
}

/// The window lives in the slot alone: `BodyDedup` derives nothing that could write
/// it to disk, in any attribute above it, and nothing but the delivery path reads or
/// records through it. The field is private to this module, so the module's
/// production code is the whole reach; comments are not read, so the field's rustdoc
/// is not counted.
#[test]
fn the_envoy_window_is_held_in_memory_alone_and_touched_only_on_delivery() {
    let code = node_module_code();

    let mut blocks = Vec::new();
    for (path, lines) in &code {
        let shown = source_scan::crate_relative(path);
        let source = lines.join("\n");
        let declaration = "pub(super) struct BodyDedup {";
        for (declared, _) in source.match_indices(declaration) {
            let block_start = source_scan::attributes_start(&source, declared);
            let block_end = declared
                + source[declared..]
                    .find("\n}")
                    .unwrap_or_else(|| panic!("{shown}: the window's declaration closes"))
                + "\n}".len();
            let block = &source[block_start..block_end];
            blocks.push((shown.clone(), block.to_string()));
        }
    }
    assert_eq!(
        blocks.len(),
        1,
        "the window is declared once in the node: {:?}",
        blocks.iter().map(|(path, _)| path).collect::<Vec<_>>()
    );
    let (path, block) = &blocks[0];
    assert!(
        block.contains("#[derive("),
        "{path}: the derives sit in the scanned block"
    );
    assert!(
        ["Serialize", "Deserialize", "serde"]
            .iter()
            .all(|word| !block.contains(word)),
        "{path}: the window is never written to disk:\n{block}"
    );

    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let delivery = source_scan::functions_named("deliver", &roots)
        .expect("the delivery path is declared once");
    let delivery_span = delivery.line..delivery.line + delivery.text.lines().count();
    let field = "    envoy_bodies: parking_lot::Mutex<BodyDedup>,";
    let (mut field_lines, mut delivery_lines) = (0, 0);
    let mut strays = Vec::new();
    for (path, lines) in &code {
        for (index, line) in lines.iter().enumerate() {
            if !line.contains("envoy_bodies") {
                continue;
            }
            if line == field {
                field_lines += 1;
            } else if *path == delivery.path && delivery_span.contains(&(index + 1)) {
                delivery_lines += 1;
            } else {
                strays.push(format!(
                    "{}:{}: {}",
                    source_scan::crate_relative(path),
                    index + 1,
                    line.trim()
                ));
            }
        }
    }
    assert_eq!(field_lines, 1, "the window is one field of the slot");
    assert_eq!(
        delivery_lines, 2,
        "the delivery path records and forgets, nothing more"
    );
    assert!(
        strays.is_empty(),
        "envoy_bodies is touched outside deliver:\n{}",
        strays.join("\n")
    );
}

#[test]
fn a_refusing_envoy_leaves_the_inbox_path_as_it_was_plus_one_busy_line() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::new(false, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));

    assert!(envoy.job_ids().is_empty());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["a-1"]);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_ask");
    assert_eq!(notes[0].next_action(), "mesh__check_inbox");
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 2, "the summary line and one busy line");
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let id8 = &hex_lower(&PEER_IDENTITY)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("{id8} / {dest8} asks: words of a-1")
    );
    assert_eq!(
        pushed[1].text.plain(),
        format!(
            "{id8} / {dest8}: the envoy queue is full, filed in the inbox; further envoy_busy refusals from this session are folded for the hour"
        )
    );
    for note in pushed.iter() {
        assert_eq!(note.source, Source::Message);
        assert_eq!(
            note.origin,
            NoticeOrigin::Peer(hex_lower(&PEER_IDENTITY)[..8].to_string())
        );
        assert!(note.model_note.is_none());
    }
}

/// Five refusals of one reason from one identity in an hour earn one REPL line; the
/// originals all reach the inbox, and the peer's reply is not attempted with no
/// runtime to send it (this test runs with no tokio runtime at all).
#[test]
fn repeated_envoy_refusals_from_one_peer_fold_to_one_line() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::refusing(RefusalReason::PeerConcurrency);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    for n in 0..5 {
        slot.deliver_peer(peer_message(PeerKind::Ask, &format!("a-{n}"), None));
    }

    assert!(envoy.job_ids().is_empty());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["a-0", "a-1", "a-2", "a-3", "a-4"]);
    let pushed = idle.notes();
    let folded: Vec<String> = pushed
        .iter()
        .map(|note| note.text.plain())
        .filter(|text| text.contains("already has a message with the envoy"))
        .collect();
    assert_eq!(folded.len(), 1, "{pushed:?}");
    assert_eq!(
        pushed.len(),
        6,
        "five summary lines and one folded refusal line: {pushed:?}"
    );
}

/// An envoy refusal of a stored message owes the peer one typed reply per identity,
/// per reason, per hour, like a refused admission; over a link the peer is waiting,
/// so every refusal is answered. Both originals are filed either way. With the mesh
/// off the reply has nowhere to go, and the warning that says so is the one
/// observable attempt.
#[test]
fn a_store_and_forward_envoy_refusal_is_answered_once_per_identity_per_reason_per_hour() {
    install_log_collector();
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::refusing(RefusalReason::EnvoyBusy);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    for id in ["stored-envoy-0", "stored-envoy-1"] {
        let mut message = peer_message(PeerKind::Message, id, None);
        message.via = PeerVia::StoreAndForward;
        slot.deliver_peer(message);
    }
    for id in ["linked-envoy-0", "linked-envoy-1"] {
        slot.deliver_peer(peer_message(PeerKind::Message, id, None));
    }

    assert!(envoy.job_ids().is_empty());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(
        peer_ids(&envelopes),
        [
            "stored-envoy-0",
            "stored-envoy-1",
            "linked-envoy-0",
            "linked-envoy-1"
        ]
    );
    let warned = warn_snapshot();
    let attempts: Vec<&String> = warned
        .iter()
        .filter(|line| line.starts_with("Mesh refusal of "))
        .filter(|line| line.contains("-envoy-"))
        .collect();
    let dest8 = short(&hex_lower(&PEER_INSTANCE)).to_string();
    assert_eq!(
        attempts,
        [
            &format!(
                "Mesh refusal of stored-envoy-0 to instance {dest8} could not be sent: mesh is off"
            ),
            &format!(
                "Mesh refusal of linked-envoy-0 to instance {dest8} could not be sent: mesh is off"
            ),
            &format!(
                "Mesh refusal of linked-envoy-1 to instance {dest8} could not be sent: mesh is off"
            ),
        ],
        "{warned:#?}"
    );
}

#[test]
fn fold_lines_report_rolled_counts_then_the_first_refusal_of_the_hour() {
    let fold_lines = |who, reason, path, notice: &FoldNotice| -> Vec<String> {
        super::fold_lines(who, reason, path, notice)
            .iter()
            .map(NoticeText::plain)
            .collect()
    };
    let surfaced = FoldNotice {
        surface: true,
        reports: vec![
            (RefusalReason::RateLimited, 39),
            (RefusalReason::TokenCeiling, 1),
        ],
    };
    assert_eq!(
        fold_lines(
            "alice",
            RefusalReason::PeerConcurrency,
            RefusalPath::Filed(PeerVia::Direct),
            &surfaced
        ),
        [
            "39 more rate_limited refusals from alice were folded in the last hour",
            "1 more token_ceiling refusal from alice was folded in the last hour",
            "alice: already has a message with the envoy, filed in the inbox; further peer_concurrency refusals from this session are folded for the hour",
        ]
    );
    assert!(
        fold_lines(
            "alice",
            RefusalReason::RateLimited,
            RefusalPath::Link,
            &FoldNotice::default()
        )
        .is_empty()
    );
    let first = FoldNotice {
        surface: true,
        reports: Vec::new(),
    };
    for path in [
        RefusalPath::Link,
        RefusalPath::Filed(PeerVia::Direct),
        RefusalPath::Filed(PeerVia::StoreAndForward),
        RefusalPath::Task(PeerVia::Direct),
        RefusalPath::Task(PeerVia::StoreAndForward),
    ] {
        for reason in RefusalReason::ALL {
            let lines = fold_lines("cdcdcdcd", reason, path, &first);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].starts_with("cdcdcdcd: "), "{}", lines[0]);
            let became = match (reason, path) {
                (_, RefusalPath::Link) => "refused on its connection",
                (RefusalReason::RateLimited, RefusalPath::Filed(PeerVia::StoreAndForward)) => {
                    "arrived through a mailbox server, the sender is told once an hour"
                }
                (_, RefusalPath::Filed(_)) => "filed in the inbox",
                (_, RefusalPath::Task(PeerVia::Direct)) => "; the sender is told by reply",
                (_, RefusalPath::Task(PeerVia::StoreAndForward)) => {
                    "; arrived through a mailbox server, the sender is told once per window"
                }
            };
            assert!(lines[0].contains(became), "{}", lines[0]);
            if let RefusalPath::Task(_) = path {
                assert!(lines[0].starts_with("cdcdcdcd: a task "), "{}", lines[0]);
            }
            assert!(
                lines[0].contains(&format!("further {} refusals", reason.as_str())),
                "{}",
                lines[0]
            );
            assert!(lines[0].is_ascii(), "{}", lines[0]);
        }
    }
    assert_eq!(
        fold_lines(
            "alice",
            RefusalReason::RateLimited,
            RefusalPath::Link,
            &first
        ),
        [
            "alice: over the hourly message limit, refused on its connection; further rate_limited refusals from this session are folded for the hour"
        ]
    );
    assert_eq!(
        fold_lines(
            "alice",
            RefusalReason::RateLimited,
            RefusalPath::Filed(PeerVia::StoreAndForward),
            &first
        ),
        [
            "alice: over the hourly message limit; arrived through a mailbox server, the sender is told once an hour; further rate_limited refusals from this session are folded for the hour"
        ]
    );
    assert_eq!(
        fold_lines(
            "alice",
            RefusalReason::PeerConcurrency,
            RefusalPath::Link,
            &first
        ),
        [
            "alice: already has a message with the envoy, refused on its connection; further peer_concurrency refusals from this session are folded for the hour"
        ]
    );
    assert_eq!(
        fold_lines(
            "alice",
            RefusalReason::TokenCeiling,
            RefusalPath::Task(PeerVia::StoreAndForward),
            &first
        ),
        [
            "alice: a task was refused, over its daily token ceiling; arrived through a mailbox server, the sender is told once per window; further token_ceiling refusals from this session are folded for the hour"
        ]
    );
}

/// Both ways a peer message arrives, off a link through the `/message` provider and
/// off a propagation node through `PeerRouting`, end in the same `deliver_peer`, so
/// the envoy sees both.
#[tokio::test]
async fn both_inbound_entry_points_route_to_the_envoy() {
    let slot = Arc::new(MeshSlot::default());
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let identity = TransportIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();

    let handler = PeerMessageHandler::new(Arc::downgrade(&slot) as Weak<dyn PeerSurface>);
    let direct = OutboundPeer::new(PeerKind::Ask, "over the link", None, None, None).unwrap();
    let body = to_request_body(&direct, 1_700_000_000.0);
    let reply = handler
        .handle(AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: crate::mesh::test_support::packed(&body),
            body,
        })
        .await;
    match reply {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &direct.id), "{value}")
        }
        Reply::Code(code) => panic!("refused: {code:?}"),
        Reply::Silent => panic!("the message was not acknowledged"),
    }

    let (trust, _trust_dir) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("node-envoy-routing");
    let stored = OutboundPeer::new(PeerKind::Message, "from the node", None, None, None).unwrap();
    let lxmf = peer_lxmf_message(&stored, &origin);
    let inner = NullSink;
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    routing.deliver(InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: identity_hex.clone(),
        source_delivery_hash: hex_lower(&[0x03; 16]),
        timestamp: 1_700_000_000.0,
        title: None,
        content: Some(lxmf.content),
        fields: lxmf.fields,
        raw_fields: None,
        stamp_value: None,
    });

    assert_eq!(envoy.job_ids(), [direct.id.as_str(), stored.id.as_str()]);
    let jobs = envoy.jobs.lock();
    assert_eq!(jobs[0].kind, PeerKind::Ask);
    assert_eq!(jobs[0].via, PeerVia::Direct);
    assert_eq!(jobs[0].source_destination, destination);
    assert_eq!(jobs[1].kind, PeerKind::Message);
    assert_eq!(jobs[1].via, PeerVia::StoreAndForward);
    assert_eq!(jobs[1].source_destination, destination);
    drop(jobs);
    assert!(slot.peer_inbox().drain().0.is_empty());
    assert!(slot.take_model_notes().is_empty());
}

struct NullSink;

impl InboundSink for NullSink {
    fn deliver(&self, message: InboundMessage) -> propagation_fetch::Delivery {
        panic!("a peer message must not fall through to the plain inbox: {message:?}");
    }
}

/// An admitted `/message` request from `identity` at the instance `destination`.
fn admitted_request(
    identity: &TransportIdentity,
    destination: &str,
    message: &OutboundPeer,
) -> AdmittedRequest {
    let body = to_request_body(message, 1_700_000_000.0);
    AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: crate::mesh::test_support::packed(&body),
        body,
    }
}

/// A slot nobody installed a work inbox on has none, and refuses a task as a node that
/// predates work refuses an unknown kind: `InvalidData` (0xf4) on a link and a drop when
/// fetched, neither counted against the sender's hourly window.
#[tokio::test]
async fn a_slot_without_a_work_inbox_refuses_a_task_with_the_v1_bytes_on_both_routes_uncounted() {
    let slot = Arc::new(MeshSlot::default());
    assert!(PeerSurface::work_inbox(&*slot).is_none());
    let identity = TransportIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let handler = PeerMessageHandler::new(Arc::downgrade(&slot) as Weak<dyn PeerSurface>);
    let task = OutboundPeer::new(PeerKind::Task, "build it", None, None, None).unwrap();

    let reply = handler
        .handle(admitted_request(&identity, &destination, &task))
        .await;
    let Reply::Code(code) = reply else {
        panic!("a task over a link is not refused");
    };
    assert_eq!(
        crate::mesh::test_support::packed(&code.to_wire()),
        [0xcc, 0xf4]
    );
    assert_eq!(slot.limits().window_of(&identity_hex, Instant::now()), None);

    let (trust, _trust_dir) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("node-task-without-work-inbox");
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn PeerSurface>),
        inner: &NullSink,
    };
    let lxmf = peer_lxmf_message(&task, &origin);
    let delivery = routing.deliver(InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: identity_hex.clone(),
        source_delivery_hash: hex_lower(&[0x03; 16]),
        timestamp: 1_700_000_000.0,
        title: None,
        content: Some(lxmf.content),
        fields: lxmf.fields,
        raw_fields: None,
        stamp_value: None,
    });
    assert_eq!(delivery, propagation_fetch::Delivery::Dropped);
    assert_eq!(slot.limits().window_of(&identity_hex, Instant::now()), None);
    assert!(slot.peer_inbox().drain().0.is_empty());
}

/// A third message in an hour from one identity is refused on its link with
/// `Throttled` before the envoy sees it, while another identity's first message is
/// acknowledged; the refusal earns one REPL line, folded thereafter.
#[tokio::test]
async fn the_message_provider_throttles_the_third_message_in_an_hour_per_identity() {
    let slot = Arc::new(MeshSlot::default());
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 2,
        concurrency: 64,
        ..PeerLimitConfig::default()
    });
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let a = TransportIdentity::new_from_rand(OsRng);
    let a_destination = destination_address(&origin.0, a.address_hash()).to_hex_string();
    let b = TransportIdentity::new_from_rand(OsRng);
    let b_destination = destination_address(&origin.0, b.address_hash()).to_hex_string();
    let handler = PeerMessageHandler::new(Arc::downgrade(&slot) as Weak<dyn PeerSurface>);

    let mut acked = Vec::new();
    let mut throttled = 0;
    for n in 0..4 {
        let out = OutboundPeer::new(PeerKind::Ask, &format!("a {n}"), None, None, None).unwrap();
        match handler
            .handle(admitted_request(&a, &a_destination, &out))
            .await
        {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{value}");
                acked.push(out.id.clone());
            }
            Reply::Code(code) => {
                assert_eq!(code, RefusalCode::Throttled);
                throttled += 1;
            }
            Reply::Silent => panic!("message {n} was neither acknowledged nor refused"),
        }
    }
    assert_eq!(acked.len(), 2);
    assert_eq!(throttled, 2);
    assert_eq!(
        envoy.job_ids(),
        acked,
        "the refused messages never reach the envoy"
    );

    let from_b = OutboundPeer::new(PeerKind::Ask, "b 0", None, None, None).unwrap();
    assert!(matches!(
        handler
            .handle(admitted_request(&b, &b_destination, &from_b))
            .await,
        Reply::Value(_)
    ));
    assert_eq!(envoy.job_ids().len(), 3);
    assert!(slot.peer_inbox().drain().0.is_empty());
    let a8 = &a.address_hash().to_hex_string()[..8];
    let a_dest8 = short(&a_destination);
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "{a8} / {a_dest8}: over the hourly message limit, refused on its connection; further rate_limited refusals from this session are folded for the hour"
        )
    );
    assert_eq!(pushed[0].origin, NoticeOrigin::Peer(a8.to_string()));
}

/// The same limit on the store-and-forward path: the third propagated message in an
/// hour is filed in the inbox and the envoy never sees it; the one typed reply the
/// sender is owed has nowhere to go with the mesh off.
#[test]
fn peer_routing_files_the_third_message_in_an_hour_per_identity() {
    let slot = Arc::new(MeshSlot::default());
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 2,
        concurrency: 64,
        ..PeerLimitConfig::default()
    });
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let a = TransportIdentity::new_from_rand(OsRng);
    let a_hex = a.address_hash().to_hex_string();
    let a_destination = destination_address(&origin.0, a.address_hash()).to_hex_string();
    let b = TransportIdentity::new_from_rand(OsRng);
    let b_hex = b.address_hash().to_hex_string();
    let b_destination = destination_address(&origin.0, b.address_hash()).to_hex_string();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&a_destination, &a_hex)
        .destination(&b_destination, &b_hex)
        .open("node-routing-throttle");
    let inner = NullSink;
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let propagated = |from: &str, content: &str| {
        let out = OutboundPeer::new(PeerKind::Message, content, None, None, None).unwrap();
        let lxmf = peer_lxmf_message(&out, &origin);
        (
            out.id,
            InboundMessage {
                transient_id: [1u8; 32],
                message_id: [2u8; 32],
                source_identity_hash: from.to_string(),
                source_delivery_hash: hex_lower(&[0x03; 16]),
                timestamp: 1_700_000_000.0,
                title: None,
                content: Some(lxmf.content),
                fields: lxmf.fields,
                raw_fields: None,
                stamp_value: None,
            },
        )
    };

    let mut sent = Vec::new();
    for n in 0..3 {
        let (id, message) = propagated(&a_hex, &format!("a {n}"));
        routing.deliver(message);
        sent.push(id);
    }
    assert_eq!(
        envoy.job_ids(),
        sent[..2],
        "the third never reaches the envoy"
    );
    let (id, message) = propagated(&b_hex, "b 0");
    routing.deliver(message);
    assert_eq!(envoy.job_ids().len(), 3);
    assert_eq!(envoy.job_ids()[2], id);
    let (filed, dropped) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&filed), [sent[2].as_str()]);
    assert_eq!(dropped, 0);
    assert_eq!(
        idle.notes()
            .iter()
            .filter(|note| note.text.plain().contains("over the hourly message limit"))
            .count(),
        1
    );
}

/// The fetch path's chain, mirroring the chain `fetch_propagated` builds: knocks peel
/// off first, then access requests, then peer messages, and whatever is none of those
/// reaches the plain inbox sink.
#[test]
fn the_lxmf_routing_chain_hands_each_type_to_its_own_stage_and_the_rest_to_the_inbox() {
    let tmp = TempDir::new("node-routing-chain");
    let slot = Arc::new(slot_with_inbound(&tmp));
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let knock_origin = OriginName([8u8; NAME_HASH_LEN]);
    let peer = TransportIdentity::new_from_rand(OsRng);
    let peer_hex = peer.address_hash().to_hex_string();
    let peer_destination = destination_address(&origin.0, peer.address_hash()).to_hex_string();
    let knocker = TransportIdentity::new_from_rand(OsRng);
    let knocker_hex = knocker.address_hash().to_hex_string();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&peer_destination, &peer_hex)
        .identity(&knocker_hex, false)
        .open("node-routing-chain-trust");
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
    let gate = KnockGate::new(
        trust.clone(),
        peers,
        KnockCache::new(&tmp.path, 24),
        MeshHooks::default(),
    );
    let inbox = CountingSink::default();
    let peer_stage = PeerRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn PeerSurface>),
        inner: &inbox,
    };
    let access_stage = AccessRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn AccessSurface>),
        inner: &peer_stage,
    };
    let chain = KnockRouting {
        gate: &gate,
        inner: &access_stage,
    };
    let fetched = |message: &OutboundMessage, from: &str| InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: from.to_string(),
        source_delivery_hash: hex_lower(&[0x03; 16]),
        timestamp: 1_700_000_000.0,
        title: message.title.clone(),
        content: Some(message.content.clone()),
        fields: message.fields.clone(),
        raw_fields: None,
        stamp_value: None,
    };

    let knock = knock_message(&KnockIntro::new("let me in").unwrap(), &knock_origin);
    chain.deliver(fetched(&knock, &knocker_hex));
    let request = validate_access("a-1", vec!["src/x.rs".to_string()], "please").unwrap();
    chain.deliver(fetched(&access_message(&request, &origin), &peer_hex));
    let stored = OutboundPeer::new(PeerKind::Message, "from the node", None, None, None).unwrap();
    chain.deliver(fetched(&peer_lxmf_message(&stored, &origin), &peer_hex));
    let plain = OutboundMessage {
        title: None,
        content: b"plain lxmf".to_vec(),
        fields: None,
    };
    chain.deliver(fetched(&plain, &peer_hex));

    let knocks = gate.cache().list(SystemTime::now()).unwrap();
    assert_eq!(knocks.len(), 1, "the gate saw the knock and nothing else");
    assert_eq!(knocks[0].identity_hash, knocker_hex);
    assert_eq!(knocks[0].intro.as_deref(), Some("let me in"));

    let filed = slot
        .inbound_store()
        .unwrap()
        .list(SystemTime::now())
        .unwrap();
    assert_eq!(
        filed.len(),
        1,
        "the access surface saw the request and nothing else"
    );
    assert_eq!(filed[0].id, "a-1");
    assert_eq!(filed[0].kind, InboundKind::Access);
    assert_eq!(filed[0].peer_identity, peer_hex);
    assert_eq!(filed[0].peer_destination, peer_destination);

    let (delivered, dropped) = slot.peer_inbox().drain();
    assert_eq!(
        peer_ids(&delivered),
        [stored.id.as_str()],
        "the peer surface saw the message and nothing else"
    );
    assert_eq!(dropped, 0);

    let plain_messages = inbox.0.lock();
    assert_eq!(
        plain_messages.len(),
        1,
        "only the plain message reaches the inbox sink"
    );
    assert_eq!(
        plain_messages[0].content.as_deref(),
        Some(b"plain lxmf".as_slice())
    );
    assert_eq!(plain_messages[0].source_identity_hash, peer_hex);
}

#[derive(Default)]
struct CountingSink(parking_lot::Mutex<Vec<InboundMessage>>);

impl InboundSink for CountingSink {
    fn deliver(&self, message: InboundMessage) -> propagation_fetch::Delivery {
        self.0.lock().push(message);
        propagation_fetch::Delivery::Delivered
    }
}

/// An offer the envoy refuses gives its reservation back on the spot, so the release
/// hook runs inside the offer. Neither a held message arriving with nothing parked
/// nor a parked one dispatched after its sender's run ends is offered with `held`
/// locked: the hook finds it free every time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_offer_releases_with_the_held_queue_unlocked() {
    struct BusyAfterReserving(Arc<PeerLimits>);

    impl EnvoySink for BusyAfterReserving {
        fn accept(&self, job: EnvoyJob) -> Result<(), PeerRefusal> {
            let _reservation = self
                .0
                .try_reserve(&job.message.source_identity, Instant::now())?;
            Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy))
        }

        fn answer_closed(&self, closed: ClosedQuestion, _: &str) -> Result<(), ClosedQuestion> {
            Err(closed)
        }

        fn holds(&self, _: &str) -> bool {
            false
        }

        fn interrupt(&self) {}
    }

    let slot = Arc::new(MeshSlot::default());
    slot.limits().configure(PeerLimitConfig {
        concurrency: 1,
        messages_per_hour: 0,
        ..PeerLimitConfig::default()
    });
    slot.set_envoy(Arc::new(BusyAfterReserving(Arc::clone(slot.limits()))) as Arc<dyn EnvoySink>);
    slot.watch_releases();
    let unlocked: Arc<parking_lot::Mutex<Vec<bool>>> = Arc::default();
    slot.limits().set_release_hook({
        let slot = Arc::downgrade(&slot);
        let unlocked = Arc::clone(&unlocked);
        Arc::new(move |identity: &str| {
            if let Some(slot) = slot.upgrade() {
                unlocked
                    .lock()
                    .push(slot.envoy_delivery.held.try_lock().is_some());
                if slot.envoy_delivery.held_count.load(Ordering::SeqCst) > 0 {
                    slot.schedule_held(identity.to_string());
                }
            }
        })
    });
    let identity = hex_lower(&PEER_IDENTITY);
    let stored = |id: &str| {
        let mut message = peer_message(PeerKind::Message, id, None);
        message.via = PeerVia::StoreAndForward;
        message
    };

    slot.deliver_peer(stored("held-busy-0"));
    assert_eq!(*unlocked.lock(), [true], "the arrival's refused offer");
    assert_eq!(slot.peer_inbox().len(), 1);

    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    slot.deliver_peer(stored("held-busy-1"));
    assert_eq!(slot.peer_inbox().len(), 1, "parked, not filed");
    drop(in_flight);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while slot.peer_inbox().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the parked message was never refused and filed"
        );
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        *unlocked.lock(),
        [true, true, true],
        "the run's own release, then the dispatch's refused offer"
    );
    assert_eq!(slot.envoy_delivery.held_count.load(Ordering::SeqCst), 0);
    assert!(slot.envoy_delivery.held.lock().is_empty());
}

/// `held_count` is what the node-wide bound reads for the parked messages, so it
/// must equal the parked queues after every park, every hand-over and every filing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_count_matches_the_parked_queues_through_park_dispatch_and_file() {
    struct Reserving(
        Arc<PeerLimits>,
        parking_lot::Mutex<Vec<crate::mesh::limits::Reservation>>,
    );

    impl EnvoySink for Reserving {
        fn accept(&self, job: EnvoyJob) -> Result<(), PeerRefusal> {
            let reservation = self
                .0
                .try_reserve(&job.message.source_identity, Instant::now())?;
            self.1.lock().push(reservation);
            Ok(())
        }

        fn answer_closed(&self, closed: ClosedQuestion, _: &str) -> Result<(), ClosedQuestion> {
            Err(closed)
        }

        fn holds(&self, _: &str) -> bool {
            false
        }

        fn interrupt(&self) {}
    }

    fn assert_held_count_exact(slot: &MeshSlot, parked: usize) {
        let _turn = slot.envoy_delivery.held_turn.lock();
        let queued: usize = slot
            .envoy_delivery
            .held
            .lock()
            .values()
            .map(VecDeque::len)
            .sum();
        assert_eq!(
            slot.envoy_delivery.held_count.load(Ordering::SeqCst),
            queued
        );
        assert_eq!(queued, parked);
    }

    async fn wait_for_held_count(slot: &MeshSlot, parked: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while slot.envoy_delivery.held_count.load(Ordering::SeqCst) != parked {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked count never reached {parked}"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    let slot = Arc::new(MeshSlot::default());
    slot.limits().configure(PeerLimitConfig {
        concurrency: 1,
        messages_per_hour: 0,
        ..PeerLimitConfig::default()
    });
    let sink = Arc::new(Reserving(Arc::clone(slot.limits()), Default::default()));
    slot.set_envoy(Arc::clone(&sink) as Arc<dyn EnvoySink>);
    slot.watch_releases();
    let (a, b) = (hex_lower(&[0x3a; 16]), hex_lower(&[0x3b; 16]));
    let stored = |identity: &str, id: String| {
        let mut message = peer_message(PeerKind::Message, &id, None);
        message.source_identity = identity.to_string();
        message.via = PeerVia::StoreAndForward;
        message
    };
    let a_in_flight = slot.limits().try_reserve(&a, Instant::now()).unwrap();
    let b_in_flight = slot.limits().try_reserve(&b, Instant::now()).unwrap();

    for n in 0..3 {
        slot.deliver_peer(stored(&a, format!("count-a-{n}")));
        assert_held_count_exact(&slot, n + 1);
    }
    for n in 0..2 {
        slot.deliver_peer(stored(&b, format!("count-b-{n}")));
        assert_held_count_exact(&slot, 4 + n);
    }

    drop(a_in_flight);
    wait_for_held_count(&slot, 4).await;
    assert_held_count_exact(&slot, 4);
    drop(b_in_flight);
    wait_for_held_count(&slot, 3).await;
    assert_held_count_exact(&slot, 3);
    assert_eq!(
        sink.1.lock().len(),
        2,
        "one of each sender's was handed over"
    );

    slot.file_held(HeldEnd::EnvoyStopping);
    assert_held_count_exact(&slot, 0);
    assert_eq!(
        slot.peer_inbox().len(),
        3,
        "the three still parked were filed"
    );
}

/// An envoy that takes a job only while its sender has a run place free, keeping that
/// place until the test finishes the run, and notes each job it takes with whether the
/// slot's held queue was unlocked as it took it.
struct PlaceKeepingEnvoy {
    slot: Weak<MeshSlot>,
    taken: parking_lot::Mutex<Vec<(String, bool)>>,
    places: parking_lot::Mutex<VecDeque<crate::mesh::limits::Reservation>>,
}

impl PlaceKeepingEnvoy {
    fn attach(slot: &Arc<MeshSlot>) -> Arc<Self> {
        let envoy = Arc::new(Self {
            slot: Arc::downgrade(slot),
            taken: parking_lot::Mutex::default(),
            places: parking_lot::Mutex::default(),
        });
        slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
        envoy
    }

    fn taken_ids(&self) -> Vec<String> {
        self.taken.lock().iter().map(|(id, _)| id.clone()).collect()
    }

    /// Ends the oldest run still holding its place, so the release hook can hand the
    /// sender's next parked message over.
    fn finish_oldest(&self) {
        let place = self.places.lock().pop_front();
        assert!(place.is_some(), "no run holds a place");
        drop(place);
    }

    async fn wait_for_taken(&self, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.taken.lock().len() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "the envoy never took {count} jobs: {:?}",
                self.taken_ids()
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
}

impl EnvoySink for PlaceKeepingEnvoy {
    fn accept(&self, job: EnvoyJob) -> Result<(), PeerRefusal> {
        let slot = self.slot.upgrade().expect("the test holds the slot");
        let place = slot
            .limits()
            .try_reserve(&job.message.source_identity, Instant::now())?;
        let unlocked = slot.held_queue_free_for_tests();
        self.taken.lock().push((job.message.message_id, unlocked));
        self.places.lock().push_back(place);
        Ok(())
    }

    fn answer_closed(&self, closed: ClosedQuestion, _: &str) -> Result<(), ClosedQuestion> {
        Err(closed)
    }

    fn holds(&self, _: &str) -> bool {
        false
    }

    fn interrupt(&self) {}
}

fn stored_from(identity: &str, id: &str) -> PeerMessage {
    let mut message = peer_message(PeerKind::Message, id, None);
    message.source_identity = identity.to_string();
    message.via = PeerVia::StoreAndForward;
    message
}

fn one_run_per_sender(slot: &MeshSlot) {
    slot.limits().configure(PeerLimitConfig {
        concurrency: 1,
        messages_per_hour: 0,
        ..PeerLimitConfig::default()
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_store_and_forward_messages_reach_the_envoy_in_arrival_order() {
    let slot = Arc::new(MeshSlot::default());
    one_run_per_sender(&slot);
    let envoy = PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();
    let identity = hex_lower(&PEER_IDENTITY);
    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();

    for id in ["fifo-0", "fifo-1", "fifo-2"] {
        slot.deliver_peer(stored_from(&identity, id));
    }
    assert!(envoy.taken_ids().is_empty());
    drop(in_flight);
    envoy.wait_for_taken(1).await;
    envoy.finish_oldest();
    envoy.wait_for_taken(2).await;
    envoy.finish_oldest();
    envoy.wait_for_taken(3).await;

    assert_eq!(envoy.taken_ids(), ["fifo-0", "fifo-1", "fifo-2"]);
    assert_eq!(slot.peer_inbox().len(), 0, "nothing was filed");
}

/// A sender's parked messages wait only on that sender's runs: one sender's place
/// coming free hands over its own queue while the other's stays parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_queues_of_two_senders_are_dispatched_independently() {
    let slot = Arc::new(MeshSlot::default());
    one_run_per_sender(&slot);
    let envoy = PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();
    let (a, b) = (hex_lower(&[0x4a; 16]), hex_lower(&[0x4b; 16]));
    let a_in_flight = slot.limits().try_reserve(&a, Instant::now()).unwrap();
    let b_in_flight = slot.limits().try_reserve(&b, Instant::now()).unwrap();

    for n in 0..2 {
        slot.deliver_peer(stored_from(&a, &format!("a-{n}")));
        slot.deliver_peer(stored_from(&b, &format!("b-{n}")));
    }
    drop(b_in_flight);
    envoy.wait_for_taken(1).await;
    envoy.finish_oldest();
    envoy.wait_for_taken(2).await;
    assert_eq!(envoy.taken_ids(), ["b-0", "b-1"], "a's queue stays parked");
    envoy.finish_oldest();

    drop(a_in_flight);
    envoy.wait_for_taken(3).await;
    envoy.finish_oldest();
    envoy.wait_for_taken(4).await;

    assert_eq!(envoy.taken_ids(), ["b-0", "b-1", "a-0", "a-1"]);
    assert_eq!(slot.peer_inbox().len(), 0, "nothing was filed");
}

/// `held` is never locked across an offer, taken or refused: an offer the envoy takes
/// on arrival, over a link or by store-and-forward, finds it free.
#[test]
fn an_offer_taken_on_arrival_runs_with_the_held_queue_unlocked() {
    let slot = Arc::new(MeshSlot::default());
    slot.limits().configure(PeerLimitConfig {
        concurrency: 2,
        messages_per_hour: 0,
        ..PeerLimitConfig::default()
    });
    let envoy = PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();

    slot.deliver_peer(peer_message(PeerKind::Message, "direct-0", None));
    slot.deliver_peer(stored_from(&hex_lower(&PEER_IDENTITY), "stored-0"));

    assert_eq!(
        *envoy.taken.lock(),
        [
            ("direct-0".to_string(), true),
            ("stored-0".to_string(), true)
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parked_offer_taken_on_dispatch_runs_with_the_held_queue_unlocked() {
    let slot = Arc::new(MeshSlot::default());
    one_run_per_sender(&slot);
    let envoy = PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();
    let identity = hex_lower(&PEER_IDENTITY);
    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();

    slot.deliver_peer(stored_from(&identity, "parked-0"));
    assert!(envoy.taken_ids().is_empty());
    drop(in_flight);
    envoy.wait_for_taken(1).await;

    assert_eq!(*envoy.taken.lock(), [("parked-0".to_string(), true)]);
}

/// A parked message moving into the queue keeps its place until it is counted there:
/// the dispatch holds `envoy_admission` from the offer until `held_count` drops, so
/// an admission arriving mid-move waits for it and then finds the bound full, rather
/// than claiming the place the move is still using.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_admission_gate_is_held_across_a_parked_messages_move_into_the_queue() {
    struct BlockingMove {
        limits: Arc<PeerLimits>,
        waiting: AtomicUsize,
        entered: std::sync::mpsc::Sender<()>,
        release: parking_lot::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl EnvoySink for BlockingMove {
        fn accept(&self, job: EnvoyJob) -> Result<(), PeerRefusal> {
            self.limits
                .try_reserve(&job.message.source_identity, Instant::now())
                .map(drop)
        }

        fn accept_parked(&self, _: EnvoyJob) -> Result<(), PeerRefusal> {
            let _ = self.entered.send(());
            let _ = self.release.lock().recv_timeout(Duration::from_secs(10));
            self.waiting.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn waiting(&self) -> usize {
            self.waiting.load(Ordering::SeqCst)
        }

        fn answer_closed(&self, closed: ClosedQuestion, _: &str) -> Result<(), ClosedQuestion> {
            Err(closed)
        }

        fn holds(&self, _: &str) -> bool {
            false
        }

        fn interrupt(&self) {}
    }

    let slot = Arc::new(MeshSlot::default());
    slot.limits().configure(PeerLimitConfig {
        concurrency: 1,
        messages_per_hour: 0,
        ..PeerLimitConfig::default()
    });
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let sink = Arc::new(BlockingMove {
        limits: Arc::clone(slot.limits()),
        waiting: AtomicUsize::new(0),
        entered: entered_tx,
        release: parking_lot::Mutex::new(release_rx),
    });
    slot.set_envoy(Arc::clone(&sink) as Arc<dyn EnvoySink>);
    slot.watch_releases();
    let identity = hex_lower(&PEER_IDENTITY);
    let mut message = peer_message(PeerKind::Message, "gate-held-0", None);
    message.via = PeerVia::StoreAndForward;

    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    slot.deliver_peer(message);
    assert_eq!(
        slot.envoy_delivery.held_count.load(Ordering::SeqCst),
        1,
        "parked"
    );
    sink.waiting.store(ENVOY_QUEUE_MAX - 1, Ordering::SeqCst);
    drop(in_flight);
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the parked message was never offered to the queue");
    assert!(
        slot.envoy_delivery.envoy_admission.try_lock().is_none(),
        "the move into the queue runs without the admission gate"
    );

    let (admitted_tx, admitted_rx) = std::sync::mpsc::channel();
    std::thread::spawn({
        let (slot, sink) = (Arc::clone(&slot), Arc::clone(&sink));
        move || {
            let admitted = slot.admit_to_envoy(|| sink.waiting(), || Ok(()));
            let _ = admitted_tx.send(admitted.map_err(|refusal| refusal.reason));
        }
    });
    release_tx.send(()).unwrap();
    let admitted = admitted_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the admission never returned");
    assert_eq!(admitted, Err(RefusalReason::EnvoyBusy));
    assert_eq!(sink.waiting(), ENVOY_QUEUE_MAX);
    assert_eq!(slot.envoy_delivery.held_count.load(Ordering::SeqCst), 0);
    assert!(slot.envoy_delivery.held.lock().is_empty());
}

/// The store-and-forward path owes a refused sender one typed reply per identity,
/// per reason, per hour; the link path owes none, since its code is the refusal.
/// A refused reply is owed none either, since answering it would answer a reply,
/// and it does not spend the hour's reply: the refused ask after it is still
/// answered. With the mesh off the reply has nowhere to go, and the warning that
/// says so is the one observable attempt.
#[test]
fn a_store_and_forward_refusal_is_answered_once_per_identity_per_reason_per_hour() {
    install_log_collector();
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 1,
        ..PeerLimitConfig::default()
    });
    let (a, a_instance) = (hex_lower(&[0x1a; 16]), hex_lower(&[0x2a; 16]));
    let (b, b_instance) = (hex_lower(&[0x1b; 16]), hex_lower(&[0x2b; 16]));
    let (c, c_instance) = (hex_lower(&[0x1c; 16]), hex_lower(&[0x2c; 16]));
    let admit = |identity: &str, instance: &str, id: &str, in_reply_to: bool, via: PeerVia| {
        PeerSurface::admit_peer_message(
            &slot,
            &PeerAdmission {
                source_identity: identity,
                source_destination: instance,
                message_id: id,
                kind: PeerKind::Message,
                in_reply_to: in_reply_to.then_some("a-question-nobody-here-asked"),
                thread: None,
                disposition: None,
                via,
            },
        )
    };

    assert!(
        admit(
            &a,
            &a_instance,
            "stored-a-0",
            false,
            PeerVia::StoreAndForward
        )
        .is_ok()
    );
    for id in ["stored-a-1", "stored-a-2", "stored-a-3"] {
        assert_eq!(
            admit(&a, &a_instance, id, false, PeerVia::StoreAndForward)
                .unwrap_err()
                .reason,
            RefusalReason::RateLimited
        );
    }
    assert!(admit(&b, &b_instance, "link-b-0", false, PeerVia::Direct).is_ok());
    for id in ["link-b-1", "link-b-2"] {
        assert_eq!(
            admit(&b, &b_instance, id, false, PeerVia::Direct)
                .unwrap_err()
                .reason,
            RefusalReason::RateLimited
        );
    }
    assert!(
        admit(
            &c,
            &c_instance,
            "stored-c-0",
            false,
            PeerVia::StoreAndForward
        )
        .is_ok()
    );
    for (id, in_reply_to) in [("stored-c-1", true), ("stored-c-2", false)] {
        assert_eq!(
            admit(&c, &c_instance, id, in_reply_to, PeerVia::StoreAndForward)
                .unwrap_err()
                .reason,
            RefusalReason::RateLimited
        );
    }

    let warned = warn_snapshot();
    let attempts: Vec<&String> = warned
        .iter()
        .filter(|line| line.starts_with("Mesh refusal of "))
        .filter(|line| line.contains("-a-") || line.contains("-b-") || line.contains("-c-"))
        .collect();
    assert_eq!(
        attempts,
        [
            &format!(
                "Mesh refusal of stored-a-1 to instance {} could not be sent: mesh is off",
                short(&a_instance)
            ),
            &format!(
                "Mesh refusal of stored-c-2 to instance {} could not be sent: mesh is off",
                short(&c_instance)
            ),
        ],
        "{warned:#?}"
    );
    let texts: Vec<String> = idle
        .notes()
        .iter()
        .map(|note| note.text.plain())
        .filter(|text| text.contains("hourly message limit"))
        .collect();
    assert_eq!(
        texts,
        [
            format!(
                "{} / {}: over the hourly message limit; arrived through a mailbox server, the sender is told once an hour; further rate_limited refusals from this session are folded for the hour",
                short(&a),
                short(&a_instance)
            ),
            format!(
                "{} / {}: over the hourly message limit, refused on its connection; further rate_limited refusals from this session are folded for the hour",
                short(&b),
                short(&b_instance)
            ),
            format!(
                "{} / {}: over the hourly message limit; arrived through a mailbox server, the sender is told once an hour; further rate_limited refusals from this session are folded for the hour",
                short(&c),
                short(&c_instance)
            ),
        ]
    );
}

#[test]
fn a_reply_to_our_open_question_is_never_throttled() {
    let slot = MeshSlot::default();
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 1,
        ..PeerLimitConfig::default()
    });
    slot.correlations().open(pending("q-ours")).unwrap();
    let identity = hex_lower(&PEER_IDENTITY);
    let instance = hex_lower(&PEER_INSTANCE);
    let admit_with = |identity: &str,
                      kind: PeerKind,
                      id: &str,
                      in_reply_to: Option<&str>,
                      disposition: Option<Disposition>| {
        PeerSurface::admit_peer_message(
            &slot,
            &PeerAdmission {
                source_identity: identity,
                source_destination: &instance,
                message_id: id,
                kind,
                in_reply_to,
                thread: None,
                disposition,
                via: PeerVia::Direct,
            },
        )
    };
    let admit_kind = |identity: &str, kind: PeerKind, id: &str, in_reply_to: Option<&str>| {
        admit_with(identity, kind, id, in_reply_to, None)
    };
    let admit_as = |identity: &str, id: &str, in_reply_to: Option<&str>| {
        let kind = if in_reply_to.is_some() {
            PeerKind::Reply
        } else {
            PeerKind::Ask
        };
        admit_kind(identity, kind, id, in_reply_to)
    };
    let admit = |id: &str, in_reply_to: Option<&str>| admit_as(&identity, id, in_reply_to);

    assert!(admit("ask-0", None).is_ok());
    assert_eq!(
        admit("ask-1", None).unwrap_err().reason,
        RefusalReason::RateLimited,
        "the identity is past its limit"
    );
    assert_eq!(
        admit_kind(&identity, PeerKind::Ask, "ask-2", Some("q-ours"))
            .unwrap_err()
            .reason,
        RefusalReason::RateLimited,
        "an ask naming our open question is not a reply to it and is counted like any message"
    );
    assert!(
        slot.correlations()
            .accepts_reply_from("q-ours", &identity, Disposition::Answered),
        "the refused ask leaves the question open"
    );
    assert!(
        admit("reply-1", Some("q-ours")).is_ok(),
        "a reply to a question we asked is admitted regardless"
    );
    assert_eq!(
        admit("reply-2", Some("q-not-ours")).unwrap_err().reason,
        RefusalReason::RateLimited,
        "a reply to a question we never asked is counted like any message"
    );
    let other = hex_lower(&[0x77; 16]);
    assert!(admit_as(&other, "other-0", Some("q-ours")).is_ok());
    assert_eq!(
        admit_as(&other, "other-1", Some("q-ours"))
            .unwrap_err()
            .reason,
        RefusalReason::RateLimited,
        "citing our open question from another identity spends that identity's own count"
    );
    let escalated = |id: &str| {
        admit_with(
            &identity,
            PeerKind::Reply,
            id,
            Some("q-ours"),
            Some(Disposition::Escalated),
        )
    };
    assert!(escalated("esc-1").is_ok());
    let mut escalation = peer_message(PeerKind::Reply, "esc-1", Some("q-ours"));
    escalation.disposition = Some(Disposition::Escalated);
    assert!(
        slot.correlations().answer("q-ours", escalation).is_some(),
        "the asked identity's escalation is the one it earns"
    );
    assert_eq!(
        escalated("esc-2").unwrap_err().reason,
        RefusalReason::RateLimited,
        "a second escalation of an escalated question is counted like any message"
    );
    assert!(
        admit("reply-1", Some("q-ours")).is_ok(),
        "the answer to an escalated question is still admitted"
    );
    assert!(
        slot.correlations()
            .answer(
                "q-ours",
                peer_message(PeerKind::Reply, "reply-1", Some("q-ours"))
            )
            .is_some(),
        "the asked identity's reply closes the question"
    );
    assert_eq!(
        admit("reply-3", Some("q-ours")).unwrap_err().reason,
        RefusalReason::RateLimited,
        "once the question is answered a further reply citing it is counted like any message"
    );
}

/// The early return for a reply to our own open question comes first, ahead of every
/// link gate. With an envoy attached, the identity's hourly count spent and one of its
/// runs in flight, its correlated reply is still admitted and not counted; its
/// question is refused for the run in flight (the pre-ack gate runs before the hourly
/// count) and its bulletin for the hourly count alone. Nothing is counted by any
/// refusal.
#[test]
fn a_reply_to_our_open_question_passes_every_link_gate_uncounted() {
    let slot = MeshSlot::default();
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 1,
        ..PeerLimitConfig::default()
    });
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.correlations().open(pending("q-ours")).unwrap();
    let identity = hex_lower(&PEER_IDENTITY);
    let instance = hex_lower(&PEER_INSTANCE);
    let admit = |kind: PeerKind, id: &str, in_reply_to: Option<&str>| {
        PeerSurface::admit_peer_message(
            &slot,
            &PeerAdmission {
                source_identity: &identity,
                source_destination: &instance,
                message_id: id,
                kind,
                in_reply_to,
                thread: None,
                disposition: None,
                via: PeerVia::Direct,
            },
        )
    };
    let messages = || {
        slot.limits()
            .window_of(&identity, Instant::now())
            .unwrap()
            .messages
    };

    assert!(admit(PeerKind::Ask, "ask-0", None).is_ok());
    assert_eq!(messages(), 1, "the hour is spent");
    let _held = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();

    assert!(
        admit(PeerKind::Reply, "reply-1", Some("q-ours")).is_ok(),
        "a reply to our open question passes before any gate"
    );
    assert_eq!(messages(), 1, "and is not counted");
    assert_eq!(
        admit(PeerKind::Ask, "ask-1", None).unwrap_err().reason,
        RefusalReason::PeerConcurrency,
        "an envoy-bound question meets the run in flight before the hourly count"
    );
    assert_eq!(
        admit(PeerKind::Message, "msg-1", None).unwrap_err().reason,
        RefusalReason::PeerConcurrency
    );
    assert_eq!(
        admit(PeerKind::Bulletin, "bulletin-1", None)
            .unwrap_err()
            .reason,
        RefusalReason::RateLimited,
        "a bulletin sees the hourly count alone"
    );
    assert_eq!(
        admit(
            PeerKind::Message,
            "notice-1",
            Some("a-question-of-ours-to-them")
        )
        .unwrap_err()
        .reason,
        RefusalReason::RateLimited,
        "an interim notice sees the hourly count alone"
    );
    assert_eq!(messages(), 1, "no refusal counts");
    assert!(
        envoy.job_ids().is_empty(),
        "admission offers nothing to the envoy"
    );
}

/// The link gate counts the sender's own runs against `peer_max_concurrent`:
/// under a concurrency of two an identity with one run in flight is
/// still admitted, with two it is refused before the ack; a second identity's
/// question is admitted while the first sits at its cap; a message the envoy would
/// not run (a bulletin) passes the gate at the cap. No refusal counts, and the gate
/// itself reserves nothing.
#[test]
fn the_link_gate_admits_up_to_the_configured_concurrency_per_identity() {
    let slot = MeshSlot::default();
    slot.limits().configure(PeerLimitConfig {
        concurrency: 2,
        ..PeerLimitConfig::default()
    });
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let x = hex_lower(&PEER_IDENTITY);
    let z = hex_lower(&[0x5a; 16]);
    let instance = hex_lower(&PEER_INSTANCE);
    let admit = |identity: &str, kind: PeerKind, id: &str| {
        PeerSurface::admit_peer_message(
            &slot,
            &PeerAdmission {
                source_identity: identity,
                source_destination: &instance,
                message_id: id,
                kind,
                in_reply_to: None,
                thread: None,
                disposition: None,
                via: PeerVia::Direct,
            },
        )
    };
    let window = |identity: &str| slot.limits().window_of(identity, Instant::now()).unwrap();

    let first = slot.limits().try_reserve(&x, Instant::now()).unwrap();
    assert!(
        admit(&x, PeerKind::Ask, "x-ask-1").is_ok(),
        "one run in flight under a concurrency of two is admitted"
    );
    assert_eq!(window(&x).messages, 1);
    assert_eq!(
        window(&x).in_flight,
        1,
        "admission reserves nothing; the envoy's accept takes the slot"
    );

    let second = slot.limits().try_reserve(&x, Instant::now()).unwrap();
    let refused = admit(&x, PeerKind::Ask, "x-ask-2").unwrap_err();
    assert_eq!(refused.reason, RefusalReason::PeerConcurrency);
    assert_eq!(refused.retry_after, PEER_RETRY_AFTER_CAPACITY);
    assert_eq!(
        admit(&x, PeerKind::Message, "x-msg-2").unwrap_err().reason,
        RefusalReason::PeerConcurrency
    );
    assert_eq!(window(&x).messages, 1, "a refusal is not counted");

    assert!(
        admit(&z, PeerKind::Ask, "z-ask-1").is_ok(),
        "another identity's question is admitted while x sits at its cap"
    );
    assert_eq!(window(&z).messages, 1);
    assert_eq!(window(&z).in_flight, 0);
    assert!(
        admit(&x, PeerKind::Bulletin, "x-bulletin").is_ok(),
        "a bulletin is not the envoy's and passes the gate at the cap"
    );
    assert_eq!(window(&x).messages, 2);

    drop(second);
    assert!(
        admit(&x, PeerKind::Ask, "x-ask-3").is_ok(),
        "one run ended: back under the cap"
    );
    drop(first);
    assert_eq!(window(&x).in_flight, 0);
    assert!(
        envoy.job_ids().is_empty(),
        "admission offers nothing to the envoy"
    );
}

/// With one envoy-bound message and a run in flight, the gate answers the same
/// whether the body is a `message` or an `ask`, and never for a `reply` or a
/// `bulletin`: the envoy-bound predicate is one and the same for the gate and for
/// delivery, so nothing the gate waves through is later handed to the envoy.
#[test]
fn envoy_bound_is_one_predicate_for_the_gate_and_for_delivery() {
    for (kind, in_reply_to, expected) in [
        (PeerKind::Message, None, true),
        (PeerKind::Ask, None, true),
        (PeerKind::Message, Some("q-1"), false),
        (PeerKind::Ask, Some("q-1"), false),
        (PeerKind::Bulletin, None, false),
        (PeerKind::Reply, None, false),
        (PeerKind::Reply, Some("q-1"), false),
    ] {
        assert_eq!(
            envoy_bound(kind, in_reply_to),
            expected,
            "{kind:?} in_reply_to={in_reply_to:?}"
        );
    }
}

/// `retry_after` is whole seconds, at least 1. A window ceiling whose
/// remainder is under a second still says 1; a whole-second remainder is reported as
/// it is, never rounded past itself.
#[test]
fn a_sub_second_window_remainder_is_told_as_one_second() {
    for reason in [
        RefusalReason::RateLimited,
        RefusalReason::TokenCeiling,
        RefusalReason::CostCeiling,
    ] {
        let name = reason.as_str();
        for (left, expected) in [
            (Duration::from_millis(1), 1),
            (Duration::from_millis(300), 1),
            (Duration::from_millis(999), 1),
            (Duration::from_secs(1), 1),
            (Duration::from_millis(1_001), 2),
            (Duration::from_secs(3_600), 3_600),
        ] {
            let refusal = PeerRefusal {
                reason,
                retry_after: left,
                window: RefusalWindow::Hour,
            };
            let reply = refusal_reply("m-1", None, &refusal).unwrap();
            assert_eq!(
                reply.disposition,
                Some(Disposition::BudgetExhausted),
                "{name}"
            );
            assert_eq!(reply.retry_after, Some(expected), "{name} {left:?}");
            let fields = reply.fields.as_ref().unwrap();
            assert_eq!(fields["refusal"], name);
            assert_eq!(
                fields["retry_after_secs"].as_u64(),
                Some(u64::from(expected)),
                "{name} {left:?}: the advisory key agrees with the top-level hint"
            );
        }
    }
}

#[test]
fn record_envoy_exchange_files_both_sides_with_one_note_and_one_line() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let original = peer_message(PeerKind::Ask, "a-1", None);

    slot.record_envoy_exchange(&original, "  the envoy's\u{1b}[2J answer ", Filing::Model);

    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(envelopes.len(), 2);
    assert_eq!(peer_payload(&envelopes[0]), &original);
    let reply = peer_payload(&envelopes[1]);
    assert_eq!(reply.kind, PeerKind::Reply);
    assert_eq!(reply.in_reply_to.as_deref(), Some("a-1"));
    assert_eq!(reply.content, "the envoy's answer");
    assert_eq!(reply.destination, original.source_destination);
    assert_eq!(reply.via, PeerVia::Direct);
    assert_eq!(reply.message_id.len(), 32, "a fresh simple-form uuid");
    assert_ne!(reply.message_id, original.message_id);
    assert!(reply.timestamp > 1_700_000_000.0);
    assert_eq!(
        (envelopes[1].from.as_str(), envelopes[1].to.as_str()),
        ("", original.source_destination.as_str()),
        "a bare slot has no destination of its own"
    );

    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_message");
    assert_eq!(
        notes[0].id().unwrap(),
        format!("peer:{}", &hex_lower(&PEER_INSTANCE)[..8])
    );
    assert_eq!(notes[0].next_action(), "mesh__check_inbox");

    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "{} / {dest8} asked: words of a-1; envoy replied: the envoy's answer",
            &hex_lower(&PEER_IDENTITY)[..8]
        )
    );
    assert_eq!(pushed[0].source, Source::Message);
    assert_eq!(
        pushed[0].origin,
        NoticeOrigin::Peer(hex_lower(&PEER_IDENTITY)[..8].to_string())
    );
    assert!(pushed[0].model_note.is_none());
}

#[test]
fn record_envoy_exchange_caps_the_line_like_a_summary() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    // Eleven-character words: the half budget's last character falls inside the
    // seventh word, so a cut on the budget alone and a cut on the last word
    // boundary differ.
    let words = |letter: char, count: usize| {
        (0..count)
            .map(|i| format!("{letter}{i:010}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut original = peer_message(PeerKind::Message, "m-1", None);
    original.content = words('q', 30);
    assert_eq!(original.content.chars().count(), 359);
    let half = PEER_LINE_MAX_CHARS / 2;
    assert_eq!(original.content.chars().nth(half), Some('0'));

    slot.record_envoy_exchange(&original, &words('r', 30), Filing::Model);

    let pushed = idle.notes();
    // Six words and their spaces are 71 characters; the seventh would run past the
    // half budget, so each side keeps exactly those six and the pointer comes once.
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "{} / {} said: {}...; envoy replied: {}... (full text: .mesh messaging inbox)",
            &hex_lower(&PEER_IDENTITY)[..8],
            &hex_lower(&PEER_INSTANCE)[..8],
            words('q', 6),
            words('r', 6)
        )
    );
    assert_eq!(words('q', 6).chars().count(), 71);
    assert!(words('q', 7).chars().count() > half);
    assert_eq!(
        pushed[0]
            .text
            .plain()
            .matches(".mesh messaging inbox")
            .count(),
        1
    );
    assert_eq!(
        Notification::new(Source::Message, pushed[0].text.clone())
            .render()
            .render_full_lines(CommandPrefix::Dot),
        [format!(
            "[mesh:message] {} / {} said: {}; envoy replied: {}",
            &hex_lower(&PEER_IDENTITY)[..8],
            &hex_lower(&PEER_INSTANCE)[..8],
            words('q', 30),
            words('r', 30)
        )]
    );
}

#[test]
fn record_envoy_exchange_points_at_the_inbox_when_only_one_half_was_cut() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let original = peer_message(PeerKind::Ask, "a-1", None);

    slot.record_envoy_exchange(&original, &"r".repeat(300), Filing::Model);

    let pushed = idle.notes();
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "{} / {} asked: words of a-1; envoy replied: {}... (full text: .mesh messaging inbox)",
            &hex_lower(&PEER_IDENTITY)[..8],
            &hex_lower(&PEER_INSTANCE)[..8],
            "r".repeat(PEER_LINE_MAX_CHARS / 2)
        )
    );
}

/// With the mesh off a reply the bare slot mints has an empty `source_destination`,
/// and is this node's own all the same, since the slot filed it; the original it
/// answers is not, and neither is a message with an empty source that reached the
/// inbox without passing through a producer.
#[test]
fn is_from_self_marks_what_the_bare_slot_files_and_nothing_delivered_raw() {
    let slot = MeshSlot::default();
    let original = peer_message(PeerKind::Ask, "a-1", None);

    slot.record_envoy_exchange(&original, "the envoy's answer", Filing::Model);
    let mut raw = peer_message(PeerKind::Message, "m-1", None);
    raw.source_destination = String::new();
    slot.peer_inbox().deliver(raw.clone());

    let (envelopes, _) = slot.peer_inbox().drain();
    let reply = peer_payload(&envelopes[1]);
    assert_eq!(reply.source_destination, "");
    assert!(slot.is_from_self(reply), "{reply:?}");
    assert!(!slot.is_from_self(&original), "{original:?}");
    assert_eq!(peer_payload(&envelopes[2]), &raw);
    assert!(!slot.is_from_self(&raw), "{raw:?}");
}

/// A parked message filed when the envoy stops is the peer's, like any message the
/// envoy refused; only the reply the slot mints for an exchange is marked as its own.
#[test]
fn is_from_self_leaves_a_parked_message_filed_by_a_stopping_envoy_unmarked() {
    let slot = Arc::new(MeshSlot::default());
    one_run_per_sender(&slot);
    PlaceKeepingEnvoy::attach(&slot);
    slot.watch_releases();
    let identity = hex_lower(&PEER_IDENTITY);
    let in_flight = slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    slot.deliver_peer(stored_from(&identity, "m-parked"));
    assert_eq!(slot.peer_inbox().len(), 0, "parked, not filed");

    slot.clear_envoy();
    drop(in_flight);
    slot.record_envoy_exchange(
        &peer_message(PeerKind::Ask, "a-1", None),
        "answer",
        Filing::Model,
    );

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 3, "{envelopes:?}");
    let parked = peer_payload(&envelopes[0]);
    assert_eq!(parked.message_id, "m-parked");
    assert!(!slot.is_from_self(parked), "{parked:?}");
    let reply = peer_payload(&envelopes[2]);
    assert_eq!(reply.in_reply_to.as_deref(), Some("a-1"));
    assert!(slot.is_from_self(reply), "{reply:?}");
}

/// A peer that answers one of our replies could echo its id back under its own
/// source; the mark is on the pair, so that message is the peer's.
#[test]
fn is_from_self_rejects_a_peer_echoing_one_of_our_reply_ids() {
    let slot = MeshSlot::default();
    slot.record_envoy_exchange(
        &peer_message(PeerKind::Ask, "a-1", None),
        "answer",
        Filing::Model,
    );
    let (envelopes, _) = slot.peer_inbox().drain();
    let reply = peer_payload(&envelopes[1]);
    assert!(slot.is_from_self(reply), "{reply:?}");

    let echo = peer_message(PeerKind::Reply, &reply.message_id, None);

    assert_eq!(echo.message_id, reply.message_id);
    assert!(!slot.is_from_self(&echo), "{echo:?}");
}

/// The mark set is bounded at `OWN_ENTRY_MARKS`, oldest forgotten first; by then the
/// marked entry has left the inbox, which holds fewer.
#[test]
fn is_from_self_forgets_the_oldest_marks_past_the_bound() {
    let slot = MeshSlot::default();
    let mut replies = Vec::new();
    for n in 0..OWN_ENTRY_MARKS + 3 {
        slot.record_envoy_exchange(
            &peer_message(PeerKind::Ask, &format!("a-{n}"), None),
            "x",
            Filing::Model,
        );
        let (envelopes, _) = slot.peer_inbox().drain();
        replies.push(peer_payload(&envelopes[1]).clone());
    }

    for reply in &replies[..3] {
        assert!(!slot.is_from_self(reply), "{reply:?}");
    }
    for reply in &replies[3..] {
        assert!(slot.is_from_self(reply), "{reply:?}");
    }
}

/// Filed without a drain in between, the same count of exchanges overruns the mark
/// bound while the inbox keeps only its newest `PEER_INBOX_CAPACITY` envelopes, so
/// every reply still in the inbox is one whose mark survived: a forgotten mark
/// belongs to an entry the inbox has already pushed out.
#[test]
fn is_from_self_still_marks_every_own_entry_the_inbox_kept_past_the_bound() {
    let slot = MeshSlot::default();
    for n in 0..OWN_ENTRY_MARKS + 3 {
        slot.record_envoy_exchange(
            &peer_message(PeerKind::Ask, &format!("a-{n}"), None),
            "x",
            Filing::Model,
        );
    }

    let (envelopes, dropped) = slot.peer_inbox().drain();

    assert_eq!(envelopes.len(), PEER_INBOX_CAPACITY);
    assert_eq!(dropped, 2 * (OWN_ENTRY_MARKS + 3) - PEER_INBOX_CAPACITY);
    for (at, envelope) in envelopes.iter().enumerate() {
        let message = peer_payload(envelope);
        if at % 2 == 1 {
            assert_eq!(message.kind, PeerKind::Reply, "{message:?}");
            assert!(slot.is_from_self(message), "{message:?}");
        } else {
            assert_eq!(message.kind, PeerKind::Ask, "{message:?}");
            assert!(!slot.is_from_self(message), "{message:?}");
        }
    }
}

/// Both producers of this node's own inbox entries, the envoy's reply and the
/// human's `.mesh envoy answer`, mint the reply from the running instance's destination,
/// and mark it as they file it; the original they answer stays a peer's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_from_self_marks_the_replies_both_producers_mint_on_a_started_slot() {
    let started = started_runtime("node-from-self").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let original = peer_message(PeerKind::Ask, "a-1", None);

    slot.record_envoy_exchange(&original, "the envoy's answer", Filing::Model);
    slot.record_human_reply(
        &inbound_record("a-2"),
        "yes, merge it",
        HumanReply::Answered,
        Closer::Owner,
    );

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 3, "{envelopes:?}");
    let filed_original = peer_payload(&envelopes[0]);
    assert_eq!(filed_original, &original);
    assert!(!slot.is_from_self(filed_original));
    let own = runtime.current_destination_hash();
    for (envelope, answered) in [(&envelopes[1], "a-1"), (&envelopes[2], "a-2")] {
        let reply = peer_payload(envelope);
        assert_eq!(reply.in_reply_to.as_deref(), Some(answered));
        assert_eq!(reply.source_destination, own, "{reply:?}");
        assert_eq!(reply.destination, hex_lower(&PEER_INSTANCE));
        assert!(slot.is_from_self(reply), "{reply:?}");
    }

    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// `stop` takes the runtime but not the inbox, so what this node filed while it ran
/// must still read as its own once the mesh is off.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_from_self_survives_a_stop_for_entries_filed_while_running() {
    let started = started_runtime("node-from-self-stopped").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let original = peer_message(PeerKind::Ask, "a-1", None);
    slot.record_envoy_exchange(&original, "the envoy's answer", Filing::Model);

    assert!(slot.stop().await.unwrap());

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 2, "{envelopes:?}");
    assert!(!slot.is_from_self(peer_payload(&envelopes[0])));
    let reply = peer_payload(&envelopes[1]);
    assert!(slot.is_from_self(reply), "{reply:?}");
    started.relay_handle.abort();
}

/// A re-key moves the node to a fresh destination; replies minted under the old one
/// and under the new one are both this node's, while a message that arrives from the
/// old destination afterwards, as the resumed original would send it, is a peer's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_from_self_keeps_entries_filed_before_a_rekey() {
    let started = started_runtime("node-from-self-rekey").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.record_envoy_exchange(
        &peer_message(PeerKind::Ask, "a-1", None),
        "before",
        Filing::Model,
    );
    let old_hash = runtime.current_destination_hash();

    slot.rekey(ForkRekey {
        original_instance_id: Some(runtime.current_instance_id()),
        fork_instance_id: fresh_instance_id(),
    })
    .await
    .unwrap();
    slot.record_envoy_exchange(
        &peer_message(PeerKind::Ask, "a-2", None),
        "after",
        Filing::Model,
    );

    let new_hash = runtime.current_destination_hash();
    assert_ne!(new_hash, old_hash);
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 4, "{envelopes:?}");
    let before = peer_payload(&envelopes[1]);
    let after = peer_payload(&envelopes[3]);
    assert_eq!(before.source_destination, old_hash);
    assert_eq!(after.source_destination, new_hash);
    assert!(slot.is_from_self(before), "{before:?}");
    assert!(slot.is_from_self(after), "{after:?}");
    assert!(!slot.is_from_self(peer_payload(&envelopes[0])));

    let resumed = PeerMessage::fixture()
        .with_source_identity(hex_lower(&PEER_IDENTITY))
        .with_source_destination(old_hash.clone())
        .with_destination(new_hash.clone())
        .with_content("from the original, now a peer")
        .with_timestamp(unix_now())
        .with_message_id(uuid::Uuid::new_v4().simple().to_string());
    slot.deliver_peer(resumed.clone());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 1, "{envelopes:?}");
    assert_eq!(peer_payload(&envelopes[0]).source_destination, old_hash);
    assert!(!slot.is_from_self(&resumed), "{resumed:?}");
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
fn record_envoy_fallback_words_the_one_idle_line_with_the_reason() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    slot.record_envoy_fallback(
        peer_message(PeerKind::Message, "m-1", None),
        "envoy timed out",
        Filing::Model,
    );

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["m-1"]);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_message");
    assert_eq!(notes[0].next_action(), "mesh__check_inbox");
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("envoy timed out; cdcdcdcd / {dest8} says: words of m-1 is in the inbox")
    );
}

#[test]
fn record_envoy_fallback_names_the_inbox_once_when_the_words_were_cut() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let mut original = peer_message(PeerKind::Message, "m-1", None);
    original.content = "q".repeat(300);

    slot.record_envoy_fallback(original, "envoy timed out", Filing::Model);

    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "envoy timed out; cdcdcdcd / {dest8} says: {}... is in the inbox (full text: .mesh messaging inbox)",
            "q".repeat(PEER_LINE_MAX_CHARS)
        )
    );
    assert_eq!(
        pushed[0]
            .text
            .plain()
            .matches(".mesh messaging inbox")
            .count(),
        1
    );
}

/// Filed owner-only, a fallback reaches the person at the keyboard as a model fallback
/// would, the same line and the same inbox entry, while the model reads nothing and
/// gets no note.
#[test]
fn record_envoy_fallback_filed_owner_only_reaches_the_human_and_not_the_model() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    slot.record_envoy_fallback(
        peer_message(PeerKind::Message, "m-1", None),
        "envoy timed out",
        Filing::OwnerOnly,
    );

    let (model_reads, model_dropped) = slot.peer_inbox().read_for_model();
    assert!(model_reads.is_empty(), "{model_reads:?}");
    assert_eq!(model_dropped, 0);
    assert!(slot.take_model_notes().is_empty());
    let (human_reads, _) = slot.peer_inbox().read_for_human();
    let human_ids: Vec<&str> = human_reads
        .iter()
        .map(|entry| peer_payload(&entry.envelope).message_id.as_str())
        .collect();
    assert_eq!(human_ids, ["m-1"]);
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("envoy timed out; cdcdcdcd / {dest8} says: words of m-1 is in the inbox")
    );
}

/// Filed owner-only, an exchange lands in the human's inbox in order, original first,
/// with its one line, while the model reads neither side and gets no note.
#[test]
fn record_envoy_exchange_filed_owner_only_reaches_the_human_and_not_the_model() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let original = peer_message(PeerKind::Ask, "a-1", None);

    slot.record_envoy_exchange(&original, "the envoy's answer", Filing::OwnerOnly);

    let (model_reads, _) = slot.peer_inbox().read_for_model();
    assert!(model_reads.is_empty(), "{model_reads:?}");
    assert!(slot.take_model_notes().is_empty());
    let (human_reads, _) = slot.peer_inbox().read_for_human();
    assert_eq!(human_reads.len(), 2);
    assert_eq!(peer_payload(&human_reads[0].envelope), &original);
    let reply = peer_payload(&human_reads[1].envelope);
    assert_eq!(reply.in_reply_to.as_deref(), Some("a-1"));
    assert!(slot.is_from_self(reply), "{reply:?}");
    assert_eq!(idle.notes().len(), 1);
}

#[test]
fn record_envoy_escalated_files_the_original_for_the_human_alone_with_no_model_note() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    slot.record_envoy_escalated(peer_message(PeerKind::Ask, "a-1", None));

    let (model_reads, model_dropped) = slot.peer_inbox().read_for_model();
    assert!(model_reads.is_empty(), "{model_reads:?}");
    assert_eq!(model_dropped, 0);
    assert!(slot.take_model_notes().is_empty());
    assert_eq!(slot.peer_inbox().human_view().unread_by_model, 0);
    let (human_reads, _) = slot.peer_inbox().read_for_human();
    assert_eq!(human_reads.len(), 1);
    assert!(human_reads[0].new);
    assert_eq!(
        peer_payload(&human_reads[0].envelope),
        &peer_message(PeerKind::Ask, "a-1", None)
    );
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("envoy escalated to the human; cdcdcdcd / {dest8} asks: words of a-1")
    );
}

#[test]
fn record_envoy_escalated_names_the_inbox_once_when_the_words_were_cut() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let mut original = peer_message(PeerKind::Ask, "a-1", None);
    original.content = "q".repeat(300);

    slot.record_envoy_escalated(original);

    let pushed = idle.notes();
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!(
            "envoy escalated to the human; cdcdcdcd / {dest8} asks: {}... (full text: .mesh messaging inbox)",
            "q".repeat(PEER_LINE_MAX_CHARS)
        )
    );
    assert_eq!(
        pushed[0]
            .text
            .plain()
            .matches(".mesh messaging inbox")
            .count(),
        1
    );
}

/// The TUI installs no idle driver, so the escalation line goes straight to the
/// notifier and must arrive there still marked as one. The envoy's own question
/// line carries the mark, so the later escalated record only repeats it and is
/// marked log-only.
#[test]
fn only_the_escalation_line_reaches_a_driverless_sink_marked() {
    let slot = MeshSlot::default();
    let sink = Arc::new(RecordingSink::default());
    slot.set_notifier(Arc::clone(&sink) as Arc<dyn NotificationSink>);

    slot.push_idle_escalation(
        IdleNotify {
            source: Source::Message,
            origin: NoticeOrigin::Peer("abababab".to_string()),
            text: NoticeText::from("Priya asks: share it?"),
            model_note: None,
            progress: false,
        },
        Some(
            NoticeText::default()
                .frame(".mesh envoy answer ")
                .peer("a-1")
                .frame(" \"\""),
        ),
    );
    slot.record_envoy_escalated(peer_message(PeerKind::Ask, "a-1", None));
    slot.push_idle(IdleNotify {
        source: Source::Message,
        origin: NoticeOrigin::Peer("cdcdcdcd".to_string()),
        text: NoticeText::from("an ordinary message"),
        model_note: None,
        progress: false,
    });

    let received = sink.received();
    assert_eq!(received.len(), 3);
    assert_eq!(received[0].source(), Source::Message);
    assert!(received[0].is_escalation());
    assert!(!received[0].is_log_only());
    assert_eq!(
        received[0].next_step(CommandPrefix::Slash).as_deref(),
        Some("/mesh envoy answer a-1 \"\"")
    );
    assert!(!received[1].is_escalation());
    assert!(received[1].is_log_only());
    assert_eq!(received[1].next_step(CommandPrefix::Slash), None);
    assert!(!received[2].is_escalation());
    assert!(!received[2].is_log_only());
}

fn inbound_record(id: &str) -> InboundRecord {
    InboundRecord {
        version: INBOUND_RECORD_VERSION,
        id: id.to_string(),
        peer_destination: hex_lower(&PEER_INSTANCE),
        peer_identity: hex_lower(&PEER_IDENTITY),
        thread: id.to_string(),
        question: format!("words of {id}"),
        envoy_question: String::new(),
        received_at: Rfc3339::at(SystemTime::now()),
        kind: InboundKind::Question,
        paths: Vec::new(),
        reason: String::new(),
        session_thread: String::new(),
        class: EscalationClass::Unclassified,
        steer: None,
    }
}

/// A bare slot with an inbound store, as `install` would leave it.
fn slot_with_inbound(tmp: &TempDir) -> MeshSlot {
    let slot = MeshSlot::default();
    *slot.inbound.lock() = Some(Arc::new(InboundStore::new(&tmp.path, "inst")));
    slot
}

#[tokio::test]
async fn answer_inbound_refuses_an_unknown_id_and_a_slot_with_no_store() {
    let bare = MeshSlot::default();
    let err = bare.answer_inbound("a-1", "yes").await.unwrap_err();
    assert!(
        err.to_string()
            .contains("Mesh is off; turn it on with `.mesh on` before answering a-1"),
        "{err}"
    );

    let tmp = TempDir::new("slot-answer-unknown");
    let slot = slot_with_inbound(&tmp);
    slot.inbound_store()
        .unwrap()
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let err = slot.answer_inbound("a-2", "yes").await.unwrap_err();
    assert_eq!(err.to_string(), already_closed("a-2").to_string());
    assert!(slot.inbound_store().unwrap().get("a-1").unwrap().is_some());
}

mod answer_refusal_quoting_tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::mesh::notify::{MeshVerbError, command_error_text};

    /// The refusals an answer to a question a peer filed under the id `.vault` meets:
    /// no store, an id that names an access request, a closed id, and a filed
    /// question with no node to send the answer. Each comes with its dot sentence.
    async fn refusals() -> Vec<(anyhow::Error, String)> {
        let off = MeshSlot::default().answer_inbound(".vault", "yes").await;
        let tmp = TempDir::new("slot-answer-quoting");
        let slot = slot_with_inbound(&tmp);
        let store = slot.inbound_store().unwrap();
        store
            .upsert(inbound_record(".vault"), SystemTime::now())
            .unwrap();
        store
            .upsert(
                InboundRecord {
                    kind: InboundKind::Access,
                    paths: vec!["src/x.rs".into()],
                    question: String::new(),
                    ..inbound_record(".session")
                },
                SystemTime::now(),
            )
            .unwrap();
        let peer = short(&hex_lower(&PEER_INSTANCE)).to_string();
        vec![
            (
                off.unwrap_err(),
                "Mesh is off; turn it on with `.mesh on` before answering .vault".to_string(),
            ),
            (
                slot.answer_inbound(".session", "yes").await.unwrap_err(),
                "`.session` is an access request, not a question; decide it with `.mesh files grant .session` or `.mesh files refuse .session`".to_string(),
            ),
            (
                slot.answer_inbound(".info", "yes").await.unwrap_err(),
                "`.info` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open.".to_string(),
            ),
            (
                slot.answer_inbound(".vault", "yes").await.unwrap_err(),
                format!("Mesh is off, so the answer to .vault cannot be sent to {peer}"),
            ),
        ]
    }

    #[tokio::test]
    async fn under_dot_each_answer_refusal_reads_as_it_did() {
        for (err, dot) in refusals().await {
            assert_eq!(err.to_string(), dot);
            assert_eq!(
                command_error_text(&MeshVerbError::wrap(err), CommandPrefix::Dot),
                format!("Error: {dot}")
            );
        }
    }

    #[tokio::test]
    async fn under_slash_each_answer_refusal_keeps_the_id_and_slashes_its_hints() {
        let peer = short(&hex_lower(&PEER_INSTANCE)).to_string();
        let slashed = [
            "Mesh is off; turn it on with `/mesh on` before answering .vault".to_string(),
            "`.session` is an access request, not a question; decide it with `/mesh files grant .session` or `/mesh files refuse .session`".to_string(),
            "`.info` was already closed by another process, so nothing more was done. /mesh envoy questions and /mesh files requests show what is still open.".to_string(),
            format!("Mesh is off, so the answer to .vault cannot be sent to {peer}"),
        ];
        for ((err, _), slash) in refusals().await.into_iter().zip(slashed) {
            assert_eq!(
                command_error_text(&MeshVerbError::wrap(err), CommandPrefix::Slash),
                format!("Error: {slash}")
            );
        }
    }
}

#[tokio::test]
async fn answer_inbound_refuses_an_access_request_and_leaves_it_filed() {
    let tmp = TempDir::new("slot-answer-access");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                kind: InboundKind::Access,
                paths: vec!["src/x.rs".into()],
                question: String::new(),
                ..inbound_record("acc-1")
            },
            SystemTime::now(),
        )
        .unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    let err = slot.answer_inbound("acc-1", "yes").await.unwrap_err();

    assert!(
        err.to_string().contains(
            "`acc-1` is an access request, not a question; decide it with `.mesh files grant acc-1` or `.mesh files refuse acc-1`"
        ),
        "{err}"
    );
    assert!(
        envoy.answers.lock().is_empty(),
        "an access request is never handed to a run as an answer"
    );
    assert!(store.get("acc-1").unwrap().is_some());
    assert!(slot.correlations().list().is_empty());
}

/// The question is closed before a live run is offered the answer, so the run holds
/// the only right to reply; dropped unsent, that close files the question again.
#[tokio::test]
async fn answer_inbound_closes_the_question_and_hands_the_close_to_a_live_run() {
    let tmp = TempDir::new("slot-answer-live");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    envoy.keep_closes.store(true, Ordering::SeqCst);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    slot.answer_inbound("a-1", "yes, go ahead").await.unwrap();

    assert_eq!(
        *envoy.answers.lock(),
        [("a-1".to_string(), "yes, go ahead".to_string())]
    );
    assert!(
        store.get("a-1").unwrap().is_none(),
        "the question leaves the store when the run takes its close"
    );
    assert_eq!(envoy.taken.lock().len(), 1);
    assert!(
        slot.correlations().list().is_empty(),
        "a peer's question is never one of ours"
    );
    envoy.taken.lock().clear();
    assert!(
        store.get("a-1").unwrap().is_some(),
        "a close dropped without a reply files the question again"
    );
}

#[tokio::test]
async fn answer_inbound_with_file_is_refused_while_a_live_run_holds_the_question() {
    let tmp = TempDir::new("slot-answer-file-held");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    *envoy.held.lock() = Some("a-1".to_string());
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    let part = RawPart::File {
        name: "docs/notes.md".to_string(),
        size: 1,
        sha256: [0; 32],
        bytes: Some(b"x".to_vec()),
        reference: None,
    };

    let err = slot
        .answer_inbound_with_file("a-1", "see this", part.clone())
        .await
        .unwrap_err();

    assert_eq!(
        err.to_string(),
        "`a-1` is being answered by the envoy right now, so no file can go with an answer yet; answer without `--attach`, or wait for its hold to lapse, then .mesh envoy answer a-1 --attach <path>."
    );
    assert!(
        envoy.answers.lock().is_empty(),
        "the hold is only looked at, never offered the file"
    );
    assert!(store.get("a-1").unwrap().is_some());

    envoy.held.lock().take();
    let err = slot
        .answer_inbound_with_file("a-1", "see this", part)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Mesh is off"),
        "once the hold lapses the answer goes the no-run way: {err}"
    );
}

#[tokio::test]
async fn answer_inbound_with_no_live_run_and_the_mesh_off_keeps_the_question() {
    let tmp = TempDir::new("slot-answer-off");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    let err = slot.answer_inbound("a-1", "yes").await.unwrap_err();

    assert!(err.to_string().contains("Mesh is off"), "{err}");
    assert_eq!(
        envoy.answers.lock().len(),
        1,
        "the live run was asked first"
    );
    assert!(
        store.get("a-1").unwrap().is_some(),
        "an answer that went nowhere leaves the question open"
    );
}

/// Two answers racing for one question: exactly one wins the close and reaches the
/// run, and the other is told which closer took it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_answers_racing_for_one_question_close_it_once() {
    let tmp = TempDir::new("slot-answer-race");
    let slot = Arc::new(slot_with_inbound(&tmp));
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    envoy.keep_closes.store(true, Ordering::SeqCst);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    let answer = |text: &'static str, by: Closer| {
        let slot = Arc::clone(&slot);
        tokio::spawn(async move { slot.answer_inbound_as("a-1", text, by).await })
    };
    let owner = answer("from the owner", Closer::Owner);
    let model = answer("from the model", Closer::Model);
    let (owner, model) = (owner.await.unwrap(), model.await.unwrap());

    let winner = match (owner, model) {
        (Ok(()), Err(CloseError::AlreadyClosed { by })) => {
            assert_eq!(by, Some(Closer::Owner));
            "from the owner"
        }
        (Err(CloseError::AlreadyClosed { by }), Ok(())) => {
            assert_eq!(by, Some(Closer::Model));
            "from the model"
        }
        other => panic!("one answer must win and the other lose: {other:?}"),
    };
    assert_eq!(
        *envoy.answers.lock(),
        [("a-1".to_string(), winner.to_string())]
    );
    assert_eq!(envoy.taken.lock().len(), 1);
    assert!(store.get("a-1").unwrap().is_none());
}

/// A close lost to another closer in this process names the winner to the loser; one
/// lost to the same closer, or with no close remembered here, keeps the wording of a
/// close made by another process.
#[tokio::test]
async fn a_lost_close_names_who_answered_first() {
    let tmp = TempDir::new("slot-answer-lost-close");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    for id in ["by-owner", "by-model"] {
        store.upsert(inbound_record(id), SystemTime::now()).unwrap();
    }
    let envoy = RecordingEnvoy::new(true, true);
    envoy.keep_closes.store(true, Ordering::SeqCst);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    slot.answer_inbound("by-owner", "yes").await.unwrap();
    let model_lost = slot
        .answer_inbound_as("by-owner", "no", Closer::Model)
        .await
        .unwrap_err()
        .into_error("by-owner", Closer::Model);
    assert!(model_lost.downcast_ref::<AlreadyClosed>().is_some());
    assert_eq!(
        model_lost.to_string(),
        "`by-owner` was already answered by your user, so nothing more was sent."
    );
    let owner_again = slot.answer_inbound("by-owner", "yes").await.unwrap_err();
    assert_eq!(
        owner_again.to_string(),
        already_closed("by-owner").to_string()
    );

    slot.answer_inbound_as("by-model", "no", Closer::Model)
        .await
        .unwrap();
    let owner_lost = slot.answer_inbound("by-model", "yes").await.unwrap_err();
    assert!(owner_lost.downcast_ref::<AlreadyClosed>().is_some());
    assert_eq!(
        owner_lost.to_string(),
        "`by-model` was already answered by your model, so nothing more was sent."
    );
    let dismissed = slot.dismiss_inbound("by-model", true).await.unwrap_err();
    assert_eq!(dismissed.to_string(), owner_lost.to_string());

    let elsewhere = slot
        .answer_inbound_as("never-filed", "yes", Closer::Model)
        .await
        .unwrap_err();
    assert!(
        matches!(elsewhere, CloseError::AlreadyClosed { by: None }),
        "{elsewhere:?}"
    );
}

/// A close taken again after the question was filed anew supersedes the first, so a
/// reply held under the first can tell it would be a second one.
#[test]
fn a_later_close_of_a_refiled_question_supersedes_the_first() {
    let tmp = TempDir::new("slot-close-superseded");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();

    let first = slot.close_inbound("a-1", Closer::Owner).unwrap();
    assert!(!first.superseded());
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let second = slot.close_inbound("a-1", Closer::Owner).unwrap();
    assert!(first.superseded());
    assert!(!second.superseded());
    first.settle();
    second.settle();
    assert!(store.get("a-1").unwrap().is_none());
}

/// A superseded token dropped unsettled files nothing: the later close owns the
/// question, and its reply may already be on the way to the peer.
#[test]
fn dropping_a_superseded_close_leaves_the_question_closed() {
    let tmp = TempDir::new("slot-close-superseded-drop");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();

    let first = slot.close_inbound("a-1", Closer::Owner).unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let second = slot.close_inbound("a-1", Closer::Model).unwrap();
    second.settle();
    drop(first);

    assert!(store.get("a-1").unwrap().is_none());
    let err = slot.close_inbound("a-1", Closer::Owner).unwrap_err();
    assert!(
        matches!(
            err,
            CloseError::AlreadyClosed {
                by: Some(Closer::Model)
            }
        ),
        "{err:?}"
    );
}

/// An answer whose send fails puts the question back and forgets who closed it: it is
/// listed again, and the next answer takes it as if the first had never been tried.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_inbound_puts_the_question_back_when_the_send_fails() {
    let started = started_runtime("node-answer-send-fails").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let store = slot.inbound_store().unwrap();
    let record = inbound_record("a-1");
    store.upsert(record.clone(), SystemTime::now()).unwrap();

    let err = slot.answer_inbound("a-1", "yes").await.unwrap_err();

    assert!(err.downcast_ref::<AlreadyClosed>().is_none(), "{err}");
    assert_eq!(store.list(SystemTime::now()).unwrap(), [record]);
    assert!(slot.peer_inbox().drain().0.is_empty(), "nothing is filed");
    let envoy = RecordingEnvoy::new(true, true);
    envoy.keep_closes.store(true, Ordering::SeqCst);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.answer_inbound_as("a-1", "yes", Closer::Model)
        .await
        .unwrap();
    assert_eq!(envoy.taken.lock().len(), 1);
    assert!(store.get("a-1").unwrap().is_none());
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_inbound_sends_the_reply_to_the_peer_when_no_run_holds_it() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-answer-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-answer-inbound", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                peer_destination: to.clone(),
                peer_identity: stub.identity_hex(),
                ..inbound_record("a-1")
            },
            SystemTime::now(),
        )
        .unwrap();

    slot.answer_inbound("a-1", "the human says yes")
        .await
        .unwrap();

    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].kind, PeerKind::Reply);
    assert_eq!(seen[0].content, "the human says yes");
    assert_eq!(seen[0].in_reply_to.as_deref(), Some("a-1"));
    assert!(store.get("a-1").unwrap().is_none());
    let (model_reads, _) = slot.peer_inbox().read_for_model();
    assert!(model_reads.is_empty(), "{model_reads:?}");
    let (human_reads, _) = slot.peer_inbox().read_for_human();
    assert_eq!(human_reads.len(), 1);
    let recorded = peer_payload(&human_reads[0].envelope);
    assert_eq!(recorded.kind, PeerKind::Reply);
    assert_eq!(recorded.in_reply_to.as_deref(), Some("a-1"));
    assert_eq!(
        recorded.source_destination,
        runtime.current_destination_hash()
    );
    assert!(slot.take_model_notes().is_empty());
    assert!(slot.stop().await.unwrap());
    assert!(
        slot.inbound_store().is_none(),
        "stopping lets go of the store"
    );
    stub.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_inbound_sends_a_refused_reply_and_removes_the_record() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-dismiss-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-dismiss-inbound", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    store
        .upsert(
            InboundRecord {
                peer_destination: to.clone(),
                peer_identity: stub.identity_hex(),
                thread: "t-root".to_string(),
                ..inbound_record("a-1")
            },
            SystemTime::now(),
        )
        .unwrap();

    slot.dismiss_inbound("a-1", false).await.unwrap();

    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].kind, PeerKind::Reply);
    assert_eq!(seen[0].in_reply_to.as_deref(), Some("a-1"));
    assert_eq!(seen[0].disposition, Some(Disposition::Refused));
    assert_eq!(seen[0].retry_after, None);
    assert_eq!(seen[0].content, HUMAN_DECLINED);
    assert_eq!(seen[0].thread.as_deref(), Some("t-root"));
    assert!(store.get("a-1").unwrap().is_none());
    assert!(slot.correlations().list().is_empty());
    let (model_reads, _) = slot.peer_inbox().read_for_model();
    assert!(model_reads.is_empty(), "{model_reads:?}");
    let (human_reads, _) = slot.peer_inbox().read_for_human();
    assert_eq!(human_reads.len(), 1);
    let recorded = peer_payload(&human_reads[0].envelope);
    assert_eq!(recorded.in_reply_to.as_deref(), Some("a-1"));
    assert_eq!(recorded.content, HUMAN_DECLINED);
    assert_eq!(
        recorded.disposition,
        Some(Disposition::Refused),
        "the inbox copy is filed as the refusal it was"
    );
    assert!(
        slot.is_from_self(recorded),
        "the filed copy reads as this node's own, like an answer"
    );
    let who = slot.who(&stub.identity_hex(), &to);
    assert!(slot.take_model_notes().is_empty());
    let idle_lines: Vec<String> = idle.texts();
    assert_eq!(
        idle_lines,
        [format!("you declined the question from {who}")]
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

#[tokio::test]
async fn dismiss_inbound_silent_removes_without_a_wire_message() {
    let tmp = TempDir::new("slot-dismiss-silent");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    store
        .upsert(inbound_record("a-2"), SystemTime::now())
        .unwrap();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    // No runtime is installed, so any send would have been refused as "Mesh is off".
    slot.dismiss_inbound("a-1", true).await.unwrap();

    assert!(store.get("a-1").unwrap().is_none());
    assert!(
        store.get("a-2").unwrap().is_some(),
        "only the named one goes"
    );
    assert!(slot.peer_inbox().drain().0.is_empty(), "nothing is filed");
    assert!(idle.notes().is_empty(), "nothing is announced");
    assert!(slot.take_model_notes().is_empty());

    let err = slot.dismiss_inbound("a-1", true).await.unwrap_err();
    assert!(
        err.downcast_ref::<AlreadyClosed>().is_some(),
        "a second dismissal finds the question gone: {err}"
    );
    assert_eq!(err.to_string(), already_closed("a-1").to_string());
}

#[tokio::test]
async fn dismiss_inbound_refuses_an_access_request_and_leaves_it_filed() {
    let tmp = TempDir::new("slot-dismiss-access");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                kind: InboundKind::Access,
                paths: vec!["src/x.rs".into()],
                question: String::new(),
                ..inbound_record("acc-1")
            },
            SystemTime::now(),
        )
        .unwrap();

    for silent in [false, true] {
        let err = slot.dismiss_inbound("acc-1", silent).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "`acc-1` is an access request, not a question; decide it with `.mesh files grant acc-1` or `.mesh files refuse acc-1`"
        );
    }
    assert!(store.get("acc-1").unwrap().is_some());

    let bare = MeshSlot::default();
    let err = bare.dismiss_inbound("acc-1", false).await.unwrap_err();
    assert!(err.to_string().contains("Mesh is off"), "{err}");
}

/// A run holding the question keeps it from being dismissed: its own reply would
/// follow the refusal once the hold lapsed.
#[tokio::test]
async fn dismiss_inbound_waits_for_a_live_run_to_let_go() {
    let tmp = TempDir::new("slot-dismiss-held");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    store
        .upsert(inbound_record("a-1"), SystemTime::now())
        .unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    *envoy.held.lock() = Some("a-1".to_string());
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);

    let err = slot.dismiss_inbound("a-1", true).await.unwrap_err();

    assert_eq!(
        err.to_string(),
        "`a-1` is being answered by the envoy right now; wait for its hold to lapse, then .mesh envoy dismiss a-1."
    );
    assert!(store.get("a-1").unwrap().is_some());
    assert!(
        envoy.answers.lock().is_empty(),
        "a dismissal is never handed to the run as an answer"
    );
}

/// The peer is unheard, so the send is refused at the trust check before any
/// network; the question is put back and the error names the retry and the silent
/// form.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_inbound_keeps_the_record_when_the_send_fails() {
    let started = started_runtime("node-dismiss-send-fails").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let store = slot.inbound_store().unwrap();
    let record = inbound_record("a-1");
    store.upsert(record.clone(), SystemTime::now()).unwrap();

    let err = slot.dismiss_inbound("a-1", false).await.unwrap_err();

    let text = err.to_string();
    let dest8 = &record.peer_destination[..8];
    let id8 = &record.peer_identity[..8];
    assert!(
        text.starts_with(&format!(
            "Could not tell {id8} / {dest8} that you declined ("
        )),
        "{text}"
    );
    assert!(
        text.ends_with(
            "); a-1 stays pending. Retry, or remove it without a message with .mesh envoy dismiss a-1 --silent."
        ),
        "{text}"
    );
    assert!(text.contains(&record.peer_destination), "{text}");
    assert_eq!(store.get("a-1").unwrap(), Some(record));
    assert!(slot.peer_inbox().drain().0.is_empty(), "nothing is filed");
    assert!(slot.take_model_notes().is_empty());
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
const STEER_PROBES: [&str; 3] = ["title-probe", "content-probe", "answer-probe"];

#[cfg(unix)]
fn probed_steer(identity: &str, destination: &str, id: &str) -> InboundRecord {
    let mut record = InboundRecord {
        received_at: Rfc3339::at(SystemTime::now()),
        ..InboundRecord::steer_fixture(identity, destination, id)
    };
    let proposal = &mut record.steer.as_mut().unwrap().proposal;
    proposal.title = Some(STEER_PROBES[0].to_string());
    proposal.content = STEER_PROBES[1].to_string();
    record
}

#[cfg(unix)]
fn assert_no_steer_text(fired: &[(HookEvent, Vec<(&'static str, String)>)]) {
    for (event, envs) in fired {
        for (key, value) in envs {
            for probe in STEER_PROBES.iter().chain([&HUMAN_DECLINED]) {
                assert!(!value.contains(probe), "{event:?} {key}={value}");
            }
        }
    }
}

/// The owner's answer and the owner's decline each settle a steer through
/// `send_human_reply` and fire `mesh.steer.answered` once, closed by `user`; a
/// second settle of the same steer finds it closed and fires nothing more.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_s_sent_answer_or_decline_fires_steer_answered_once() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-steer-answered-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-steer-answered", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    let sink = RecordingHookSink::attach(&slot.hooks());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let identity = stub.identity_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            probed_steer(&identity, &to, "s-answered"),
            SystemTime::now(),
        )
        .unwrap();
    store
        .upsert(
            probed_steer(&identity, &to, "s-declined"),
            SystemTime::now(),
        )
        .unwrap();
    sink.drain();

    slot.answer_inbound("s-answered", STEER_PROBES[2])
        .await
        .unwrap();
    slot.dismiss_inbound("s-declined", false).await.unwrap();

    let fired = sink.drain();
    let answered = fires_of(&fired, HookEvent::MeshSteerAnswered);
    assert_eq!(answered.len(), 2, "{fired:?}");
    for (envs, id) in answered.into_iter().zip(["s-answered", "s-declined"]) {
        assert_eq!(env_value(envs, "COYOTE_MESH_CLOSER"), Some("user"));
        assert_eq!(
            env_value(envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(identity.as_str())
        );
        assert_eq!(
            env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(to.as_str())
        );
        assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_ID"), Some(id));
    }
    assert_no_steer_text(&fired);
    assert_eq!(stub.seen().len(), 2);

    let err = slot
        .answer_inbound("s-answered", STEER_PROBES[2])
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<AlreadyClosed>().is_some(), "{err}");
    let err = slot.dismiss_inbound("s-declined", false).await.unwrap_err();
    assert!(err.downcast_ref::<AlreadyClosed>().is_some(), "{err}");

    let fired = sink.drain();
    assert!(
        fires_of(&fired, HookEvent::MeshSteerAnswered).is_empty(),
        "{fired:?}"
    );
    assert_eq!(stub.seen().len(), 2, "nothing more reaches the peer");
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// An owner's answer or decline to a steer that cannot reach the peer puts the
/// steer back and fires no `mesh.steer.answered`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_s_unsent_answer_or_decline_fires_no_steer_answered() {
    let started = started_runtime("node-steer-unsent").await;
    let slot = Arc::new(MeshSlot::default());
    let sink = RecordingHookSink::attach(&slot.hooks());
    slot.install(started.runtime.clone()).unwrap();
    let store = slot.inbound_store().unwrap();
    let stranger = inbound_record("unused");
    let record = probed_steer(
        &stranger.peer_identity,
        &stranger.peer_destination,
        "s-stranded",
    );
    store.upsert(record.clone(), SystemTime::now()).unwrap();
    sink.drain();

    slot.answer_inbound("s-stranded", STEER_PROBES[2])
        .await
        .unwrap_err();
    slot.dismiss_inbound("s-stranded", false).await.unwrap_err();

    let fired = sink.drain();
    assert!(
        fires_of(&fired, HookEvent::MeshSteerAnswered).is_empty(),
        "{fired:?}"
    );
    assert_no_steer_text(&fired);
    assert_eq!(
        store.get("s-stranded").unwrap(),
        Some(record),
        "the steer is put back"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A dismissal reports through the hooks exactly as an answer does: one
/// `mesh.message.sent` for the refused reply (kind `reply`, the id the peer
/// received), no event of its own, and nothing when the `--silent` form removes
/// the record without a send. A dismissal whose reply
/// cannot go out fires the same `mesh.message.failed` an answer would, naming the
/// peer and the class, never the refusal text.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_fires_the_answer_paths_hooks_and_the_silent_form_fires_none() {
    use crate::mesh::trust::TrustOptions;
    let stub = PeerStub::listen("node-dismiss-hooks-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-dismiss-hooks", stub.port()).await;
    let runtime = started.runtime.clone();
    let sink = RecordingHookSink::attach(runtime.hooks());
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    let from_stub = |id: &str| InboundRecord {
        peer_destination: to.clone(),
        peer_identity: stub.identity_hex(),
        ..inbound_record(id)
    };
    store.upsert(from_stub("told"), SystemTime::now()).unwrap();
    store.upsert(from_stub("quiet"), SystemTime::now()).unwrap();
    // A third question from a peer this node has never heard of: the reply has
    // nowhere to go.
    let stranger = inbound_record("stranded");
    store.upsert(stranger.clone(), SystemTime::now()).unwrap();
    sink.drain();

    slot.dismiss_inbound("told", false).await.unwrap();

    let fired = sink.drain();
    let sent = fires_of(&fired, HookEvent::MeshMessageSent);
    assert_eq!(sent.len(), 1, "{fired:?}");
    assert!(
        fires_of(&fired, HookEvent::MeshMessageFailed).is_empty(),
        "{fired:?}"
    );
    assert_eq!(fired.len(), 1, "no event of its own: {fired:?}");
    let envs = sent[0];
    assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_KIND"), Some("reply"));
    assert_eq!(
        env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(to.as_str())
    );
    let on_the_wire = stub.seen();
    assert_eq!(on_the_wire.len(), 1, "{on_the_wire:?}");
    assert_eq!(
        env_value(envs, "COYOTE_MESH_MESSAGE_ID"),
        Some(on_the_wire[0].id.as_str()),
        "the hook names the reply the stub received"
    );
    for (key, value) in envs {
        assert!(
            !value.contains(HUMAN_DECLINED),
            "{key}={value} carries the refusal text"
        );
    }

    slot.dismiss_inbound("quiet", true).await.unwrap();

    assert!(sink.drain().is_empty(), "the silent form fires nothing");
    assert_eq!(stub.seen().len(), 1, "and sends nothing");
    assert!(store.get("quiet").unwrap().is_none());

    let err = slot.dismiss_inbound("stranded", false).await.unwrap_err();

    assert!(err.to_string().starts_with("Could not tell "), "{err:#}");
    let fired = sink.drain();
    let failed = fires_of(&fired, HookEvent::MeshMessageFailed);
    assert_eq!(failed.len(), 1, "{fired:?}");
    assert!(
        fires_of(&fired, HookEvent::MeshMessageSent).is_empty(),
        "{fired:?}"
    );
    let envs = failed[0];
    assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_KIND"), Some("reply"));
    assert_eq!(
        env_value(envs, "COYOTE_MESH_ERROR_CLASS"),
        Some("not_trusted")
    );
    assert_eq!(
        env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(stranger.peer_destination.as_str())
    );
    for (key, value) in envs {
        assert!(
            !value.contains(HUMAN_DECLINED),
            "{key}={value} carries the refusal text"
        );
    }
    assert_eq!(store.get("stranded").unwrap(), Some(stranger));
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// Two nodes on one relay: A asks B, B escalates and the human dismisses, so A's
/// question closes with the refused reply in its inbox and B keeps nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismissing_an_escalated_question_closes_the_askers_pending() {
    use crate::mesh::test_support::wait_for_peer;
    use crate::mesh::trust::TrustOptions;

    let relay = TransportRelay::start().await;
    let a = started_runtime_on("node-dismiss-pair-a", relay.port).await;
    let b = started_runtime_on("node-dismiss-pair-b", relay.port).await;
    let to_a = a.runtime.current_destination_hash();
    let to_b = b.runtime.current_destination_hash();
    wait_for_peer(&a.runtime, &to_b).await;
    wait_for_peer(&b.runtime, &to_a).await;
    let slot_a = Arc::new(MeshSlot::default());
    slot_a.install(a.runtime.clone()).unwrap();
    let slot_b = Arc::new(MeshSlot::default());
    slot_b.install(b.runtime.clone()).unwrap();
    let now = SystemTime::now();
    a.runtime
        .trust()
        .trust_destination(slot_a.as_ref(), &to_b, TrustOptions::default(), now)
        .unwrap();
    b.runtime
        .trust()
        .trust_destination(slot_b.as_ref(), &to_a, TrustOptions::default(), now)
        .unwrap();

    let ask = OutboundPeer::new(PeerKind::Ask, "may I archive it?", None, None, None).unwrap();
    slot_a
        .correlations()
        .open(PendingRecord {
            id: ask.id.clone(),
            peer_destination: to_b.clone(),
            peer_identity: b.runtime.fingerprint().to_string(),
            thread: ask.id.clone(),
            question: "may I archive it?".to_string(),
            ..pending("unused")
        })
        .unwrap();
    a.runtime.send_peer(&to_b, &ask).await.unwrap();
    slot_b
        .inbound_store()
        .unwrap()
        .upsert(
            InboundRecord {
                id: ask.id.clone(),
                peer_destination: to_a.clone(),
                peer_identity: a.runtime.fingerprint().to_string(),
                thread: ask.id.clone(),
                question: "may I archive it?".to_string(),
                ..inbound_record("unused")
            },
            now,
        )
        .unwrap();

    slot_b.dismiss_inbound(&ask.id, false).await.unwrap();

    wait_until("A's question to close", || {
        !slot_a.correlations().is_open(&ask.id)
    })
    .await;
    let reply = slot_a
        .correlations()
        .take_answer(&ask.id)
        .expect("the refusal is the answer");
    assert_eq!(reply.disposition(), Disposition::Refused);
    assert_eq!(reply.content, HUMAN_DECLINED);
    assert_eq!(reply.thread.as_deref(), Some(ask.id.as_str()));
    assert!(slot_a.correlations().get(&ask.id).is_none());
    let (envelopes, _) = slot_a.peer_inbox().drain();
    let refused = envelopes
        .iter()
        .map(peer_payload)
        .find(|message| message.in_reply_to.as_deref() == Some(ask.id.as_str()))
        .unwrap_or_else(|| panic!("A's inbox holds the refused reply: {envelopes:?}"));
    assert_eq!(refused.kind, PeerKind::Reply);
    assert_eq!(refused.disposition(), Disposition::Refused);
    assert!(
        slot_b
            .inbound_store()
            .unwrap()
            .get(&ask.id)
            .unwrap()
            .is_none(),
        "B's record is gone"
    );
    assert!(slot_a.stop().await.unwrap());
    assert!(slot_b.stop().await.unwrap());
    relay.stop().await;
}

/// An answer sent once the run has ended joins the thread the envoy remembers, as
/// its own turn after the line the run left behind; one for a thread the store does
/// not hold writes nothing: an answer with no question before it is no conversation.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_joins_the_remembered_thread_and_never_starts_one() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-late-answer-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on_with("node-late-answer-memory", stub.port(), |c| {
        c.envoy_memory.enabled = true;
    })
    .await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let identity = stub.identity_hex();
    let memory = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let now = SystemTime::now();
    memory
        .save(&identity, &to, "a-1", peer_turns(), now)
        .unwrap();
    let other_instance = hex_lower(&[0x6e; 16]);
    memory
        .save(&identity, &other_instance, "a-1", peer_turns(), now)
        .unwrap();
    let store = slot.inbound_store().unwrap();
    for id in ["a-1", "a-2"] {
        store
            .upsert(
                InboundRecord {
                    peer_destination: to.clone(),
                    peer_identity: identity.clone(),
                    ..inbound_record(id)
                },
                now,
            )
            .unwrap();
    }

    slot.answer_inbound("a-1", "the owner says yes")
        .await
        .unwrap();
    slot.answer_inbound("a-2", "and no to that").await.unwrap();

    let turns = memory
        .load(&identity, &to, "a-1", now)
        .unwrap()
        .expect("the thread stays remembered")
        .turns;
    assert_eq!(turns.len(), 3, "{turns:?}");
    assert_eq!(turns[2].role, EnvoyRole::Assistant);
    assert_eq!(turns[2].text, "the owner says yes");
    assert_eq!(
        memory
            .load(&identity, &other_instance, "a-1", now)
            .unwrap()
            .expect("the other instance's thread stays")
            .turns,
        peer_turns(),
        "the answer joins the asking instance's thread only"
    );
    assert!(memory.load(&identity, &to, "a-2", now).unwrap().is_none());
    assert!(
        !memory
            .dir()
            .join(format!(
                "{}.yaml",
                session_key(&identity, &to, "a-2").unwrap()
            ))
            .exists(),
        "an answer alone starts no conversation"
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// Serves `/message` on a stub in the recorder's place: refuses every message
/// while `refusing` is set, acknowledges them as the recorder would once cleared.
#[cfg(unix)]
struct RefusingUntilCleared {
    refusing: AtomicBool,
    acknowledged: std::sync::atomic::AtomicUsize,
}

#[cfg(unix)]
#[async_trait]
impl Handler for RefusingUntilCleared {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        if self.refusing.load(Ordering::SeqCst) {
            return Reply::Code(RefusalCode::Throttled);
        }
        match crate::mesh::message::from_request_body(&request.body) {
            Ok(body) => {
                self.acknowledged.fetch_add(1, Ordering::SeqCst);
                Reply::Value(crate::mesh::message::received_reply(&body.id))
            }
            Err(_) => Reply::Code(RefusalCode::InvalidData),
        }
    }
}

/// The owner's late answer is remembered only once the peer heard it. A send the peer
/// refuses puts the question back and leaves the thread as the ended run left it,
/// nothing of the unheard words in it; the retry that lands, with other words, is the
/// one turn the thread gains, and no second copy of it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_the_peer_refused_is_not_remembered_until_the_retry_that_lands() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-late-answer-retry-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let peer = Arc::new(RefusingUntilCleared {
        refusing: AtomicBool::new(true),
        acknowledged: std::sync::atomic::AtomicUsize::new(0),
    });
    stub.serve(MESSAGE_PATH, Arc::clone(&peer) as Arc<dyn Handler>);
    let started = started_runtime_on_with("node-late-answer-retry-memory", stub.port(), |c| {
        c.envoy_memory.enabled = true;
    })
    .await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let identity = stub.identity_hex();
    let memory = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let now = SystemTime::now();
    memory
        .save(&identity, &to, "a-1", peer_turns(), now)
        .unwrap();
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                peer_destination: to.clone(),
                peer_identity: identity.clone(),
                ..inbound_record("a-1")
            },
            now,
        )
        .unwrap();
    let held = || {
        memory
            .load(&identity, &to, "a-1", now)
            .unwrap()
            .unwrap()
            .turns
    };

    let err = slot
        .answer_inbound("a-1", "yes, go ahead")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("refused it: it is already answering a message from you"),
        "{err}"
    );
    assert!(
        store.get("a-1").unwrap().is_some(),
        "the question is put back"
    );
    assert_eq!(held(), peer_turns(), "an unheard answer is not remembered");

    peer.refusing.store(false, Ordering::SeqCst);
    slot.answer_inbound("a-1", "on second thought: not yet")
        .await
        .unwrap();
    assert_eq!(peer.acknowledged.load(Ordering::SeqCst), 1);
    assert!(
        store.get("a-1").unwrap().is_none(),
        "the answer settles the question"
    );
    let turns = held();
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().role, EnvoyRole::Assistant);
    assert_eq!(turns.last().unwrap().text, "on second thought: not yet");
    assert!(
        !turns.iter().any(|turn| turn.text == "yes, go ahead"),
        "the refused words never joined the thread: {turns:?}"
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// The owner's late answer to a thread the memory has let go, past `ttl_hours` since
/// it was last written, still reaches the peer and settles the question, and revives
/// nothing: the expired record goes rather than being written to, no record of the
/// answer alone takes its place, and a live thread of the same sender answered right
/// after is the one that gains the turn.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_to_an_expired_thread_is_sent_and_revives_nothing() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen(
        "node-late-answer-expired-stub",
        TcpServer::DEFAULT_CLIENT_MTU,
    )
    .await;
    let started = started_runtime_on_with("node-late-answer-expired-memory", stub.port(), |c| {
        c.envoy_memory.enabled = true;
        c.envoy_memory.ttl_hours = 1;
    })
    .await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let identity = stub.identity_hex();
    let memory = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let now = SystemTime::now();
    let two_hours_ago = now - Duration::from_secs(2 * 3_600);
    // The live thread first: a save sweeps the other expired threads of the store.
    memory
        .save(&identity, &to, "a-2", peer_turns(), now)
        .unwrap();
    memory
        .save(&identity, &to, "a-1", peer_turns(), two_hours_ago)
        .unwrap();
    let expired = memory.dir().join(format!(
        "{}.yaml",
        session_key(&identity, &to, "a-1").unwrap()
    ));
    assert!(
        expired.exists(),
        "the expired thread is on disk before the answer"
    );
    let store = slot.inbound_store().unwrap();
    for id in ["a-1", "a-2"] {
        store
            .upsert(
                InboundRecord {
                    peer_destination: to.clone(),
                    peer_identity: identity.clone(),
                    ..inbound_record(id)
                },
                now,
            )
            .unwrap();
    }

    slot.answer_inbound("a-1", "the owner says yes")
        .await
        .unwrap();
    assert!(
        store.get("a-1").unwrap().is_none(),
        "the answer went out and settled the question"
    );
    assert_eq!(
        memory.load(&identity, &to, "a-1", now).unwrap(),
        None,
        "an expired thread is not revived by the answer"
    );
    assert!(
        !expired.exists(),
        "the expired record goes rather than being written to"
    );

    slot.answer_inbound("a-2", "and no to that").await.unwrap();
    let turns = memory
        .load(&identity, &to, "a-2", now)
        .unwrap()
        .expect("the live thread stays remembered")
        .turns;
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().role, EnvoyRole::Assistant);
    assert_eq!(turns.last().unwrap().text, "and no to that");
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_inbound_with_file_sends_without_the_envoy_and_removes_the_record() {
    use sha2::{Digest as _, Sha256};

    let stub = PeerStub::listen("node-answer-file-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-answer-file", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let envoy = RecordingEnvoy::new(true, true);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    store
        .upsert(
            InboundRecord {
                peer_destination: to.clone(),
                peer_identity: stub.identity_hex(),
                ..inbound_record("a-1")
            },
            SystemTime::now(),
        )
        .unwrap();
    let bytes = b"# notes\n".to_vec();
    let part = RawPart::File {
        name: "docs/notes.md".to_string(),
        size: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
        bytes: Some(bytes),
        reference: None,
    };

    let outcome = slot
        .answer_inbound_with_file("a-1", "see this", part.clone())
        .await
        .unwrap();

    assert_eq!(outcome.via, PeerVia::Direct);
    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].kind, PeerKind::Reply);
    assert_eq!(seen[0].id, outcome.id);
    assert_eq!(seen[0].content, "see this");
    assert_eq!(seen[0].in_reply_to.as_deref(), Some("a-1"));
    assert_eq!(seen[0].thread.as_deref(), Some("a-1"));
    assert_eq!(seen[0].disposition, Some(Disposition::Answered));
    assert_eq!(seen[0].parts, [part]);
    assert!(
        envoy.answers.lock().is_empty(),
        "the live run holding the question is never offered an answer that carries a file"
    );
    assert!(store.get("a-1").unwrap().is_none());
    assert!(runtime.serving().grants().list().unwrap().is_empty());
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// Serves `/message` on a stub in the recorder's place and refuses every message.
#[cfg(unix)]
struct Throttling;

#[cfg(unix)]
#[async_trait]
impl Handler for Throttling {
    async fn handle(&self, _request: AdmittedRequest) -> Reply {
        Reply::Code(RefusalCode::Throttled)
    }
}

/// The answer takes the question out of the store before it sends, as a decision
/// does: a question another process already took is not sent again, and one whose
/// send the peer refuses goes back as pending, with nothing filed for the leader.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_human_answer_takes_the_question_before_it_sends_and_puts_it_back_when_the_send_fails() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-answer-take-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    stub.serve(MESSAGE_PATH, Arc::new(Throttling) as Arc<dyn Handler>);
    let started = started_runtime_on("node-answer-take", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    let record = InboundRecord {
        peer_destination: to.clone(),
        peer_identity: stub.identity_hex(),
        ..inbound_record("a-1")
    };

    let err = close_question(
        &store,
        record.clone(),
        Closer::Owner,
        &SharedCloseLog::default(),
    )
    .unwrap_err()
    .into_error("a-1", Closer::Owner);

    assert_eq!(
        err.to_string(),
        "`a-1` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open."
    );
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());

    store.upsert(record, SystemTime::now()).unwrap();
    let err = slot.answer_inbound("a-1", "yes").await.unwrap_err();

    let err = err.to_string();
    assert!(
        err.contains("refused it: it is already answering a message from you"),
        "{err}"
    );
    assert!(!err.contains("another process"), "{err}");
    assert!(
        store.get("a-1").unwrap().is_some(),
        "a send the peer refused leaves the question pending"
    );
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(slot.take_model_notes().is_empty(), "nothing was answered");
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// The answer path mirrors the decision path, exercised with a reference part (the
/// one form that writes a grant): a question another process already took is refused
/// with the one sentence and no one-off grant is lent for the reference, since the
/// take comes before the lend; a reference answer whose send the peer refuses lends
/// and then takes the grant back, puts the question back, and files nothing for the
/// leader.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reference_answer_on_a_taken_question_lends_nothing_and_a_refused_one_takes_it_back() {
    use crate::mesh::trust::TrustOptions;
    use sha2::{Digest as _, Sha256};

    let stub = PeerStub::listen("node-answer-ref-take-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    stub.serve(MESSAGE_PATH, Arc::new(Throttling) as Arc<dyn Handler>);
    let started = started_runtime_on("node-answer-ref-take", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let store = slot.inbound_store().unwrap();
    let record = InboundRecord {
        peer_destination: to.clone(),
        peer_identity: stub.identity_hex(),
        ..inbound_record("q-1")
    };
    let bytes = vec![0x5A; 4096];
    let part = RawPart::File {
        name: "big.bin".to_string(),
        size: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
        bytes: None,
        reference: Some("big.bin".to_string()),
    };

    // Taken by another process: the close is lost, so nothing is lent or sent.
    let err = close_question(
        &store,
        record.clone(),
        Closer::Owner,
        &SharedCloseLog::default(),
    )
    .unwrap_err()
    .into_error("q-1", Closer::Owner);

    assert_eq!(
        err.to_string(),
        "`q-1` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open."
    );
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(
        runtime.serving().grants().list().unwrap().is_empty(),
        "no grant is lent for an answer that was never sent"
    );

    // Pending again, but the peer refuses the message: the lend is taken back and
    // the question is put back.
    store.upsert(record, SystemTime::now()).unwrap();
    let err = slot
        .answer_inbound_with_file("q-1", "see this", part)
        .await
        .unwrap_err();

    let err = err.to_string();
    assert!(
        err.contains("refused it: it is already answering a message from you"),
        "{err}"
    );
    assert!(!err.contains("another process"), "{err}");
    assert!(!err.contains("could not be taken back"), "{err}");
    assert!(store.get("q-1").unwrap().is_some(), "put back as pending");
    assert!(
        runtime.serving().grants().list().unwrap().is_empty(),
        "the grant lent for the refused send is revoked: {:?}",
        runtime.serving().grants().list().unwrap()
    );
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(slot.take_model_notes().is_empty(), "nothing was answered");
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_and_forward_refusal_reply_inherits_the_refused_message_thread() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-refusal-thread-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-refusal-thread", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.limits().configure(PeerLimitConfig {
        messages_per_hour: 1,
        ..PeerLimitConfig::default()
    });
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let identity = stub.identity_hex();
    let admit = |id: &str, thread: Option<&str>| {
        PeerSurface::admit_peer_message(
            slot.as_ref(),
            &PeerAdmission {
                source_identity: &identity,
                source_destination: &to,
                message_id: id,
                kind: PeerKind::Message,
                in_reply_to: None,
                thread,
                disposition: None,
                via: PeerVia::StoreAndForward,
            },
        )
    };

    assert!(admit("stored-0", Some("t-9")).is_ok());
    assert_eq!(
        admit("stored-1", Some("t-9")).unwrap_err().reason,
        RefusalReason::RateLimited
    );

    wait_until("the stub to receive the refusal", || {
        !stub.seen().is_empty()
    })
    .await;
    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].kind, PeerKind::Reply);
    assert_eq!(seen[0].in_reply_to.as_deref(), Some("stored-1"));
    assert_eq!(seen[0].thread.as_deref(), Some("t-9"));
    assert_eq!(seen[0].disposition, Some(Disposition::BudgetExhausted));
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// A store-and-forward sender left without a slot, because every identity the limits
/// track has a run in flight, is told `budget_exhausted` for every body it sends, not
/// once an hour: nothing can remember it was told.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slotless_store_and_forward_sender_is_told_budget_exhausted_for_every_body() {
    use crate::mesh::limits::PEER_LIMITS_MAX_IDENTITIES;
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-slotless-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-slotless", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let identity = stub.identity_hex();
    let _held: Vec<_> = (0..PEER_LIMITS_MAX_IDENTITIES)
        .map(|n| {
            slot.limits()
                .try_reserve(&format!("busy-{n}"), Instant::now())
                .unwrap()
        })
        .collect();
    assert_eq!(slot.limits().window_of(&identity, Instant::now()), None);
    let ids = ["stored-0", "stored-1", "stored-2"];

    // One body at a time: three refusal replies spawned at once race for the same
    // link and the last can take a link timeout to land.
    for (n, id) in ids.into_iter().enumerate() {
        let refusal = PeerSurface::admit_peer_message(
            slot.as_ref(),
            &PeerAdmission {
                source_identity: &identity,
                source_destination: &to,
                message_id: id,
                kind: PeerKind::Message,
                in_reply_to: None,
                thread: None,
                disposition: None,
                via: PeerVia::StoreAndForward,
            },
        )
        .unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::PeerConcurrency, "{id}");
        wait_until("the stub to receive the refusal", || stub.seen().len() > n).await;
    }

    let seen = stub.seen();
    assert_eq!(seen.len(), ids.len(), "{seen:?}");
    for (reply, id) in seen.iter().zip(ids) {
        assert_eq!(reply.kind, PeerKind::Reply, "{id}");
        assert_eq!(reply.in_reply_to.as_deref(), Some(id));
        assert_eq!(
            reply.disposition,
            Some(Disposition::BudgetExhausted),
            "{id}"
        );
    }
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// The owner's answer and an envoy's are filed for the person at the keyboard alone:
/// the human's inbox holds the reply and the line is raised, while the model reads
/// nothing and gets no note.
#[test]
fn record_human_reply_files_an_owner_or_envoy_answer_owner_only_with_no_note() {
    for by in [Closer::Owner, Closer::Envoy] {
        let slot = MeshSlot::default();
        let idle = RecordingIdleSink::new(true);
        slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

        slot.record_human_reply(
            &inbound_record("a-1"),
            "yes, merge it",
            HumanReply::Answered,
            by,
        );

        let (model_reads, model_dropped) = slot.peer_inbox().read_for_model();
        assert!(model_reads.is_empty(), "{by:?}: {model_reads:?}");
        assert_eq!(model_dropped, 0, "{by:?}");
        assert!(slot.take_model_notes().is_empty(), "{by:?}");
        let (human_reads, _) = slot.peer_inbox().read_for_human();
        assert_eq!(human_reads.len(), 1, "{by:?}");
        let reply = peer_payload(&human_reads[0].envelope);
        assert_eq!(reply.kind, PeerKind::Reply);
        assert_eq!(reply.in_reply_to.as_deref(), Some("a-1"));
        assert_eq!(reply.content, "yes, merge it");
        assert_eq!(reply.destination, hex_lower(&PEER_INSTANCE));
        assert!(slot.is_from_self(reply), "{by:?}: {reply:?}");
        let pushed = idle.notes();
        assert_eq!(pushed.len(), 1, "{by:?}");
        let record = inbound_record("a-1");
        let who = slot.who(&record.peer_identity, &record.peer_destination);
        assert_eq!(
            pushed[0].text.plain(),
            format!("you answered {who}: yes, merge it"),
            "{by:?}"
        );
    }
}

/// The model's answer to a steer is filed for the model, so it reads what the peer
/// heard; its line says the model answered and it gets no note.
#[test]
fn record_human_reply_words_a_model_answer_as_the_models_with_no_note() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    slot.record_human_reply(
        &inbound_record("a-1"),
        "yes, merge it",
        HumanReply::Answered,
        Closer::Model,
    );

    let (model_reads, _) = slot.peer_inbox().read_for_model();
    assert_eq!(model_reads.len(), 1, "{model_reads:?}");
    assert_eq!(peer_payload(&model_reads[0]).content, "yes, merge it");
    assert!(slot.take_model_notes().is_empty());
    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    let record = inbound_record("a-1");
    let who = slot.who(&record.peer_identity, &record.peer_destination);
    assert_eq!(
        pushed[0].text.plain(),
        format!("your model answered {who}: yes, merge it")
    );
}

#[test]
fn record_human_reply_cuts_a_long_answer_and_points_at_the_inbox() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let answer = (0..60)
        .map(|i| format!("w{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(answer.chars().count(), 299);

    slot.record_human_reply(
        &inbound_record("a-1"),
        &answer,
        HumanReply::Answered,
        Closer::Owner,
    );

    let pushed = idle.notes();
    let kept = (0..32)
        .map(|i| format!("w{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(kept.chars().count(), PEER_LINE_MAX_CHARS - 1);
    let record = inbound_record("a-1");
    let who = slot.who(&record.peer_identity, &record.peer_destination);
    assert_eq!(
        pushed[0].text.plain(),
        format!("you answered {who}: {kept}... (full text: .mesh messaging inbox)")
    );
    assert_eq!(
        Notification::new(Source::Message, pushed[0].text.clone())
            .render()
            .render_full_lines(CommandPrefix::Dot),
        [format!("[mesh:message] you answered {who}: {answer}")]
    );
}

#[test]
fn a_reply_that_answers_nothing_lands_in_the_inbox_as_a_message_keeping_in_reply_to() {
    install_log_collector();
    let slot = MeshSlot::default();

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-unknown")));

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Message);
    assert_eq!(delivered.in_reply_to.as_deref(), Some("q-unknown"));
    assert_eq!(delivered.message_id, "r-1");
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_message");
    let id8 = &hex_lower(&PEER_IDENTITY)[..8];
    assert_logged(
        &debug_snapshot(),
        &format!(
            "Mesh reply r-1 from {id8} answers no open question of ours; delivering it as a message"
        ),
    );
}

#[test]
fn a_reply_answering_no_open_question_inherits_no_thread_from_the_questions_that_are_open() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            thread: "t-root".to_string(),
            ..pending("q-1")
        })
        .unwrap();

    // Without a thread of its own: it is its own thread, not `q-1`'s.
    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-unknown")));
    // Claiming a thread of its own: the claim is shed, like every downgraded reply.
    let mut claiming = peer_message(PeerKind::Reply, "r-2", Some("q-unknown"));
    claiming.thread = Some("t-claimed".to_string());
    claiming.disposition = Some(Disposition::Escalated);
    slot.deliver_peer(claiming);

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["r-1", "r-2"]);
    for envelope in &envelopes {
        let delivered = peer_payload(envelope);
        assert_eq!(
            delivered.kind,
            PeerKind::Message,
            "{}",
            delivered.message_id
        );
        assert_eq!(
            delivered.in_reply_to.as_deref(),
            Some("q-unknown"),
            "{} keeps the id it named",
            delivered.message_id
        );
        assert_eq!(delivered.thread, None, "{}", delivered.message_id);
        assert_eq!(delivered.disposition, None, "{}", delivered.message_id);
    }
    assert!(
        slot.correlations().is_open("q-1"),
        "an unrelated reply leaves the open question open"
    );
    assert!(slot.correlations().take_answer("q-1").is_none());
    let notes = slot.take_model_notes();
    assert!(
        notes.iter().all(|note| note.event() == "peer_message"),
        "{notes:#?}"
    );
}

#[test]
fn a_reply_that_answers_an_open_question_keeps_its_kind_in_the_inbox() {
    let slot = MeshSlot::default();
    slot.correlations().open(pending("q-1")).unwrap();

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Reply);
    assert_eq!(delivered.in_reply_to.as_deref(), Some("q-1"));
    assert_eq!(slot.take_model_notes()[0].event(), "peer_reply");
}

#[test]
fn a_reply_answering_our_root_message_is_a_reply_in_the_message_thread_and_closes_it() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            kind: CorrelationKind::Message,
            ..pending("m-1")
        })
        .unwrap();
    let mut reply = peer_message(PeerKind::Reply, "r-1", Some("m-1"));
    reply.thread = Some("m-1".to_string());

    slot.deliver_peer(reply);

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 1, "{envelopes:?}");
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Reply);
    assert_eq!(delivered.thread.as_deref(), Some("m-1"));
    assert!(
        slot.correlations().get("m-1").is_none(),
        "a message's reply leaves nothing to collect"
    );
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1, "{notes:#?}");
    assert_eq!(notes[0].event(), "peer_reply");
    assert_eq!(notes[0].next_action(), CHECK_INBOX_NEXT_ACTION);
}

#[test]
fn an_escalated_reply_to_our_message_keeps_it_open_and_points_at_the_inbox() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            kind: CorrelationKind::Message,
            ..pending("m-1")
        })
        .unwrap();
    let mut escalated = peer_message(PeerKind::Reply, "r-1", Some("m-1"));
    escalated.thread = Some("m-1".to_string());
    escalated.disposition = Some(Disposition::Escalated);

    slot.deliver_peer(escalated);

    let open = slot
        .correlations()
        .get("m-1")
        .expect("the message waits for the human's reply");
    assert_eq!(open.record.state, PendingState::Escalated);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1, "{notes:#?}");
    assert_eq!(notes[0].event(), "peer_escalated");
    assert_eq!(notes[0].id().unwrap(), "m-1");
    assert_eq!(notes[0].next_action(), CHECK_INBOX_NEXT_ACTION);
}

#[test]
fn an_accepted_reply_without_a_thread_inherits_the_question_thread() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            thread: "t-root".to_string(),
            ..pending("q-1")
        })
        .unwrap();

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Reply);
    assert_eq!(delivered.thread.as_deref(), Some("t-root"));
    assert_eq!(
        slot.correlations()
            .get("q-1")
            .unwrap()
            .record
            .reply
            .unwrap()
            .thread
            .as_deref(),
        Some("t-root"),
        "the filed answer carries the inherited thread too"
    );
}

/// A reply that names another thread than the question it answers is filed in the
/// question's thread, on the delivered copy and the filed answer alike, whether it is
/// delivered or filed past the envoy.
#[test]
fn an_accepted_reply_takes_the_question_thread_whatever_thread_it_names() {
    for filed in [false, true] {
        let slot = MeshSlot::default();
        slot.correlations()
            .open(PendingRecord {
                thread: "t-root".to_string(),
                ..pending("q-1")
            })
            .unwrap();
        let mut reply = peer_message(PeerKind::Reply, "r-1", Some("q-1"));
        reply.thread = Some("t-claimed".to_string());

        if filed {
            PeerSurface::file_peer(&slot, reply);
        } else {
            slot.deliver_peer(reply);
        }

        let (envelopes, _) = slot.peer_inbox().drain();
        let delivered = peer_payload(&envelopes[0]);
        assert_eq!(delivered.kind, PeerKind::Reply, "filed: {filed}");
        assert_eq!(
            delivered.thread.as_deref(),
            Some("t-root"),
            "filed: {filed}"
        );
        let answer = slot
            .correlations()
            .get("q-1")
            .unwrap()
            .record
            .reply
            .unwrap();
        assert_eq!(answer.thread.as_deref(), Some("t-root"), "filed: {filed}");
    }
}

#[test]
fn a_reply_from_another_identity_is_a_message_with_neither_thread_nor_disposition() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            thread: "t-root".to_string(),
            ..pending("q-1")
        })
        .unwrap();
    let mut forged = peer_message(PeerKind::Reply, "r-1", Some("q-1"));
    forged.source_identity = hex_lower(&[0x77; 16]);
    forged.thread = Some("t-forged".to_string());
    forged.disposition = Some(Disposition::Refused);
    forged.retry_after = Some(30);

    slot.deliver_peer(forged);

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Message);
    assert_eq!(delivered.in_reply_to.as_deref(), Some("q-1"));
    assert_eq!(
        delivered.thread, None,
        "a reply that answers nothing sheds the thread it claimed"
    );
    assert_eq!(delivered.disposition, None);
    assert_eq!(delivered.retry_after, None);
    assert!(
        slot.correlations().accepts_reply_from(
            "q-1",
            &hex_lower(&PEER_IDENTITY),
            Disposition::Answered
        ),
        "the question stays open for the identity it was asked of"
    );
}

#[test]
fn a_forged_reply_carrying_its_own_thread_never_inherits_ours() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            thread: "t-root".to_string(),
            ..pending("q-1")
        })
        .unwrap();
    let mut forged = peer_message(PeerKind::Reply, "r-1", Some("q-1"));
    forged.source_identity = hex_lower(&[0x77; 16]);
    forged.thread = Some("t-forged".to_string());
    forged.disposition = Some(Disposition::BudgetExhausted);
    forged.retry_after = Some(120);

    slot.deliver_peer(forged);

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered = peer_payload(&envelopes[0]);
    assert_eq!(delivered.kind, PeerKind::Message);
    assert_eq!(delivered.disposition, None);
    assert_eq!(delivered.retry_after, None);
    assert_eq!(delivered.thread, None);
    assert!(
        slot.correlations().accepts_reply_from(
            "q-1",
            &hex_lower(&PEER_IDENTITY),
            Disposition::Answered
        ),
        "the question stays open for the identity it was asked of"
    );
}

/// The first answer stays filed for `collect`, untouched by the late one.
#[test]
fn a_late_duplicate_reply_is_a_message_and_the_first_answer_stays() {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(PendingRecord {
            thread: "t-root".to_string(),
            ..pending("q-1")
        })
        .unwrap();

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-first", Some("q-1")));
    let mut late = peer_message(PeerKind::Reply, "r-late", Some("q-1"));
    late.disposition = Some(Disposition::Refused);
    late.retry_after = Some(5);
    slot.deliver_peer(late);

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(envelopes.len(), 2, "{envelopes:?}");
    let first = peer_payload(&envelopes[0]);
    assert_eq!(
        (first.kind, first.thread.as_deref()),
        (PeerKind::Reply, Some("t-root"))
    );
    let second = peer_payload(&envelopes[1]);
    assert_eq!(second.kind, PeerKind::Message);
    assert_eq!(second.disposition, None);
    assert_eq!(second.retry_after, None);
    let filed = slot
        .correlations()
        .take_answer("q-1")
        .expect("the first answer is filed");
    assert_eq!(filed.message_id, "r-first");
    assert_eq!(filed.disposition(), Disposition::Answered);
}

/// A question's refusal keeps the wait it names; a task's is filed as if it named none.
#[test]
fn a_refused_reply_to_a_task_is_filed_without_its_retry_after() {
    let slot = MeshSlot::default();
    slot.correlations().open(pending("q-1")).unwrap();
    slot.correlations()
        .open(PendingRecord {
            kind: CorrelationKind::Task,
            ..pending("t-1")
        })
        .unwrap();
    for (id, reply_id) in [("q-1", "r-q"), ("t-1", "r-t")] {
        let mut refused = peer_message(PeerKind::Reply, reply_id, Some(id));
        refused.disposition = Some(Disposition::Refused);
        refused.retry_after = Some(3600);
        slot.deliver_peer(refused);
    }

    let (envelopes, _) = slot.peer_inbox().drain();
    let delivered: Vec<_> = envelopes.iter().map(peer_payload).collect();
    assert_eq!(
        delivered
            .iter()
            .map(|message| (message.kind, message.disposition, message.retry_after))
            .collect::<Vec<_>>(),
        [
            (PeerKind::Reply, Some(Disposition::Refused), Some(3600)),
            (PeerKind::Reply, Some(Disposition::Refused), None),
        ]
    );
    let question = slot.correlations().take_answer("q-1").unwrap();
    assert_eq!(question.retry_after, Some(3600));
    let task = slot.correlations().take_answer("t-1").unwrap();
    assert_eq!(task.retry_after, None);
}

/// A `bulletin` that names one of our open questions in `in_reply_to` arrives on both
/// routes as a bulletin naming nothing. Off the link it is acknowledged and filed with
/// `in_reply_to` absent, its own thread and no disposition; the question stays open
/// for the identity it was asked of and its hook env carries no
/// `COYOTE_MESH_IN_REPLY_TO`. A `reply` from the same identity over the same route
/// then closes the question, so the bulletin was the one thing that did not. A
/// bulletin whose `in_reply_to` is not a wire id is still refused before the ack off
/// the link and dropped as malformed off the propagation node.
#[tokio::test]
async fn a_bulletin_naming_our_open_question_names_nothing_on_either_route_and_leaves_it_open() {
    use rmpv::Value;
    let slot = Arc::new(MeshSlot::default());
    let sink = RecordingHookSink::attach(&slot.hooks());
    let identity = TransportIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    for id in ["q-link", "q-stored"] {
        slot.correlations()
            .open(PendingRecord {
                peer_destination: destination.clone(),
                peer_identity: identity_hex.clone(),
                thread: "t-root".to_string(),
                ..pending(id)
            })
            .unwrap();
    }
    let still_open = |id: &str| {
        slot.correlations().is_open(id)
            && slot
                .correlations()
                .accepts_reply_from(id, &identity_hex, Disposition::Answered)
    };
    let drained = || {
        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        envelopes
            .iter()
            .map(|envelope| peer_payload(envelope).clone())
            .collect::<Vec<_>>()
    };
    let no_in_reply_to = |sink: &RecordingHookSink| {
        let envs = one_fire(sink, HookEvent::MeshBulletinReceived);
        assert_eq!(env_value(&envs, "COYOTE_MESH_IN_REPLY_TO"), None);
    };

    // ---- off the link
    let handler = PeerMessageHandler::new(Arc::downgrade(&slot) as Weak<dyn PeerSurface>);
    let naming = |named: Value| {
        let out = OutboundPeer::new(PeerKind::Bulletin, "heads up", None, None, None).unwrap();
        let Value::Map(mut entries) = to_request_body(&out, 1_700_000_000.0) else {
            unreachable!()
        };
        entries.retain(|(key, _)| key.as_str() != Some("in_reply_to"));
        entries.push((Value::from("in_reply_to"), named));
        let mut request = admitted_request(&identity, &destination, &out);
        request.body = Value::Map(entries);
        (out.id, request)
    };

    let (bulletin_id, request) = naming(Value::from("q-link"));
    match handler.handle(request).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &bulletin_id), "{value}")
        }
        Reply::Code(code) => panic!("the bulletin was refused: {code:?}"),
        Reply::Silent => panic!("the bulletin was not acknowledged"),
    }
    let filed = drained();
    assert_eq!(filed.len(), 1, "{filed:#?}");
    assert_eq!(filed[0].message_id, bulletin_id);
    assert_eq!(filed[0].kind, PeerKind::Bulletin);
    assert_eq!(
        filed[0].in_reply_to, None,
        "a bulletin's in_reply_to is read as absent off the link"
    );
    assert_eq!(filed[0].thread, None, "a bulletin is its own thread");
    assert_eq!(filed[0].disposition, None);
    assert!(still_open("q-link"), "a bulletin answers nothing");
    assert!(slot.correlations().take_answer("q-link").is_none());
    no_in_reply_to(&sink);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1, "{notes:#?}");
    assert_eq!(notes[0].event(), "peer_bulletin");

    let (_, invalid) = naming(Value::from("q link"));
    assert!(matches!(
        handler.handle(invalid).await,
        Reply::Code(RefusalCode::InvalidData)
    ));
    let (_, invalid) = naming(Value::from(7));
    assert!(matches!(
        handler.handle(invalid).await,
        Reply::Code(RefusalCode::InvalidData)
    ));
    assert!(drained().is_empty(), "a refused bulletin is never filed");
    assert!(sink.drain().is_empty(), "a refused bulletin fires nothing");
    assert!(still_open("q-link"));

    let answer =
        OutboundPeer::new(PeerKind::Reply, "the answer", None, Some("q-link"), None).unwrap();
    match handler
        .handle(admitted_request(&identity, &destination, &answer))
        .await
    {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &answer.id), "{value}")
        }
        Reply::Code(code) => panic!("the reply was refused: {code:?}"),
        Reply::Silent => panic!("the reply was not acknowledged"),
    }
    assert!(
        !slot.correlations().is_open("q-link"),
        "a reply from the asked identity naming the question closes it"
    );
    let taken = slot
        .correlations()
        .take_answer("q-link")
        .expect("the reply is the filed answer");
    assert_eq!(taken.message_id, answer.id);
    assert_eq!(taken.in_reply_to.as_deref(), Some("q-link"));
    assert_eq!(taken.thread.as_deref(), Some("t-root"));
    let filed = drained();
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].kind, PeerKind::Reply);
    sink.drain();
    slot.take_model_notes();

    // ---- off the propagation node
    let (trust, _trust_dir) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("node-bulletin-in-reply-to");
    let inner = NullSink;
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(slot.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let stored_naming = |named: Value| {
        let out =
            OutboundPeer::new(PeerKind::Bulletin, "stored heads up", None, None, None).unwrap();
        let lxmf = peer_lxmf_message(&out, &origin);
        let Some(Value::Map(mut fields)) = lxmf.fields else {
            panic!("a peer message carries custom data")
        };
        let custom = fields
            .iter_mut()
            .find_map(|(key, value)| match value {
                Value::Map(custom)
                    if key.as_u64() == Some(u64::from(lxmf_core::constants::FIELD_CUSTOM_DATA)) =>
                {
                    Some(custom)
                }
                _ => None,
            })
            .expect("the custom data map");
        custom.retain(|(key, _)| key.as_str() != Some("in_reply_to"));
        custom.push((Value::from("in_reply_to"), named));
        (
            out.id,
            InboundMessage {
                transient_id: [1u8; 32],
                message_id: [2u8; 32],
                source_identity_hash: identity_hex.clone(),
                source_delivery_hash: hex_lower(&[0x03; 16]),
                timestamp: 1_700_000_000.0,
                title: None,
                content: Some(lxmf.content),
                fields: Some(Value::Map(fields)),
                raw_fields: None,
                stamp_value: None,
            },
        )
    };

    let (stored_id, stored) = stored_naming(Value::from("q-stored"));
    routing.deliver(stored);
    let filed = drained();
    assert_eq!(filed.len(), 1, "{filed:#?}");
    assert_eq!(filed[0].message_id, stored_id);
    assert_eq!(filed[0].kind, PeerKind::Bulletin);
    assert_eq!(filed[0].via, PeerVia::StoreAndForward);
    assert_eq!(
        filed[0].in_reply_to, None,
        "a bulletin's in_reply_to is read as absent off the propagation node"
    );
    assert_eq!(filed[0].thread, None);
    assert!(still_open("q-stored"), "a stored bulletin answers nothing");
    no_in_reply_to(&sink);
    assert_eq!(slot.take_model_notes()[0].event(), "peer_bulletin");

    let (_, malformed) = stored_naming(Value::from("q stored"));
    routing.deliver(malformed);
    let (_, malformed) = stored_naming(Value::from(7));
    routing.deliver(malformed);
    assert!(
        drained().is_empty(),
        "a malformed stored bulletin is never filed"
    );
    assert!(sink.drain().is_empty());
    assert!(still_open("q-stored"));

    let answer = OutboundPeer::new(
        PeerKind::Reply,
        "the stored answer",
        None,
        Some("q-stored"),
        None,
    )
    .unwrap();
    let lxmf = peer_lxmf_message(&answer, &origin);
    routing.deliver(InboundMessage {
        transient_id: [4u8; 32],
        message_id: [5u8; 32],
        source_identity_hash: identity_hex.clone(),
        source_delivery_hash: hex_lower(&[0x03; 16]),
        timestamp: 1_700_000_000.0,
        title: None,
        content: Some(lxmf.content),
        fields: lxmf.fields,
        raw_fields: None,
        stamp_value: None,
    });
    assert!(!slot.correlations().is_open("q-stored"));
    assert_eq!(
        slot.correlations()
            .take_answer("q-stored")
            .map(|reply| reply.message_id),
        Some(answer.id)
    );
}

#[test]
fn an_escalated_reply_tells_the_model_to_check_the_inbox_rather_than_collect() {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    slot.correlations().open(pending("q-1")).unwrap();
    let mut escalated = peer_message(PeerKind::Reply, "r-1", Some("q-1"));
    escalated.disposition = Some(Disposition::Escalated);

    slot.deliver_peer(escalated);

    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_escalated");
    assert_eq!(notes[0].id().unwrap(), "q-1");
    assert_eq!(notes[0].next_action(), CHECK_INBOX_NEXT_ACTION);
    let pushed = idle.notes();
    assert_eq!(pushed[0].source, Source::Reply);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("cdcdcdcd / {dest8} replies: words of r-1"),
        "the asker's notice is the reply's summary line"
    );
    assert_eq!(
        slot.correlations().get("q-1").unwrap().record.state,
        PendingState::Escalated,
        "the question stays open for the human's answer"
    );
}

fn task_pending(id: &str) -> PendingRecord {
    PendingRecord {
        kind: CorrelationKind::Task,
        ..pending(id)
    }
}

/// The worker's reply `id` to task `t-1`.
fn task_reply(
    id: &str,
    disposition: Disposition,
    fields: Option<serde_json::Value>,
) -> PeerMessage {
    let mut reply = peer_message(PeerKind::Reply, id, Some("t-1"));
    reply.disposition = Some(disposition);
    reply.fields = fields;
    reply
}

/// The worker's progress notice `id` on task `t-1`: a message, not a reply.
fn task_progress(id: &str, percent: Option<u8>) -> PeerMessage {
    let mut progress = peer_message(PeerKind::Message, id, Some("t-1"));
    progress.fields = percent.map(|percent| serde_json::json!({ "work": { "percent": percent } }));
    progress
}

fn idle_slot() -> (MeshSlot, Arc<RecordingIdleSink>) {
    let slot = MeshSlot::default();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    (slot, idle)
}

#[test]
fn an_accepted_task_reply_is_a_work_line_naming_the_worker_and_the_task_stays_pending() {
    let (slot, idle) = idle_slot();
    slot.correlations().open(task_pending("t-1")).unwrap();

    slot.deliver_peer(task_reply(
        "r-1",
        Disposition::Accepted,
        Some(serde_json::json!({ "work": { "session": "resumed", "queue_position": 2 } })),
    ));

    let pushed = idle.notes();
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].source, Source::Work);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("cdcdcdcd / {dest8} accepted task t-1 (resumed session), queued at position 2")
    );
    assert_eq!(
        slot.correlations().get("t-1").unwrap().record.state,
        PendingState::Accepted
    );
    assert!(slot.correlations().is_open("t-1"));
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_reply");
    assert_eq!(notes[0].id().unwrap(), "t-1");
    assert_eq!(notes[0].next_action(), CHECK_INBOX_NEXT_ACTION);
}

#[test]
fn a_task_result_is_a_work_line_and_waits_to_be_collected() {
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let cases = [
        (
            task_reply("r-1", Disposition::Answered, None),
            format!("cdcdcdcd / {dest8} answered task t-1"),
        ),
        (
            task_reply(
                "r-1",
                Disposition::Failed,
                Some(serde_json::json!({ "work": { "failure": "run_timeout" } })),
            ),
            format!("cdcdcdcd / {dest8} reports task t-1 failed: run_timeout"),
        ),
        (
            task_reply(
                "r-1",
                Disposition::Refused,
                Some(serde_json::json!({ "refusal": "token_ceiling" })),
            ),
            format!("cdcdcdcd / {dest8} refused task t-1: token_ceiling"),
        ),
        (
            task_reply("r-1", Disposition::BudgetExhausted, None),
            format!("cdcdcdcd / {dest8} refused task t-1: budget_exhausted"),
        ),
    ];
    for (reply, line) in cases {
        let (slot, idle) = idle_slot();
        slot.correlations().open(task_pending("t-1")).unwrap();
        let disposition = reply.disposition();

        slot.deliver_peer(reply);

        let pushed = idle.notes();
        assert_eq!(pushed[0].source, Source::Work, "{disposition:?}");
        assert_eq!(pushed[0].text.plain(), line);
        let notes = slot.take_model_notes();
        assert_eq!(notes[0].event(), "peer_reply");
        assert_eq!(notes[0].next_action(), collect_next_action("t-1"));
        assert_eq!(
            slot.correlations()
                .take_answer("t-1")
                .map(|answer| answer.disposition()),
            Some(disposition)
        );
    }
}

#[test]
fn a_progress_notice_from_the_worker_is_a_work_line_and_leaves_the_task_as_it_was() {
    let (slot, idle) = idle_slot();
    slot.correlations().open(task_pending("t-1")).unwrap();
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];

    slot.deliver_peer(task_progress("p-1", None));
    slot.deliver_peer(task_reply("r-1", Disposition::Accepted, None));
    slot.deliver_peer(task_progress("p-2", Some(40)));

    let pushed = idle.notes();
    assert_eq!(pushed.len(), 3);
    assert!(pushed.iter().all(|note| note.source == Source::Work));
    assert_eq!(
        pushed[0].text.plain(),
        format!("cdcdcdcd / {dest8} is running task t-1")
    );
    assert_eq!(
        pushed[2].text.plain(),
        format!("cdcdcdcd / {dest8} is running task t-1: 40% done")
    );
    assert_eq!(
        slot.correlations().get("t-1").unwrap().record.state,
        PendingState::Accepted
    );
    let notes = slot.take_model_notes();
    assert!(notes.iter().any(|note| note.event() == "peer_message"));
}

#[test]
fn a_progress_notice_never_reaches_the_requesters_envoy() {
    let (slot, _idle) = idle_slot();
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.correlations().open(task_pending("t-1")).unwrap();

    slot.deliver_peer(task_progress("p-1", None));
    slot.deliver_peer(task_reply("r-1", Disposition::Accepted, None));
    slot.deliver_peer(task_progress("p-2", Some(40)));

    assert!(envoy.job_ids().is_empty(), "{:?}", envoy.job_ids());
}

#[test]
fn a_second_terminal_reply_finds_the_task_closed_and_is_an_ordinary_message() {
    let (slot, idle) = idle_slot();
    slot.correlations().open(task_pending("t-1")).unwrap();
    slot.deliver_peer(task_reply("r-1", Disposition::Answered, None));
    slot.peer_inbox().drain();
    slot.take_model_notes();

    slot.deliver_peer(task_reply(
        "r-2",
        Disposition::Failed,
        Some(serde_json::json!({ "work": { "failure": "run_timeout" } })),
    ));

    let (envelopes, dropped) = slot.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(peer_ids(&envelopes), ["r-2"]);
    assert_eq!(peer_of(&envelopes[0]).kind, PeerKind::Message);
    let notes = slot.take_model_notes();
    let events: Vec<&str> = notes.iter().map(|note| note.event()).collect();
    assert_eq!(events, ["peer_message"]);
    let pushed = idle.notes();
    assert_eq!(pushed.last().unwrap().source, Source::Message);
    assert_eq!(
        slot.correlations()
            .take_answer("t-1")
            .map(|answer| answer.message_id),
        Some("r-1".to_string()),
        "the first terminal reply stays the result"
    );
}

#[test]
fn a_progress_notice_from_another_identity_stays_a_plain_message() {
    let (slot, idle) = idle_slot();
    slot.correlations().open(task_pending("t-1")).unwrap();
    let mut forged = task_progress("p-1", Some(90));
    forged.source_identity = hex_lower(&[0xee; 16]);

    slot.deliver_peer(forged);

    let pushed = idle.notes();
    assert_eq!(pushed[0].source, Source::Message);
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(
        pushed[0].text.plain(),
        format!("eeeeeeee / {dest8} says: words of p-1")
    );
    assert_eq!(
        slot.correlations().get("t-1").unwrap().record.state,
        PendingState::Open
    );
}

#[test]
fn a_reply_to_a_question_is_still_a_reply_line() {
    let (slot, idle) = idle_slot();
    slot.correlations().open(pending("q-1")).unwrap();
    slot.correlations().open(task_pending("t-1")).unwrap();

    slot.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));
    slot.deliver_peer(task_reply("r-2", Disposition::Escalated, None));
    slot.deliver_peer(peer_message(PeerKind::Message, "m-1", Some("q-2")));

    let pushed = idle.notes();
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    assert_eq!(pushed[0].source, Source::Reply);
    assert_eq!(
        pushed[0].text.plain(),
        format!("cdcdcdcd / {dest8} replies: words of r-1")
    );
    assert_eq!(pushed[1].source, Source::Reply, "an escalated task reply");
    assert_eq!(pushed[2].source, Source::Message);
}

/// With no idle driver the work lines reach the stderr sink rendered and escape-free:
/// a refusal code a worker sent with an escape sequence in it prints without one.
#[test]
fn without_a_driver_work_lines_reach_stderr_plain() {
    let (slot, sink) = notified_slot();
    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    slot.correlations().open(task_pending("t-1")).unwrap();
    slot.deliver_peer(task_reply("r-1", Disposition::Accepted, None));
    slot.deliver_peer(task_reply("r-2", Disposition::Answered, None));
    slot.correlations().open(task_pending("t-1")).unwrap();
    slot.deliver_peer(task_reply(
        "r-3",
        Disposition::Failed,
        Some(serde_json::json!({ "work": { "failure": "cancelled" } })),
    ));
    slot.correlations().open(task_pending("t-1")).unwrap();
    slot.deliver_peer(task_reply(
        "r-4",
        Disposition::Refused,
        Some(serde_json::json!({ "refusal": "busy\u{1b}[2J" })),
    ));

    let mut out = Vec::new();
    for rendered in sink.received().iter() {
        assert_eq!(rendered.source(), Source::Work);
        write_lines(
            &rendered.render_notification_lines(CommandPrefix::Dot),
            &mut out,
        );
    }
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains('\u{1b}'), "{out:?}");
    let lines: Vec<String> = out.lines().map(str::to_string).collect();
    assert_eq!(
        lines[..3],
        [
            format!("[mesh:work] cdcdcdcd / {dest8} accepted task t-1 (fresh session)"),
            format!("[mesh:work] cdcdcdcd / {dest8} answered task t-1"),
            format!("[mesh:work] cdcdcdcd / {dest8} reports task t-1 failed: cancelled"),
        ]
    );
    assert!(
        lines[3].starts_with(&format!(
            "[mesh:work] cdcdcdcd / {dest8} refused task t-1: busy"
        )),
        "{out:?}"
    );
    assert_eq!(lines.len(), 4);
}

#[test]
fn a_second_escalated_reply_is_a_message_and_the_store_is_written_once() {
    let tmp = TempDir::new("slot-escalated-twice");
    let slot = MeshSlot::default();
    slot.correlations()
        .attach_store(PendingStore::new(&tmp.path, "inst"), SystemTime::now())
        .unwrap();
    slot.correlations().open(pending("q-1")).unwrap();
    let escalated = |id: &str| {
        let mut reply = peer_message(PeerKind::Reply, id, Some("q-1"));
        reply.disposition = Some(Disposition::Escalated);
        reply
    };
    slot.deliver_peer(escalated("r-1"));
    let store_file = mesh_cache_dir(&tmp.path).join("pending-inst.jsonl");
    assert!(store_file.is_file());
    std::fs::remove_file(&store_file).unwrap();
    assert_eq!(slot.take_model_notes().len(), 1);

    slot.deliver_peer(escalated("r-2"));

    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["r-1", "r-2"]);
    let second = peer_payload(&envelopes[1]);
    assert_eq!(second.kind, PeerKind::Message);
    assert_eq!(second.thread, None);
    assert_eq!(second.disposition, None);
    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].event(), "peer_message");
    assert!(
        !store_file.exists(),
        "the second escalation is not recorded"
    );
    assert_eq!(
        slot.correlations().get("q-1").unwrap().record.state,
        PendingState::Escalated
    );
}

#[test]
fn a_refusal_reply_closes_the_original_with_its_disposition_thread_and_retry_after() {
    let refusal = PeerRefusal {
        reason: RefusalReason::RateLimited,
        retry_after: Duration::from_millis(90_500),
        window: RefusalWindow::Hour,
    };

    let reply = refusal_reply("m-1", Some("t-root"), &refusal).unwrap();
    assert_eq!(reply.kind, PeerKind::Reply);
    assert_eq!(reply.in_reply_to.as_deref(), Some("m-1"));
    assert_eq!(reply.thread.as_deref(), Some("t-root"));
    assert_eq!(reply.disposition, Some(Disposition::BudgetExhausted));
    assert_eq!(reply.retry_after, Some(91), "rounded up like the fields");
    assert_eq!(reply.fields, Some(refusal.fields()));
    assert_eq!(
        reply.content,
        RefusalReason::RateLimited.peer_text(RefusalWindow::Hour)
    );

    let rooted = refusal_reply("m-1", None, &refusal).unwrap();
    assert_eq!(
        rooted.thread.as_deref(),
        Some("m-1"),
        "an original with no thread of its own is the root"
    );
}

/// On both routes the wait rides right after the disposition it belongs to, and the
/// receiver keeps it.
#[test]
fn a_refusal_reply_sends_retry_after_beside_its_disposition_on_both_routes() {
    use rmpv::Value;

    let origin = OriginName([7u8; NAME_HASH_LEN]);
    for (reason, disposition) in [
        (RefusalReason::RateLimited, Disposition::BudgetExhausted),
        (RefusalReason::LoopGuard, Disposition::Refused),
    ] {
        let name = reason.as_str();
        let refusal = PeerRefusal {
            reason,
            retry_after: Duration::from_secs(90),
            window: RefusalWindow::Hour,
        };
        let reply = refusal_reply("m-1", Some("t-root"), &refusal).unwrap();

        let body = to_request_body(&reply, 1_700_000_000.0);
        let Value::Map(entries) = &body else {
            unreachable!()
        };
        let keys: Vec<_> = entries.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "v",
                "kind",
                "id",
                "in_reply_to",
                "thread",
                "content",
                "fields",
                "disposition",
                "retry_after",
                "ts",
            ],
            "{name}"
        );
        let value = |key: &str| entries.iter().find(|(k, _)| k.as_str() == Some(key));
        assert_eq!(
            value("disposition").map(|(_, v)| v),
            Some(&Value::from(disposition.wire_name())),
            "{name}"
        );
        assert_eq!(
            value("retry_after").map(|(_, v)| v),
            Some(&Value::from(90u32)),
            "{name}"
        );
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.disposition, Some(disposition), "{name}");
        assert_eq!(decoded.retry_after, Some(90), "{name}");

        let Some(Value::Map(fields)) = peer_lxmf_message(&reply, &origin).fields else {
            panic!("a peer message carries custom data")
        };
        let custom = fields
            .iter()
            .find_map(|(key, value)| match value {
                Value::Map(custom)
                    if key.as_u64() == Some(u64::from(lxmf_core::constants::FIELD_CUSTOM_DATA)) =>
                {
                    Some(custom)
                }
                _ => None,
            })
            .expect("the custom data map");
        assert_eq!(
            custom
                .iter()
                .filter_map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            [
                "kind",
                "id",
                "in_reply_to",
                "thread",
                "name_hash",
                "fields",
                "disposition",
                "retry_after",
            ],
            "{name}"
        );
        assert!(
            custom.contains(&(
                Value::from("disposition"),
                Value::from(disposition.wire_name())
            )),
            "{name}"
        );
        assert!(
            custom.contains(&(Value::from("retry_after"), Value::from(90u32))),
            "{name}"
        );
    }
}

/// Every reason a peer can be told goes out `budget_exhausted`, with `retry_after`
/// the rounded-up window remainder for a window ceiling and the capacity wait for the
/// rest; `fields` keeps the typed reason and the same wait. The loop guard, which is
/// never sent, goes out `refused` with the same wait.
#[test]
fn every_sent_refusal_reason_is_a_budget_exhausted_reply_with_its_retry_after() {
    let window_left = Duration::from_millis(1_800_200);
    for reason in RefusalReason::ALL.into_iter().filter(|reason| {
        !matches!(
            reason,
            RefusalReason::NoProfile | RefusalReason::InvalidParams
        )
    }) {
        let refusal = match reason {
            RefusalReason::RateLimited
            | RefusalReason::TokenCeiling
            | RefusalReason::CostCeiling => PeerRefusal {
                reason,
                retry_after: window_left,
                window: RefusalWindow::Hour,
            },
            RefusalReason::EnvoyBusy
            | RefusalReason::EnvoyStopping
            | RefusalReason::PeerConcurrency
            | RefusalReason::LoopGuard
            | RefusalReason::WorkQueueFull
            | RefusalReason::NoProfile
            | RefusalReason::InvalidParams => PeerRefusal::capacity(reason),
        };
        let name = reason.as_str();
        let expected_wait = if refusal.retry_after == window_left {
            1_801
        } else {
            u32::try_from(PEER_RETRY_AFTER_CAPACITY.as_secs()).unwrap()
        };
        let expected_disposition = match reason {
            RefusalReason::LoopGuard => Disposition::Refused,
            _ => Disposition::BudgetExhausted,
        };

        let reply = refusal_reply("m-1", Some("t-root"), &refusal).unwrap();

        assert_eq!(reply.disposition, Some(expected_disposition), "{name}");
        assert_eq!(reply.retry_after, Some(expected_wait), "{name}");
        assert!(reply.retry_after.is_some_and(|secs| secs >= 1), "{name}");
        let fields = reply.fields.as_ref().unwrap_or_else(|| panic!("{name}"));
        assert_eq!(fields["refusal"], name, "{name}");
        assert_eq!(
            fields["retry_after_secs"].as_u64(),
            Some(u64::from(expected_wait)),
            "{name}"
        );
        assert_eq!(reply.fields, Some(refusal.fields()), "{name}");
        assert_eq!(
            reply.content,
            reason.peer_text(RefusalWindow::Hour),
            "{name}"
        );
    }
}

#[test]
fn a_profile_or_parameter_refusal_is_refused_with_no_wait() {
    for reason in [RefusalReason::NoProfile, RefusalReason::InvalidParams] {
        let reply = refusal_reply("m-1", Some("t-root"), &PeerRefusal::capacity(reason)).unwrap();

        let name = reason.as_str();
        assert_eq!(reply.disposition, Some(Disposition::Refused), "{name}");
        assert_eq!(reply.retry_after, None, "{name}");
        assert_eq!(
            reply.fields,
            Some(serde_json::json!({"refusal": name})),
            "{name}"
        );
        assert_eq!(
            reply.content,
            reason.peer_text(RefusalWindow::Hour),
            "{name}"
        );
    }
}

#[test]
fn a_day_window_refusal_speaks_of_the_day_and_profile_and_parameter_refusals_are_refused() {
    let hour = PeerRefusal {
        reason: RefusalReason::TokenCeiling,
        retry_after: Duration::from_secs(600),
        window: RefusalWindow::Hour,
    };
    let day = PeerRefusal {
        window: RefusalWindow::Day,
        ..hour.clone()
    };
    let hour_reply = refusal_reply("m-1", Some("t-root"), &hour).unwrap();
    let day_reply = refusal_reply("m-1", Some("t-root"), &day).unwrap();
    assert_eq!(
        day_reply.content,
        RefusalReason::TokenCeiling.peer_text(RefusalWindow::Day)
    );
    assert!(day_reply.content.contains("in the last 24 hours"));
    assert_eq!(day_reply.fields, hour_reply.fields);
    assert_eq!(day_reply.disposition, Some(Disposition::BudgetExhausted));
    assert_eq!(day_reply.disposition, hour_reply.disposition);

    for (reason, disposition) in [
        (RefusalReason::NoProfile, Disposition::Refused),
        (RefusalReason::InvalidParams, Disposition::Refused),
        (RefusalReason::WorkQueueFull, Disposition::BudgetExhausted),
    ] {
        let reply = refusal_reply("m-1", None, &PeerRefusal::capacity(reason)).unwrap();
        assert_eq!(reply.disposition, Some(disposition), "{}", reason.as_str());
    }
}

#[test]
fn a_reply_in_a_later_process_resolves_the_persisted_correlation() {
    let tmp = TempDir::new("slot-pending-carry");
    let slot_a = MeshSlot::default();
    slot_a
        .correlations()
        .attach_store(PendingStore::new(&tmp.path, "inst"), SystemTime::now())
        .unwrap();
    slot_a.correlations().open(pending("q-1")).unwrap();
    drop(slot_a);

    let (slot_b, notifier) = notified_slot();
    assert_eq!(
        slot_b
            .correlations()
            .attach_store(PendingStore::new(&tmp.path, "inst"), SystemTime::now())
            .unwrap(),
        1
    );
    assert!(slot_b.correlations().is_open("q-1"));

    slot_b.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));

    let (envelopes, dropped) = slot_b.peer_inbox().drain();
    assert_eq!(dropped, 0);
    assert_eq!(peer_ids(&envelopes), ["r-1"]);
    let notes = slot_b.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event(), "peer_reply");
    assert_eq!(notes[0].id().unwrap(), "q-1");
    assert_eq!(notes[0].next_action(), "mesh__collect --id q-1");
    assert_eq!(
        notifier.received().len(),
        1,
        "the person at the keyboard gets one line"
    );
    assert_eq!(
        slot_b
            .correlations()
            .take_answer("q-1")
            .map(|reply| reply.content),
        Some("words of r-1".to_string())
    );
    assert!(
        PendingStore::new(&tmp.path, "inst")
            .list(SystemTime::now())
            .unwrap()
            .is_empty(),
        "collecting the answer removes the question from disk"
    );
}

#[test]
fn an_uncollected_reply_survives_a_restart() {
    let tmp = TempDir::new("slot-pending-uncollected");
    let (slot_a, _) = notified_slot();
    slot_a
        .correlations()
        .attach_store(PendingStore::new(&tmp.path, "inst"), SystemTime::now())
        .unwrap();
    slot_a.correlations().open(pending("q-1")).unwrap();
    slot_a.deliver_peer(peer_message(PeerKind::Reply, "r-1", Some("q-1")));
    assert!(!slot_a.correlations().is_open("q-1"));
    drop(slot_a);

    let slot_b = MeshSlot::default();
    assert_eq!(
        slot_b
            .correlations()
            .attach_store(PendingStore::new(&tmp.path, "inst"), SystemTime::now())
            .unwrap(),
        1
    );
    let listed = slot_b.correlations().list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].record.state, PendingState::Answered);
    assert!(
        listed[0].reply.is_some(),
        "the answer waits to be collected"
    );
    assert_eq!(
        slot_b
            .correlations()
            .take_answer("q-1")
            .map(|reply| reply.content),
        Some("words of r-1".to_string())
    );
    assert!(
        PendingStore::new(&tmp.path, "inst")
            .list(SystemTime::now())
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
fn fresh_instance_id() -> String {
    Session::default().ensure_mesh_instance_id().to_string()
}

#[cfg(unix)]
fn lock_path(cache_dir: &std::path::Path, id: &str) -> PathBuf {
    mesh_cache_dir(cache_dir).join(format!("{id}.lock"))
}

#[cfg(unix)]
async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        sleep(POLL).await;
    }
}

/// `wait_until` with no deadline of its own, for waits that an outer `timeout`
/// ends so the caller can report what it saw.
#[cfg(unix)]
async fn poll_until(mut condition: impl FnMut() -> bool) {
    while !condition() {
        sleep(POLL).await;
    }
}

fn assert_logged(debugs: &[String], needle: &str) {
    assert!(
        debugs.iter().any(|message| message.contains(needle)),
        "no debug message contains {needle:?}; captured: {debugs:#?}"
    );
}

/// Files `destination` in `peers` from an announce heard at `at`.
fn heard_at(peers: &PeerTable, destination: &str, at: SystemTime) {
    let app_data = AnnounceAppData {
        version: 1,
        display_name: Some("Bea".to_string()),
    }
    .encode()
    .unwrap();
    record_announce(
        peers,
        AnnouncedDestination::without_key(destination, "identity", "name"),
        &app_data,
        1,
        at,
    );
}

/// The heartbeat sweep drops the card-fetch stops of the sessions it ages out of the
/// peer table, and keeps those of the sessions still in it.
#[test]
fn the_heartbeat_sweep_drops_the_card_stops_of_the_sessions_it_ages_out() {
    let tmp = TempDir::new("node-sweep-card-stops");
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let (aged, fresh) = ("a1".repeat(16), "a2".repeat(16));
    heard_at(&peers, &aged, now);
    heard_at(&peers, &fresh, now + PEER_TTL / 2);
    let cadence = CardCadence::default();
    cadence.refused(&aged);
    cadence.refused(&fresh);

    sweep_peers_once(&peers, &cadence, now + PEER_TTL);

    assert!(peers.get(&aged).is_none(), "the sweep aged it out");
    assert!(!cadence.is_refused(&aged));
    assert!(cadence.is_refused(&fresh));
}

/// The periodic write of the peer table may wait on a lock another process holds,
/// so it runs on a blocking thread, never on the thread driving the node's tasks.
#[tokio::test(start_paused = true)]
async fn the_periodic_peer_table_write_runs_off_the_runtime_thread() {
    let tmp = TempDir::new("node-persist-off-runtime");
    let now = SystemTime::now();
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), now).unwrap());
    let propagation_nodes = Arc::new(
        PropagationNodeTable::load(tmp.path.join(PROPAGATION_NODE_TABLE_FILE), now).unwrap(),
    );
    let written_on = Arc::new(parking_lot::Mutex::new(Vec::new()));
    peers.set_persist_hook({
        let written_on = Arc::clone(&written_on);
        move || written_on.lock().push(std::thread::current().id())
    });
    heard_at(&peers, &"a1".repeat(16), now);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(persist_tables_periodically(
        Arc::clone(&peers),
        propagation_nodes,
        cancel.clone(),
    ));

    tokio::time::sleep(Duration::from_secs(PEER_PERSIST_INTERVAL_SECS + 1)).await;
    cancel.cancel();
    task.await.unwrap();

    let written_on = written_on.lock().clone();
    assert_eq!(written_on.len(), 1, "one write of the changed table");
    assert_ne!(written_on[0], std::thread::current().id());
    assert!(tmp.path.join("peers.json").exists());
}

/// The stop's write of the peer table may wait on a lock another process holds, so
/// it runs with the destination let go.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stops_peer_table_write_holds_no_destination_lock() {
    let started = started_runtime("node-stop-persist-unlocked").await;
    let runtime = Arc::clone(&started.runtime);
    let free = Arc::new(parking_lot::Mutex::new(Vec::new()));
    runtime.peers().set_persist_hook({
        let runtime = Arc::downgrade(&runtime);
        let free = Arc::clone(&free);
        move || {
            if let Some(runtime) = runtime.upgrade() {
                free.lock().push(runtime.destination.try_lock().is_ok());
            }
        }
    });
    heard_at(&runtime.peers(), &"a1".repeat(16), SystemTime::now());

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();

    assert_eq!(*free.lock(), [true]);
}

/// Only weak handles reach the node's background tasks, so dropping the last outside
/// Arc frees the runtime with announcing on and no stop.
#[cfg(unix)]
#[tokio::test]
async fn dropping_the_last_runtime_arc_frees_the_runtime() {
    let StartedRuntime {
        runtime,
        session,
        relay_handle,
        tmp,
    } = started_runtime("node-drop-frees-runtime").await;
    assert!(runtime.announce);
    let freed = Arc::downgrade(&runtime);
    drop(runtime);
    wait_until("the runtime to be freed", || freed.strong_count() == 0).await;
    relay_handle.abort();
    drop((session, tmp));
}

/// With announcing off the runtime is freed too, which isolates the announce loop as
/// the strong holder `dropping_the_last_runtime_arc_frees_the_runtime` guards against.
#[cfg(unix)]
#[tokio::test]
async fn dropping_the_last_runtime_arc_frees_the_runtime_with_announcing_off() {
    let StartedRuntime {
        runtime,
        session,
        relay_handle,
        tmp,
    } = started_runtime_with("node-drop-frees-runtime-quiet", |c| c.announce = false).await;
    assert!(!runtime.announce);
    let freed = Arc::downgrade(&runtime);
    drop(runtime);
    wait_until("the runtime to be freed", || freed.strong_count() == 0).await;
    relay_handle.abort();
    drop((session, tmp));
}

#[tokio::test]
async fn persist_tables_writes_the_peer_table_before_the_propagation_node_table() {
    for trigger in [PersistTrigger::Stop, PersistTrigger::Timer] {
        let tmp = TempDir::new("node-persist-order");
        let now = SystemTime::now();
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), now).unwrap());
        let propagation_nodes = Arc::new(
            PropagationNodeTable::load(tmp.path.join(PROPAGATION_NODE_TABLE_FILE), now).unwrap(),
        );
        let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
        peers.set_persist_hook({
            let written = Arc::clone(&written);
            move || written.lock().push("peers")
        });
        propagation_nodes.set_persist_hook({
            let written = Arc::clone(&written);
            move || written.lock().push("nodes")
        });
        heard_at(&peers, &"a1".repeat(16), now);
        propagation_nodes.observe(crate::mesh::test_support::node(true), 1, now);

        persist_tables(&peers, &propagation_nodes, trigger).await;

        assert_eq!(*written.lock(), ["peers", "nodes"]);
    }
}

#[tokio::test]
async fn persist_tables_warns_of_a_failed_peer_table_write_in_the_triggers_words() {
    install_log_collector();
    for (trigger, prefix) in [
        (
            PersistTrigger::Stop,
            "Failed to persist the mesh peer table on stop: ",
        ),
        (
            PersistTrigger::Timer,
            "Failed to persist the mesh peer table: ",
        ),
    ] {
        let tmp = TempDir::new("node-persist-refused");
        let now = SystemTime::now();
        let path = tmp.path.join("peers.json");
        let peers = Arc::new(PeerTable::load(path.clone(), now).unwrap());
        heard_at(&peers, &"a1".repeat(16), now);
        let newer = crate::mesh::peers::PEER_TABLE_VERSION + 1;
        std::fs::write(&path, format!("{{\"version\": {newer}, \"peers\": []}}")).unwrap();

        persist_tables(&peers, &Arc::new(PropagationNodeTable::new()), trigger).await;

        let expected = format!(
            "{prefix}Mesh table of seen sessions '{}' is version {newer} ",
            path.display()
        );
        let warned = warn_snapshot();
        assert!(
            warned.iter().any(|message| message.starts_with(&expected)),
            "no warning starts {expected:?}: {warned:#?}"
        );
    }
}

/// A write that panics is reported as unfinished rather than taking the caller down.
#[tokio::test]
async fn persist_tables_warns_of_an_unfinished_peer_table_write_in_the_triggers_words() {
    install_log_collector();
    for (trigger, prefix, cause) in [
        (
            PersistTrigger::Stop,
            "Mesh peer table write on stop did not finish: ",
            "the peer table write broke during a stop",
        ),
        (
            PersistTrigger::Timer,
            "Mesh peer table write did not finish: ",
            "the peer table write broke on the timer",
        ),
    ] {
        let tmp = TempDir::new("node-persist-unfinished");
        let now = SystemTime::now();
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), now).unwrap());
        peers.set_persist_hook(move || panic!("{cause}"));
        heard_at(&peers, &"a1".repeat(16), now);

        persist_tables(&peers, &Arc::new(PropagationNodeTable::new()), trigger).await;

        let warned = warn_snapshot();
        assert!(
            warned
                .iter()
                .any(|message| message.starts_with(prefix) && message.contains(cause)),
            "no warning starts {prefix:?} naming {cause:?}: {warned:#?}"
        );
    }
}

#[test]
fn record_announce_and_sweep_log_peer_lifecycle() {
    install_log_collector();
    let tmp = TempDir::new("node-log-peers");
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let coyote_hash = "log-lifecycle-coyote-peer";
    let other_hash = "log-lifecycle-other-app";
    let app_data = AnnounceAppData {
        version: 1,
        display_name: Some("Bea".to_string()),
    }
    .encode()
    .unwrap();

    let added = record_announce(
        &peers,
        AnnouncedDestination::without_key(coyote_hash, "identity", "name"),
        &app_data,
        2,
        now,
    );
    let ignored = record_announce(
        &peers,
        AnnouncedDestination::without_key(other_hash, "identity", "name"),
        b"LXMF\x00\x01",
        1,
        now,
    );
    let aged_out = peers.sweep(now + PEER_TTL);
    log_aged_out_peers(&aged_out);

    assert_eq!(added.map(|filed| filed.change), Some(PeerChange::Added));
    assert_eq!(ignored, None);
    assert_eq!(aged_out, vec![coyote_hash.to_string()]);
    let debugs = debug_snapshot();
    let (coyote8, other8) = (short(coyote_hash), short(other_hash));
    assert_logged(
        &debugs,
        &format!("Received mesh announce from {coyote8} (2 hops, protocol version 1)"),
    );
    assert_logged(&debugs, &format!("Added mesh peer {coyote8}"));
    assert_logged(
        &debugs,
        &format!("Ignored announce from {other8} (1 hops): not a Coyote node"),
    );
    assert_logged(&debugs, &format!("Aged out mesh peer {coyote8}"));
    assert!(
        debugs
            .iter()
            .all(|message| !message.contains(coyote_hash) && !message.contains(other_hash)),
        "a log line carries a full hash: {debugs:#?}"
    );
}

#[test]
fn record_announce_keeps_an_emoji_name_with_its_presentation_selector() {
    let tmp = TempDir::new("node-emoji-name");
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let name = "Alex \u{2764}\u{FE0F}";
    let app_data = AnnounceAppData {
        version: 1,
        display_name: Some(name.to_string()),
    }
    .encode()
    .unwrap();

    let change = record_announce(
        &peers,
        AnnouncedDestination::without_key("emoji-peer", "identity", "name"),
        &app_data,
        1,
        now,
    );

    assert_eq!(change.map(|filed| filed.change), Some(PeerChange::Added));
    let recorded = peers.snapshot();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].display_name.as_deref(), Some(name));
}

/// A table this version wrote before keys were kept loads with no key, and the next
/// announce filed through `record_announce` fills it in without a version change.
#[test]
fn a_table_without_keys_loads_and_the_next_announce_fills_the_key() {
    let tmp = TempDir::new("node-peer-key-fill");
    let path = tmp.path.join("peers.json");
    let now = SystemTime::now();
    let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
    let name = session_destination_name("instance");
    let name_hash = <[u8; NAME_HASH_LEN]>::try_from(name.as_name_hash_slice()).unwrap();
    let announced = || AnnouncedDestination {
        destination_hash: destination_address(&name_hash, &identity.address_hash).to_hex_string(),
        identity_hash: identity.address_hash.to_hex_string(),
        name_hash: hex_lower(&name_hash),
        public_key: Some(identity.to_hex_string()),
    };
    let destination = announced().destination_hash;
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: Some("Ada".to_string()),
    }
    .encode()
    .unwrap();
    let writer = PeerTable::load(path.clone(), now).unwrap();
    record_announce(&writer, announced(), &app_data, 1, now).unwrap();
    writer.persist_if_dirty().unwrap();
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["peers"][0]
        .as_object_mut()
        .unwrap()
        .remove("public_key");
    assert_eq!(
        file["version"],
        serde_json::json!(crate::mesh::peers::PEER_TABLE_VERSION)
    );
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

    let table = PeerTable::load(path.clone(), now).unwrap();
    let row = table.get(&destination).unwrap();
    assert_eq!(row.public_key, None);
    assert!(row.verified_destination().is_none());

    let later = now + Duration::from_secs(60);
    let change = record_announce(&table, announced(), &app_data, 1, later);
    assert_eq!(
        change.map(|filed| filed.change),
        Some(PeerChange::Refreshed)
    );
    table.persist_if_dirty().unwrap();

    let row = PeerTable::load(path, now)
        .unwrap()
        .get(&destination)
        .unwrap();
    assert_eq!(row.public_key, Some(identity.to_hex_string()));
    let desc = row
        .verified_destination()
        .expect("the announced key verifies");
    assert_eq!(desc.address_hash.to_hex_string(), destination);
}

#[test]
fn filing_an_announce_fires_peer_discovered_for_untrusted_and_incompatible_peers_alike() {
    let tmp = TempDir::new("node-announce-hook");
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let (trust, _trust_dir) = TrustList::default().open("node-announce-hook-trust");
    let hooks = MeshHooks::default();
    let sink = RecordingHookSink::attach(&hooks);
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let newer = MESH_PROTOCOL_VERSION + 1;
    let app_data = AnnounceAppData {
        version: newer,
        display_name: Some("Bea".to_string()),
    }
    .encode()
    .unwrap();
    let destination = "ab".repeat(16);
    let identity = "cd".repeat(16);

    let change = filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &app_data,
        3,
        now,
    );
    assert_eq!(change, Some(PeerChange::Added));
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(destination.as_str())
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
        Some(identity.as_str())
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_PEER_NAME"), Some("Bea"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_HOPS"), Some("3"));
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_PROTOCOL_VERSION"),
        Some(newer.to_string().as_str())
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_COMPATIBLE"),
        Some("false")
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_FIRST_SEEN"), Some("true"));

    let change = filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &app_data,
        3,
        now + Duration::from_secs(1),
    );
    assert_eq!(change, Some(PeerChange::Refreshed));
    assert!(
        sink.drain().is_empty(),
        "a refresh that changes nothing visible fires nothing"
    );

    let change = filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &app_data,
        2,
        now + Duration::from_secs(2),
    );
    assert_eq!(change, Some(PeerChange::Refreshed));
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(env_value(&envs, "COYOTE_MESH_FIRST_SEEN"), Some("false"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_HOPS"), Some("2"));

    let renamed = AnnounceAppData {
        version: newer,
        display_name: Some("Beatrix".to_string()),
    }
    .encode()
    .unwrap();
    filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &renamed,
        2,
        now + Duration::from_secs(3),
    );
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(env_value(&envs, "COYOTE_MESH_PEER_NAME"), Some("Beatrix"));

    filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &renamed,
        2,
        now + Duration::from_secs(4),
    );
    assert!(sink.drain().is_empty());

    filer.file(
        AnnouncedDestination::without_key(destination.clone(), identity.clone(), "ef".repeat(10)),
        &renamed,
        2,
        now + Duration::from_secs(3 + HEARTBEAT_SECS),
    );
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_FIRST_SEEN"),
        Some("false"),
        "a heartbeat after the last fire an unchanged peer fires again"
    );

    let ignored = filer.file(
        AnnouncedDestination::without_key("12".repeat(16), identity, "ef".repeat(10)),
        b"LXMF\x00\x01",
        1,
        now,
    );
    assert_eq!(ignored, None);
    assert!(
        sink.drain().is_empty(),
        "a non-Coyote announce fires nothing"
    );
}

/// A path response a relay answers from a copy it stored, for a row this run holds no
/// emission for, as after a restart, follows the route but is no presence: a farewell
/// the instance sent after that copy was made, fetched later, still marks it left.
#[test]
fn a_path_response_from_a_stored_copy_is_no_presence_for_a_fetched_farewell() {
    let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000 + secs);
    let origin = OriginName([0x5f_u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let identity = TransportIdentity::new_from_rand(OsRng);
    let a_hex = identity.address_hash().to_hex_string();
    let a_destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: Some("Ada".to_string()),
    }
    .encode()
    .unwrap();
    let tmp = TempDir::new("node-stored-copy-presence");
    let peers = PeerTable::load(tmp.path.join("peers.json"), at(1_000)).unwrap();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&a_destination, &a_hex)
        .open("node-stored-copy-presence-trust");
    let hooks = MeshHooks::default();
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let announced = || {
        AnnouncedDestination::without_key(a_destination.clone(), a_hex.clone(), name_hex.clone())
    };

    assert_eq!(
        filer.file(announced(), &app_data, 2, at(2_000)),
        Some(PeerChange::Added),
        "the row is held from before this run's announce times"
    );
    assert_eq!(
        filer.file_stamped(
            announced(),
            &app_data,
            3,
            true,
            AnnounceStamp {
                emitted: 1_790_000_000 + 1_900
            },
            at(3_000)
        ),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(
        peers.mark_left(&a_destination, FarewellTime::Stamped(at(2_500))),
        LeftMark::Marked,
        "the stored copy, though it arrived later, is no presence"
    );
}

/// The announce receiver's filing of a stamp it has filed before, as a relay replays
/// its stored copy in answer to a path request, after the instance's farewell marked
/// it left: the route follows it, but the mark, `last_seen`, the trust list's sighting
/// and the latest presence stay, and nothing fires. A later stamp lifts the mark.
#[test]
fn a_replayed_announce_stamp_files_route_facts_only_and_keeps_the_left_mark() {
    let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000 + secs);
    let origin = OriginName([0x5e_u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let identity = TransportIdentity::new_from_rand(OsRng);
    let a_hex = identity.address_hash().to_hex_string();
    let a_destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: Some("Ada".to_string()),
    }
    .encode()
    .unwrap();
    let tmp = TempDir::new("node-replayed-stamp");
    let peers = PeerTable::load(tmp.path.join("peers.json"), at(1_000)).unwrap();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&a_destination, &a_hex)
        .open("node-replayed-stamp-trust");
    let hooks = MeshHooks::default();
    let sink = RecordingHookSink::attach(&hooks);
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let announced = || {
        AnnouncedDestination::without_key(a_destination.clone(), a_hex.clone(), name_hex.clone())
    };
    let stamp_at = |secs: u64| AnnounceStamp {
        emitted: 1_790_000_000 + secs,
    };
    let trust_seen = || {
        trust
            .records()
            .into_iter()
            .find(|record| record.hash == a_destination)
            .expect("the trusted record is listed")
            .last_seen_at
    };

    let heard = stamp_at(2_000);
    assert_eq!(
        filer.file_stamped(announced(), &app_data, 2, false, heard, at(2_000)),
        Some(PeerChange::Added)
    );
    sink.drain();
    let left = at(2_010);
    assert_eq!(
        peers.mark_left(&a_destination, FarewellTime::Stamped(left)),
        LeftMark::Marked
    );

    for path_response in [true, false] {
        assert_eq!(
            filer.file_stamped(announced(), &app_data, 4, path_response, heard, at(2_100)),
            None,
            "a replay is no sighting"
        );
    }
    let row = peers.get(&a_destination).unwrap();
    assert_eq!(row.left_at, Some(left), "a replay does not lift the mark");
    assert_eq!(row.last_seen, at(2_000));
    assert_eq!(trust_seen(), at(2_000));
    assert!(sink.drain().is_empty(), "a replay fires nothing");
    assert!(peers.clear_left(&a_destination));
    assert_eq!(
        peers.mark_left(&a_destination, FarewellTime::Stamped(at(2_050))),
        LeftMark::Marked,
        "a replayed path response records no presence"
    );

    assert_eq!(
        filer.file_stamped(announced(), &app_data, 4, false, stamp_at(2_200), at(2_200)),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(peers.get(&a_destination).unwrap().left_at, None);
}

/// A trusted row heard from a plain announce emitted and received at `at(2_000)`, then
/// marked left by a farewell stamped `at(LEFT_SECS)`.
struct LeftRow {
    peers: PeerTable,
    trust: Arc<TrustStore>,
    hooks: MeshHooks,
    sink: Arc<RecordingHookSink>,
    destination: String,
    identity_hex: String,
    name_hex: String,
    app_data: Vec<u8>,
    _dirs: (TempDir, TempDir),
}

impl LeftRow {
    const LEFT_SECS: u64 = 2_010;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000 + secs)
    }

    fn new(tag: &str) -> Self {
        let origin = OriginName([0x5d_u8; NAME_HASH_LEN]);
        let identity = TransportIdentity::new_from_rand(OsRng);
        let identity_hex = identity.address_hash().to_hex_string();
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let app_data = AnnounceAppData {
            version: MESH_PROTOCOL_VERSION,
            display_name: Some("Ada".to_string()),
        }
        .encode()
        .unwrap();
        let tmp = TempDir::new(tag);
        let peers = PeerTable::load(tmp.path.join("peers.json"), Self::at(1_000)).unwrap();
        let (trust, trust_dir) = TrustList::default()
            .destination(&destination, &identity_hex)
            .open(&format!("{tag}-trust"));
        let hooks = MeshHooks::default();
        let sink = RecordingHookSink::attach(&hooks);
        let row = Self {
            peers,
            trust,
            hooks,
            sink,
            destination,
            identity_hex,
            name_hex: hex_lower(&origin.0),
            app_data,
            _dirs: (tmp, trust_dir),
        };
        assert_eq!(
            row.file_stamped(2, false, 2_000, 2_000),
            Some(PeerChange::Added)
        );
        row.sink.drain();
        assert_eq!(
            row.peers.mark_left(
                &row.destination,
                FarewellTime::Stamped(Self::at(Self::LEFT_SECS))
            ),
            LeftMark::Marked
        );
        row
    }

    fn file_stamped(
        &self,
        hops: u8,
        path_response: bool,
        emitted_secs: u64,
        received_secs: u64,
    ) -> Option<PeerChange> {
        let mut filer = AnnounceFiler {
            peers: &self.peers,
            trust: &self.trust,
            hooks: &self.hooks,
            throttle: DiscoveredThrottle::default(),
        };
        filer.file_stamped(
            AnnouncedDestination::without_key(
                self.destination.clone(),
                self.identity_hex.clone(),
                self.name_hex.clone(),
            ),
            &self.app_data,
            hops,
            path_response,
            AnnounceStamp {
                emitted: 1_790_000_000 + emitted_secs,
            },
            Self::at(received_secs),
        )
    }

    fn trust_seen(&self) -> SystemTime {
        self.trust
            .records()
            .into_iter()
            .find(|record| record.hash == self.destination)
            .expect("the trusted record is listed")
            .last_seen_at
    }
}

/// A plain announce the instance made no later than its farewell, as a relay forwards
/// one on its retransmit delay, arrives after the mark: the route follows it, while
/// the mark, `last_seen` and the trust list's sighting stay, nothing fires and no
/// presence is recorded.
#[test]
fn a_plain_announce_made_by_the_farewell_follows_the_route_and_keeps_the_left_mark() {
    let row = LeftRow::new("node-announce-before-farewell");
    for emitted in [2_008, LeftRow::LEFT_SECS] {
        assert_eq!(
            row.file_stamped(4, false, emitted, 2_011),
            Some(PeerChange::Refreshed)
        );
        let record = row.peers.get(&row.destination).unwrap();
        assert_eq!(
            record.left_at,
            Some(LeftRow::at(LeftRow::LEFT_SECS)),
            "an announce emitted at {emitted} keeps the mark"
        );
        assert_eq!(record.last_seen, LeftRow::at(2_000));
    }
    assert_eq!(row.trust_seen(), LeftRow::at(2_000));
    assert!(row.sink.drain().is_empty(), "nothing fires");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(
        row.peers
            .mark_left(&row.destination, FarewellTime::Stamped(LeftRow::at(2_011))),
        LeftMark::Marked,
        "neither announce is presence"
    );
}

/// A path response made before the farewell, though it arrives after it, follows the
/// route and is no presence.
#[test]
fn a_path_response_made_before_the_farewell_follows_the_route_and_is_no_presence() {
    let row = LeftRow::new("node-path-response-before-farewell");
    assert_eq!(
        row.file_stamped(4, true, 2_008, 2_011),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(LeftRow::LEFT_SECS)));
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(
        row.peers
            .mark_left(&row.destination, FarewellTime::Stamped(LeftRow::at(2_011))),
        LeftMark::Marked,
        "the response is no presence"
    );
}

#[test]
fn an_announce_made_after_the_farewell_lifts_the_left_mark() {
    let row = LeftRow::new("node-announce-after-farewell");
    assert_eq!(
        row.file_stamped(4, false, LeftRow::LEFT_SECS + 1, 2_011),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, None);
    assert_eq!(record.last_seen, LeftRow::at(2_011));
}

/// A path response emitted after the latest announce this run holds is a sighting at
/// its receipt, even when it beats the plain announce it copies: that plain copy, no
/// older than the newest emission held, is a sighting too.
#[test]
fn a_path_response_newer_than_the_latest_announce_is_a_sighting_before_its_plain_copy() {
    let row = LeftRow::new("node-path-response-first");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(
        row.file_stamped(4, true, 2_050, 2_051),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(
        row.peers.get(&row.destination).unwrap().last_seen,
        LeftRow::at(2_051)
    );
    assert_eq!(
        row.file_stamped(4, false, 2_050, 2_052),
        Some(PeerChange::Refreshed),
        "the plain copy is a sighting"
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.last_seen, LeftRow::at(2_052));
    assert_eq!(row.trust_seen(), LeftRow::at(2_052));
}

/// A path response no newer than the latest announce this run holds, as a hub answers
/// from its store, is no sighting and reads `None`: the left mark, `last_seen` and the
/// trust list's sighting stay, while the route follows it.
#[test]
fn a_path_response_no_newer_than_the_latest_announce_is_no_sighting() {
    let row = LeftRow::new("node-path-response-hub-replay");
    assert_eq!(row.file_stamped(4, true, 1_990, 2_100), None);
    assert_eq!(
        row.peers.get(&row.destination).unwrap().left_at,
        Some(LeftRow::at(LeftRow::LEFT_SECS))
    );
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(row.file_stamped(5, true, 2_000, 2_100), None);
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.last_seen, LeftRow::at(2_000));
    assert_eq!(row.trust_seen(), LeftRow::at(2_000));
}

/// After a restart the table holds no announce time for a row, so a path response,
/// however new, is no sighting.
#[test]
fn a_path_response_for_a_row_loaded_from_disk_is_no_sighting() {
    let row = LeftRow::new("node-path-response-restart");
    assert!(row.peers.clear_left(&row.destination));
    row.peers.persist_if_dirty().unwrap();
    let path = row._dirs.0.path.join("peers.json");
    let restarted = LeftRow {
        peers: PeerTable::load(path, LeftRow::at(2_100)).unwrap(),
        ..row
    };
    assert_eq!(
        restarted.file_stamped(4, true, 2_100, 2_100),
        Some(PeerChange::Refreshed)
    );
    let record = restarted.peers.get(&restarted.destination).unwrap();
    assert_eq!(record.last_seen, LeftRow::at(2_000));
    assert_eq!(restarted.trust_seen(), LeftRow::at(2_000));
}

/// A path response newer than the latest announce lifts a left mark only when made
/// after the farewell: one emitted in the farewell's second keeps the mark and
/// `last_seen`, one emitted after it lifts the mark and is a sighting.
#[test]
fn a_newer_path_response_lifts_the_left_mark_only_when_made_after_the_farewell() {
    let row = LeftRow::new("node-path-response-after-farewell");
    assert_eq!(
        row.file_stamped(4, true, LeftRow::LEFT_SECS, 2_012),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(LeftRow::LEFT_SECS)));
    assert_eq!(record.last_seen, LeftRow::at(2_000));

    assert_eq!(
        row.file_stamped(5, true, LeftRow::LEFT_SECS + 1, 2_013),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, None);
    assert_eq!(record.last_seen, LeftRow::at(2_013));
    assert_eq!(row.trust_seen(), LeftRow::at(2_013));
}

/// A path response that is not presence neither moves `last_seen` nor lifts the mark,
/// and keeps nothing alive: the row is swept `PEER_TTL` after its last sighting though
/// the response came later. A plain announce made after the farewell moves `last_seen`
/// and lifts the mark.
#[test]
fn a_path_response_that_is_not_presence_neither_moves_last_seen_nor_keeps_the_row_alive() {
    let row = LeftRow::new("node-path-response-ages-out");
    let late = 2_000 + PEER_TTL.as_secs() - 60;
    assert_eq!(
        row.file_stamped(4, true, 2_005, late),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(LeftRow::LEFT_SECS)));
    assert_eq!(record.last_seen, LeftRow::at(2_000));
    assert_eq!(
        row.peers.sweep(LeftRow::at(2_000) + PEER_TTL),
        [row.destination.as_str()]
    );

    let returned = LeftRow::new("node-plain-announce-returns");
    assert_eq!(
        returned.file_stamped(4, false, LeftRow::LEFT_SECS + 1, 2_011),
        Some(PeerChange::Refreshed)
    );
    let record = returned.peers.get(&returned.destination).unwrap();
    assert_eq!(record.left_at, None);
    assert_eq!(record.last_seen, LeftRow::at(2_011));
}

/// `row` written out and loaded again, as a restart leaves it: the rows and their
/// marks are back, nothing this run heard of their announces is.
fn restarted(row: LeftRow, now_secs: u64) -> LeftRow {
    row.peers.persist_if_dirty().unwrap();
    let path = row._dirs.0.path.join("peers.json");
    LeftRow {
        peers: PeerTable::load(path, LeftRow::at(now_secs)).unwrap(),
        ..row
    }
}

/// After a restart a path response follows the route only, and the plain copy of the
/// same announce that arrives after it is a sighting: it moves `last_seen` and lifts
/// the left mark.
#[test]
fn after_a_restart_the_plain_copy_of_a_followed_path_response_is_a_sighting() {
    let row = restarted(LeftRow::new("node-restart-plain-copy"), 2_100);
    assert_eq!(
        row.file_stamped(4, true, 2_100, 2_100),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(LeftRow::LEFT_SECS)));
    assert_eq!(record.last_seen, LeftRow::at(2_000));

    assert_eq!(
        row.file_stamped(4, false, 2_100, 2_101),
        Some(PeerChange::Refreshed),
        "the plain copy is a sighting"
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, None, "the plain copy lifts the mark");
    assert_eq!(record.last_seen, LeftRow::at(2_101));
    assert_eq!(row.trust_seen(), LeftRow::at(2_101));
}

/// A path response no newer than the latest announce is no presence, however close to
/// now its emission reads: a farewell that arrives after the row's `last_seen` marks
/// the row though the response came later.
#[test]
fn a_path_response_no_newer_than_the_latest_announce_is_no_presence_however_recent() {
    let row = LeftRow::new("node-recent-path-response");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(row.file_stamped(4, true, 2_000, 2_005), None);
    assert_eq!(
        row.peers.get(&row.destination).unwrap().last_seen,
        LeftRow::at(2_000)
    );
    assert_eq!(
        row.peers
            .mark_left(&row.destination, FarewellTime::Arrived(LeftRow::at(2_003))),
        LeftMark::Marked
    );
}

/// A stamped farewell held this run against an announce time is ordered against that
/// emission alone: sent after it, it marks the row though a request over a live link
/// was heard later.
#[test]
fn a_stamped_farewell_sent_after_the_latest_emission_marks_the_row_despite_a_later_request() {
    let row = LeftRow::new("node-stamped-after-latest");
    assert!(row.peers.clear_left(&row.destination));
    row.peers
        .note_presence(&row.destination, LeftRow::at(2_100));
    assert_eq!(
        row.peers
            .mark_left(&row.destination, FarewellTime::Stamped(LeftRow::at(2_050))),
        LeftMark::Marked
    );
    assert_eq!(
        row.peers.get(&row.destination).unwrap().left_at,
        Some(LeftRow::at(2_050))
    );
}

/// A plain announce emitted before the newest one this run holds is a stored copy:
/// it moves neither `last_seen` nor the trust list's sighting, and is no sighting.
#[test]
fn a_plain_announce_older_than_the_latest_is_no_sighting() {
    let row = LeftRow::new("node-older-plain");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(row.file_stamped(4, false, 1_990, 2_100), None);
    assert_eq!(
        row.peers.get(&row.destination).unwrap().last_seen,
        LeftRow::at(2_000)
    );
    assert_eq!(row.trust_seen(), LeftRow::at(2_000));
}

/// A path response emitted no later than the newest emission this run holds is a copy
/// of one already heard: it reads `None`, so the callers start nothing they start for a
/// filed announce.
#[test]
fn a_path_response_no_newer_than_the_latest_reads_none() {
    let row = LeftRow::new("node-older-path");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(row.file_stamped(4, true, 1_990, 2_100), None);
    assert_eq!(row.file_stamped(4, true, 2_000, 2_100), None);
    assert_eq!(
        row.peers.get(&row.destination).unwrap().last_seen,
        LeftRow::at(2_000)
    );
}

/// A row marked left by a farewell timed earlier than the newest emission held, as a
/// farewell timed by this node's clock reads when the instance's clock runs ahead,
/// still takes a repeat of that emission as a copy already heard: either kind reads
/// `None`, keeps the mark and `last_seen`, and fires nothing.
#[test]
fn a_repeat_on_a_row_left_before_its_newest_emission_reads_none_and_keeps_the_mark() {
    let row = LeftRow::new("node-left-before-latest");
    assert!(row.peers.clear_left(&row.destination));
    assert_eq!(
        row.file_stamped(4, false, 3_000, 2_020),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(
        row.peers
            .mark_left(&row.destination, FarewellTime::Arrived(LeftRow::at(2_030))),
        LeftMark::Marked
    );
    row.sink.drain();

    for path_response in [false, true] {
        assert_eq!(
            row.file_stamped(4, path_response, 3_000, 2_040),
            None,
            "a repeat of the newest emission is no sighting"
        );
    }
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(2_030)));
    assert_eq!(record.last_seen, LeftRow::at(2_020));
    assert_eq!(row.trust_seen(), LeftRow::at(2_020));
    assert!(row.sink.drain().is_empty(), "a repeat fires nothing");
}

/// An announce is weighed against the farewell as both stand: one emitted no later
/// than `left_at` keeps the mark, however far behind the instance's clock its earlier
/// announces read.
#[test]
fn an_announce_emitted_by_the_farewell_keeps_the_mark_whatever_the_clocks_differ_by() {
    let row = restarted(LeftRow::new("node-left-no-offset"), 2_040);
    assert_eq!(
        row.file_stamped(4, false, 2_008, 2_040),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(
        row.file_stamped(5, false, 2_009, 2_041),
        Some(PeerChange::Refreshed)
    );
    let record = row.peers.get(&row.destination).unwrap();
    assert_eq!(record.left_at, Some(LeftRow::at(LeftRow::LEFT_SECS)));
    assert_eq!(record.last_seen, LeftRow::at(2_000));
}

#[cfg(unix)]
#[derive(Default)]
struct ReturnCounter(AtomicUsize);

#[cfg(unix)]
impl PeerSurface for ReturnCounter {
    fn admit_peer_message(&self, _request: &PeerAdmission) -> Result<(), PeerRefusal> {
        Ok(())
    }

    fn deliver_peer(&self, _message: PeerMessage) {}

    fn file_peer(&self, _message: PeerMessage) {}

    fn note_farewell(&self, _farewell: Farewell) {}

    fn note_return(&self, _destination: &str) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn local_destination(&self) -> Option<String> {
        None
    }
}

/// A `receive_announces` over a peer table of its own, fed from a channel the test
/// owns. The table holds the stub filed from `heard`, then marked left `LEFT_AFTER`
/// seconds past that announce's emission.
#[cfg(unix)]
struct LeftReceiver {
    peers: Arc<PeerTable>,
    announces: broadcast::Sender<AnnounceEvent>,
    heard: AnnounceEvent,
    destination: String,
    _stop: tokio_util::sync::DropGuard,
    _dirs: (TempDir, TempDir),
}

#[cfg(unix)]
impl LeftReceiver {
    const LEFT_AFTER: u64 = 20;

    async fn start(
        tag: &str,
        runtime: &Arc<MeshRuntime>,
        heard: &AnnounceEvent,
        identity_hex: &str,
    ) -> Self {
        let destination = heard
            .destination
            .lock()
            .await
            .desc
            .address_hash
            .to_hex_string();
        let tmp = TempDir::new(tag);
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let (trust, trust_dir) = TrustList::default()
            .destination(&destination, identity_hex)
            .open(&format!("{tag}-trust"));
        let (announces, receiver) = broadcast::channel(8);
        let cancel = CancellationToken::new();
        tokio::spawn(receive_announces(
            receiver,
            peers.clone(),
            trust,
            runtime.propagation_nodes(),
            MeshHooks::default(),
            Arc::downgrade(runtime),
            cancel.clone(),
        ));
        assert!(announces.send(heard.clone()).is_ok());
        wait_until("the receiver to file the stub", || {
            peers.get(&destination).is_some()
        })
        .await;
        let left_at =
            SystemTime::UNIX_EPOCH + Duration::from_secs(heard.emitted + Self::LEFT_AFTER);
        assert_eq!(
            peers.mark_left(&destination, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        Self {
            peers,
            announces,
            heard: heard.clone(),
            destination,
            _stop: cancel.drop_guard(),
            _dirs: (tmp, trust_dir),
        }
    }

    fn row(&self) -> PeerRecord {
        self.peers.get(&self.destination).unwrap()
    }

    /// Sends an announce emitted `secs` past `heard` for each entry, as a path response
    /// when `is_path_response`, and waits until the last one's emission is noted. The
    /// receiver handles one announce at a time, so every earlier one has then run to
    /// its end, `note_return` included.
    async fn announce(&self, emissions: [u64; 2], is_path_response: bool) {
        for secs in emissions {
            let mut event = self.heard.clone();
            event.emitted = self.heard.emitted + secs;
            event.is_path_response = is_path_response;
            assert!(self.announces.send(event).is_ok());
        }
        let last_emitted = self.heard.emitted + emissions[1];
        wait_until("the receiver to file the last announce", || {
            self.peers.latest_emitted(&self.destination) == Some(last_emitted)
        })
        .await;
    }
}

/// A runtime on a stub peer with a `ReturnCounter` attached as its peer surface, and
/// the stub's announce as its transport heard it.
#[cfg(unix)]
async fn hear_with_return_counter(
    tag: &str,
) -> (PeerStub, StartedRuntime, Arc<ReturnCounter>, AnnounceEvent) {
    let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on(tag, stub.port()).await;
    let runtime = started.runtime.clone();
    let counter = Arc::new(ReturnCounter::default());
    let surface: Arc<dyn PeerSurface> = counter.clone();
    runtime.attach_peer_surface(Arc::downgrade(&surface));
    let mut announces = runtime
        .transport_handle()
        .await
        .unwrap()
        .recv_announces()
        .await;
    let to = stub.destination_hex();
    stub.announce(Some("Stub")).await;
    stub.wait_to_be_filed(&runtime.peers(), &to).await;
    let heard = loop {
        let event = timeout(INTEROP_TIMEOUT, announces.recv())
            .await
            .expect("the stub's announce reaches the transport")
            .unwrap();
        if event
            .destination
            .lock()
            .await
            .desc
            .address_hash
            .to_hex_string()
            == to
        {
            break event;
        }
    };
    (stub, started, counter, heard)
}

/// `receive_announces` names a return only when the announce lifted the mark: a fresh
/// plain announce made before the farewell, though delivered after it, keeps the row
/// left and tells the surface nothing, while one made after it lifts the mark and is
/// named once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_announce_made_before_the_farewell_names_no_return() {
    let (stub, started, counter, heard) = hear_with_return_counter("node-return").await;
    let runtime = started.runtime.clone();

    let before =
        LeftReceiver::start("node-return-before", &runtime, &heard, &stub.identity_hex()).await;
    let last_seen = before.row().last_seen;
    before.announce([15, 18], false).await;
    let row = before.row();
    assert!(
        row.left_at.is_some(),
        "an announce made before the farewell keeps the mark"
    );
    assert_eq!(row.last_seen, last_seen);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0, "no return is named");

    let after =
        LeftReceiver::start("node-return-after", &runtime, &heard, &stub.identity_hex()).await;
    after.announce([30, 31], false).await;
    assert_eq!(after.row().left_at, None);
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        1,
        "the return is named once"
    );

    runtime.shutdown().await.unwrap();
    stub.stop().await;
}

/// A path response names a return as a plain announce does once it lifts the mark: one
/// no newer than the latest announce, or newer but made before the farewell, keeps the
/// row left and tells the surface nothing, while one newer than the latest announce and
/// made after the farewell lifts the mark and is named once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_response_names_a_return_only_when_it_lifts_the_mark() {
    let (stub, started, counter, heard) = hear_with_return_counter("node-path-return").await;
    let runtime = started.runtime.clone();

    let before = LeftReceiver::start(
        "node-path-return-before",
        &runtime,
        &heard,
        &stub.identity_hex(),
    )
    .await;
    let last_seen = before.row().last_seen;
    before.announce([0, 18], true).await;
    let row = before.row();
    assert!(
        row.left_at.is_some(),
        "neither path response lifts the mark"
    );
    assert_eq!(row.last_seen, last_seen);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0, "no return is named");

    let after = LeftReceiver::start(
        "node-path-return-after",
        &runtime,
        &heard,
        &stub.identity_hex(),
    )
    .await;
    after.announce([30, 31], true).await;
    assert_eq!(after.row().left_at, None);
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        1,
        "the return is named once"
    );

    runtime.shutdown().await.unwrap();
    stub.stop().await;
}

/// An announce that only follows the route says where a known peer is, not that it is
/// alive: the row's route facts follow it, its `last_seen` and the trust list's
/// sighting do not, and no discovery fires. A plain announce after it is a sighting
/// again, a destination without a row files as a first sighting, and a rotated key
/// seen in a followed announce is still noted.
#[test]
fn a_path_response_for_a_known_row_refreshes_its_route_but_not_its_liveness() {
    // Past the trust list's own `last_seen_at`, so the sighting overlay is what is read.
    let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000 + secs);
    let origin = OriginName([0x5d_u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let derive = || {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let hex = identity.address_hash().to_hex_string();
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        (hex, destination)
    };
    let (a_hex, a_destination) = derive();
    let (b_hex, b_destination) = derive();
    let (c_hex, c_destination) = derive();
    let app_data = |name: &str| {
        AnnounceAppData {
            version: MESH_PROTOCOL_VERSION,
            display_name: Some(name.to_string()),
        }
        .encode()
        .unwrap()
    };
    let tmp = TempDir::new("node-path-response");
    let peers = PeerTable::load(tmp.path.join("peers.json"), at(1_000)).unwrap();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&a_destination, &a_hex)
        .open("node-path-response-trust");
    let hooks = MeshHooks::default();
    let sink = RecordingHookSink::attach(&hooks);
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let trust_seen = |destination: &str| {
        trust
            .records()
            .into_iter()
            .find(|record| record.hash == destination)
            .expect("the trusted record is listed")
            .last_seen_at
    };

    let heard_at = at(2_000);
    let change = filer.file(
        AnnouncedDestination::without_key(a_destination.clone(), a_hex.clone(), name_hex.clone()),
        &app_data("Ada"),
        2,
        heard_at,
    );
    assert_eq!(change, Some(PeerChange::Added));
    one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(trust_seen(&a_destination), heard_at);

    let responded_at = at(2_100);
    let change = filer.follow_or_file(
        AnnouncedDestination::without_key(a_destination.clone(), a_hex.clone(), name_hex.clone()),
        &app_data("Ada"),
        4,
        responded_at,
    );
    assert_eq!(change, Some((PeerChange::Refreshed, false)));
    let row = peers.get(&a_destination).unwrap();
    assert_eq!(row.last_seen, heard_at, "a path response is not a sighting");
    assert_eq!(row.first_seen, heard_at);
    assert!(
        sink.drain().is_empty(),
        "a path response fires no discovery"
    );
    assert_eq!(trust_seen(&a_destination), heard_at);

    let announced_at = at(2_200);
    let change = filer.file(
        AnnouncedDestination::without_key(a_destination.clone(), a_hex.clone(), name_hex.clone()),
        &app_data("Ada"),
        4,
        announced_at,
    );
    assert_eq!(change, Some(PeerChange::Refreshed));
    assert_eq!(
        peers.get(&a_destination).unwrap().last_seen,
        announced_at,
        "the peer's own announce is a sighting again"
    );
    assert_eq!(trust_seen(&a_destination), announced_at);
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_HOPS"),
        Some("4"),
        "the hook carries the announce's own hop count"
    );

    // The same instance under another key, in a row the trust list was never told
    // about: the path response still marks the trusted record's key as changed.
    peers.observe(
        PeerSighting {
            destination_hash: b_destination.clone(),
            identity_hash: b_hex.clone(),
            name_hash: name_hex.clone(),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
        },
        heard_at,
    );
    let rotated_at = at(2_400);
    let change = filer.follow_or_file(
        AnnouncedDestination::without_key(b_destination.clone(), b_hex.clone(), name_hex.clone()),
        &app_data("Ada"),
        1,
        rotated_at,
    );
    assert_eq!(change, Some((PeerChange::Refreshed, false)));
    assert_eq!(peers.get(&b_destination).unwrap().last_seen, heard_at);
    let a_record = trust
        .records()
        .into_iter()
        .find(|record| record.hash == a_destination)
        .unwrap();
    assert_eq!(
        a_record.key_changed,
        Some(KeyChange {
            seen_identity: b_hex.clone(),
            at: rotated_at,
        })
    );

    let change = filer.follow_or_file(
        AnnouncedDestination::without_key(c_destination.clone(), c_hex, name_hex),
        &app_data("Cy"),
        1,
        rotated_at,
    );
    assert_eq!(
        change,
        Some((PeerChange::Added, true)),
        "a destination without a row is a first sighting, path response or not"
    );
    let envs = one_fire(&sink, HookEvent::MeshPeerDiscovered);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(c_destination.as_str())
    );
    assert_eq!(peers.get(&c_destination).unwrap().last_seen, rotated_at);
}

#[test]
fn filing_an_announce_marks_a_trusted_record_seen_under_a_new_identity() {
    let tmp = TempDir::new("node-announce-key-change");
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000);
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let origin = OriginName([9u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let old = TransportIdentity::new_from_rand(OsRng);
    let old_hex = old.address_hash().to_hex_string();
    let old_destination = destination_address(&origin.0, old.address_hash()).to_hex_string();
    let new = TransportIdentity::new_from_rand(OsRng);
    let new_hex = new.address_hash().to_hex_string();
    let new_destination = destination_address(&origin.0, new.address_hash()).to_hex_string();
    let (trust, _trust_dir) = TrustList::default()
        .destination(&old_destination, &old_hex)
        .open("node-announce-key-change-trust");
    let hooks = MeshHooks::default();
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: None,
    }
    .encode()
    .unwrap();

    let change = filer.file(
        AnnouncedDestination::without_key(new_destination.clone(), new_hex.clone(), name_hex),
        &app_data,
        1,
        now,
    );

    assert_eq!(change, Some(PeerChange::Added));
    let old_record = trust
        .records()
        .into_iter()
        .find(|record| record.hash == old_destination)
        .expect("the trusted record stays listed");
    assert_eq!(old_record.identity.as_deref(), Some(old_hex.as_str()));
    assert_eq!(
        old_record.key_changed,
        Some(KeyChange {
            seen_identity: new_hex.clone(),
            at: now,
        })
    );
    assert_eq!(
        peers.get(&new_destination).map(|peer| peer.identity_hash),
        Some(new_hex),
        "the announce is filed under the identity that signed it"
    );
}

/// The announce path judges the owner line at the instant the announce is filed, the
/// same instant it hands `note_key_change`, so the rows the verdict sees expired are
/// the rows the line sees expired. Identity A, trusted for all destinations, announced
/// the instance at t_epoch(2_000); its row lives for `PEER_TTL` after that. Under
/// `collision_protection` an announce of the same instance by B, also trusted for all
/// destinations, filed one second before the row expires (long past the row's life on
/// the real clock) is a presence collision judged as B's request would be at that
/// instant: one `error:` line, B refused, nothing marked, `trust.yaml` unchanged.
/// Filed at the instant the row expires instead, A's row is no presence for the
/// verdict or the line: no line at all, and B is served. Neither announce yields a
/// `warning:` for an identity the rung refuses.
#[test]
fn an_announces_owner_line_is_judged_at_the_instant_it_is_filed() {
    let a_seen = t_epoch(2_000);
    let a_row_gone = a_seen + PEER_TTL;
    let origin = OriginName([0x6c_u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let a = TransportIdentity::new_from_rand(OsRng);
    let a_hex = a.address_hash().to_hex_string();
    let a_destination = destination_address(&origin.0, a.address_hash()).to_hex_string();
    let b = TransportIdentity::new_from_rand(OsRng);
    let b_hex = b.address_hash().to_hex_string();
    let b_destination = destination_address(&origin.0, b.address_hash()).to_hex_string();
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: None,
    }
    .encode()
    .unwrap();
    let fixture = |tag: &str| {
        let tmp = TempDir::new(tag);
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), t_epoch(2_000)).unwrap());
        let (trust, trust_dir) = TrustList::default()
            .identity(&a_hex, true)
            .identity(&b_hex, true)
            .open(&format!("{tag}-trust"));
        trust.set_collision_protection(true);
        let surface = Arc::new(crate::mesh::knock::RecordingSurface::default());
        trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn InstancePresence>);
        (tmp, trust_dir, peers, trust, surface)
    };
    let file =
        |filer: &mut AnnounceFiler<'_>, destination: &str, identity: &str, when: SystemTime| {
            filer.file(
                AnnouncedDestination::without_key(destination, identity, name_hex.clone()),
                &app_data,
                1,
                when,
            )
        };

    let (_tmp, _trust_dir, peers, trust, surface) = fixture("node-announce-one-clock-live");
    let hooks = MeshHooks::default();
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    assert_eq!(
        file(&mut filer, &a_destination, &a_hex, a_seen),
        Some(PeerChange::Added)
    );
    assert!(surface.texts().is_empty(), "{:#?}", surface.texts());
    let before = std::fs::read(trust.path()).unwrap();
    assert_eq!(
        file(
            &mut filer,
            &b_destination,
            &b_hex,
            a_row_gone - Duration::from_secs(1)
        ),
        Some(PeerChange::Added)
    );
    let texts = surface.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    assert!(texts[0].starts_with("error: "), "{}", texts[0]);
    assert!(texts[0].contains(&a_hex), "{}", texts[0]);
    assert!(texts[0].contains(&b_hex), "{}", texts[0]);
    assert!(texts[0].contains("is refused when it asks"), "{}", texts[0]);
    assert!(
        !texts[0].contains("is served while it asks"),
        "{}",
        texts[0]
    );
    assert!(
        texts[0].contains(&format!(".mesh access trust session {b_destination}")),
        "{}",
        texts[0]
    );
    assert!(
        trust
            .records()
            .iter()
            .all(|record| record.key_changed.is_none())
    );
    assert_eq!(std::fs::read(trust.path()).unwrap(), before);
    let (b_identity, b_name) = (parse_hash(&b_hex).unwrap(), origin.0);
    assert_eq!(
        trust
            .authorize_origin_at(&b_identity, &b_name, a_row_gone - Duration::from_secs(1))
            .verdict,
        crate::mesh::trust::Verdict {
            decision: Decision::Refuse,
            rule: crate::mesh::trust::Rule::IdentityChanged
        },
        "the request B would make at that instant is refused as the line says"
    );

    let (_tmp, _trust_dir, peers, trust, surface) = fixture("node-announce-one-clock-gone");
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    file(&mut filer, &a_destination, &a_hex, a_seen);
    assert_eq!(
        file(&mut filer, &b_destination, &b_hex, a_row_gone),
        Some(PeerChange::Added)
    );
    assert!(surface.texts().is_empty(), "{:#?}", surface.texts());
    assert_eq!(
        trust
            .authorize_origin_at(&parse_hash(&b_hex).unwrap(), &origin.0, a_row_gone)
            .verdict,
        crate::mesh::trust::Verdict {
            decision: Decision::Allow,
            rule: crate::mesh::trust::Rule::IdentityTrusted
        },
        "no live row and nothing remembered: B's own grant admits it"
    );
}

/// An announce asks for the owner line whatever its verdict: one served and over no
/// record still hears of a peer table row holding the instance under another key.
/// With `collision_protection` off, A and B both trusted for all destinations, B's
/// announce of A's instance is served by B's own grant with nothing colliding, and A's
/// row is the only sign of the rotation. Filed one second before that row expires, the
/// announce earns the one served `warning:` line, judged at the instant it was filed.
#[test]
fn a_served_announce_over_no_record_still_tells_the_owner_of_a_live_presence_row() {
    let a_seen = t_epoch(2_000);
    let filed_at = a_seen + PEER_TTL - Duration::from_secs(1);
    let origin = OriginName([0x6d_u8; NAME_HASH_LEN]);
    let name_hex = hex_lower(&origin.0);
    let a = TransportIdentity::new_from_rand(OsRng);
    let a_hex = a.address_hash().to_hex_string();
    let a_destination = destination_address(&origin.0, a.address_hash()).to_hex_string();
    let b = TransportIdentity::new_from_rand(OsRng);
    let b_hex = b.address_hash().to_hex_string();
    let b_destination = destination_address(&origin.0, b.address_hash()).to_hex_string();
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: None,
    }
    .encode()
    .unwrap();
    let tmp = TempDir::new("node-announce-served-presence");
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), a_seen).unwrap());
    let (trust, _trust_dir) = TrustList::default()
        .identity(&a_hex, true)
        .identity(&b_hex, true)
        .open("node-announce-served-presence-trust");
    trust.set_collision_protection(false);
    let surface = Arc::new(crate::mesh::knock::RecordingSurface::default());
    trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
    trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn InstancePresence>);
    let hooks = MeshHooks::default();
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let mut file = |destination: &str, identity: &str, when: SystemTime| {
        filer.file(
            AnnouncedDestination::without_key(destination, identity, name_hex.clone()),
            &app_data,
            1,
            when,
        )
    };

    assert_eq!(
        file(&a_destination, &a_hex, a_seen),
        Some(PeerChange::Added)
    );
    assert!(surface.texts().is_empty(), "{:#?}", surface.texts());
    let before = std::fs::read(trust.path()).unwrap();

    assert_eq!(
        file(&b_destination, &b_hex, filed_at),
        Some(PeerChange::Added)
    );
    let b_identity = parse_hash(&b_hex).unwrap();
    let judged = trust.authorize_origin_at(&b_identity, &origin.0, filed_at);
    assert_eq!(
        judged.verdict,
        crate::mesh::trust::Verdict {
            decision: Decision::Allow,
            rule: crate::mesh::trust::Rule::IdentityTrusted
        }
    );
    assert!(judged.collisions.is_empty(), "{:#?}", judged.collisions);

    let texts = surface.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
    assert!(texts[0].contains(&a_hex), "{}", texts[0]);
    assert!(texts[0].contains(&b_hex), "{}", texts[0]);
    assert!(
        texts[0].contains(crate::mesh::trust::PRESENCE_SERVED),
        "{}",
        texts[0]
    );
    assert!(
        !texts[0].contains(crate::mesh::trust::PRESENCE_REFUSED),
        "{}",
        texts[0]
    );
    assert!(
        trust
            .records()
            .iter()
            .all(|record| record.key_changed.is_none())
    );
    assert_eq!(std::fs::read(trust.path()).unwrap(), before);
}

#[test]
fn peer_discovered_fires_are_capped_across_peers_and_refill_with_time() {
    let tmp = TempDir::new("node-announce-hook-bucket");
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let (trust, _trust_dir) = TrustList::default().open("node-announce-hook-bucket-trust");
    let hooks = MeshHooks::default();
    let sink = RecordingHookSink::attach(&hooks);
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    let app_data = AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name: None,
    }
    .encode()
    .unwrap();
    let file_new = |filer: &mut AnnounceFiler<'_>, n: u32, at: SystemTime| {
        let change = filer.file(
            AnnouncedDestination::without_key(
                hex_lower(&n.to_be_bytes()).repeat(4),
                "cd".repeat(16),
                "ef".repeat(10),
            ),
            &app_data,
            1,
            at,
        );
        assert_eq!(change, Some(PeerChange::Added));
    };

    for n in 0..100 {
        file_new(&mut filer, n, now);
    }

    let fired = sink.drain();
    assert_eq!(fired.len(), DISCOVERED_FIRES_PER_SEC as usize, "{fired:?}");
    assert!(
        fired
            .iter()
            .all(|(event, _)| *event == HookEvent::MeshPeerDiscovered)
    );

    for n in 100..120 {
        file_new(&mut filer, n, now + Duration::from_millis(500));
    }
    let fired = sink.drain();
    assert_eq!(
        fired.len(),
        (DISCOVERED_FIRES_PER_SEC / 2.0) as usize,
        "half a second refills half the bucket: {fired:?}"
    );
    assert_eq!(
        env_value(&fired[0].1, "COYOTE_MESH_PEER_DESTINATION"),
        Some(hex_lower(&100u32.to_be_bytes()).repeat(4).as_str()),
        "the first peer filed once tokens are back is the first to fire"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_and_stop_log_node_lifecycle_and_fire_the_mesh_hooks() {
    use crate::mesh::trust::TrustOptions;

    install_log_collector();
    let started = started_runtime("node-log-lifecycle").await;
    let runtime = started.runtime.clone();
    let fingerprint = runtime.fingerprint().to_string();
    let instance_id = runtime.instance_id().await;
    let hash = runtime.destination_hash().await;
    let interface = runtime.interfaces().remove(0);
    assert!(
        interface.starts_with("mesh service at 127.0.0.1:"),
        "{interface}"
    );
    let private_hex = runtime.private_key_hex();
    let slot = Arc::new(MeshSlot::default());
    let sink = RecordingHookSink::attach(&slot.hooks());
    slot.install(runtime.clone()).unwrap();

    let envs = one_fire(&sink, HookEvent::MeshStarted);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_INSTANCE_ID"),
        Some(instance_id.as_str())
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_DESTINATION"),
        Some(hash.as_str())
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_IDENTITY"),
        Some(fingerprint.as_str())
    );

    // The node was started on its own handle; installing bound it to the slot's sink.
    let identity = "ab".repeat(16);
    runtime
        .trust()
        .trust_identity(
            slot.as_ref(),
            &identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let granted = one_fire(&sink, HookEvent::MeshTrustGranted);
    assert_eq!(
        env_value(&granted, "COYOTE_MESH_PEER_IDENTITY"),
        Some(identity.as_str())
    );

    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();

    let stopped = one_fire(&sink, HookEvent::MeshStopped);
    assert_eq!(stopped, envs);
    assert_eq!(private_hex.len(), 128);
    for (key, value) in envs.iter().chain(&stopped) {
        assert!(!value.contains(&private_hex), "{key} carries the key");
        for at in 0..=private_hex.len() - 8 {
            let window = &private_hex[at..at + 8];
            assert!(
                fingerprint.contains(window) || !value.contains(window),
                "{key}={value} carries {window} of the private key"
            );
        }
    }

    let debugs = debug_snapshot();
    let (fingerprint8, hash8) = (short(&fingerprint), short(&hash));
    assert_logged(
        &debugs,
        &format!(
            "Started mesh node {fingerprint8} (instance {instance_id}) as destination {hash8}"
        ),
    );
    assert_logged(&debugs, &format!("Joined mesh interface {interface}"));
    assert_logged(
        &debugs,
        &format!("Sent mesh announce for destination {hash8}"),
    );
    assert_logged(&debugs, &format!("Left mesh interface {interface}"));
    assert_logged(
        &debugs,
        &format!("Stopped mesh node {fingerprint8} (instance {instance_id}, destination {hash8})"),
    );
    assert!(
        debugs
            .iter()
            .all(|message| !message.contains(&fingerprint) && !message.contains(&hash)),
        "a log line carries a full hash: {debugs:#?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_peer_to_an_untrusted_destination_fires_message_failed_without_the_content() {
    use crate::mesh::message::SendError;

    let started = started_runtime("node-send-untrusted-hook").await;
    let runtime = &started.runtime;
    let sink = RecordingHookSink::attach(runtime.hooks());
    let destination = "ab".repeat(16);
    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: None,
        content: "secret body".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };

    let err = runtime.send_peer(&destination, &message).await.unwrap_err();

    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: destination.clone(),
            heard: false,
        }
    );
    let envs = one_fire(&sink, HookEvent::MeshMessageFailed);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_ERROR_CLASS"),
        Some("not_trusted")
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_MESSAGE_KIND"),
        Some("message")
    );
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("m-1"));
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(destination.as_str())
    );
    for (key, value) in &envs {
        assert!(
            !value.contains(&message.content),
            "{key}={value} carries the content"
        );
    }

    let err = runtime
        .send_peer("\u{1b}[2Jnot-a-hash", &message)
        .await
        .unwrap_err();

    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: "not-a-hash".to_string(),
            heard: true,
        }
    );
    let envs = one_fire(&sink, HookEvent::MeshMessageFailed);
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_ERROR_CLASS"),
        Some("not_trusted")
    );
    assert_eq!(
        env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
        None,
        "a destination that is not a hash is not passed on"
    );
    assert!(env_value(&envs, "COYOTE_MESH_ERROR").is_some());
    for (key, value) in &envs {
        assert!(
            !value.contains('\u{1b}'),
            "{key}={value:?} carries an escape"
        );
    }

    let bulletin = OutboundPeer {
        kind: PeerKind::Bulletin,
        ..message
    };
    let err = runtime
        .send_peer(&destination, &bulletin)
        .await
        .unwrap_err();

    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: destination.clone(),
            heard: false,
        }
    );
    assert!(
        sink.drain().is_empty(),
        "a bulletin's fan-out reports through mesh.bulletin.sent alone"
    );
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// A value that is not a session hash names no session that could be heard, so its
/// refusal does not say to wait until it has been.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_to_a_value_that_is_not_a_hash_gets_no_not_heard_advice() {
    let started = started_runtime("node-send-not-a-hash").await;
    let runtime = &started.runtime;
    let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();

    let err = runtime
        .send_peer("not-a-hash", &message)
        .await
        .unwrap_err()
        .to_string();

    assert!(!err.contains("has not been heard"), "{err}");
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// A trusted peer the table knows but nothing on the network can route to: the send
/// asks for a path once, waits out `PATH_REQUEST_TIMEOUT` and no longer, and the
/// refusal says so in plain words with the number the constant renders. The peer
/// announced just now, so the refusal adds that it may have left the mesh. A peer
/// whose key the table kept is asked for the same one time: its send still waits one
/// `PATH_REQUEST_TIMEOUT`, since the link that follows the unanswered request does not
/// ask again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_destination_is_refused_within_the_path_request_timeout_with_the_new_wording()
 {
    use crate::mesh::message::SendError;
    use crate::mesh::test_support::derived_sighting;
    use crate::mesh::trust::TrustOptions;

    let relay = TransportRelay::start().await;
    let started = started_runtime_on("node-send-unreachable", relay.port).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let silent = derived_sighting("node-send-unreachable-silent", Some("Sol"));
    let destination = silent.destination_hash.clone();
    runtime.peers().observe(silent, SystemTime::now());
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &destination,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();

    let asked = Instant::now();
    let err = runtime.send_peer(&destination, &message).await.unwrap_err();
    let waited = asked.elapsed();

    assert_eq!(
        err,
        SendError::UnknownDestination {
            destination: destination.clone(),
            recently_seen: true,
        }
    );
    assert!(
        waited >= PATH_REQUEST_TIMEOUT && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
        "the send waited {waited:?} for the path request"
    );
    assert_eq!(
        err.to_string(),
        format!(
            "Session {destination} could not be reached: no answer came within 5 s while looking for it (a relay that restarted cannot reach it until it is seen again). It may be offline or on a network you cannot reach. It may have left the mesh; a session that crashes or loses its network says nothing. Nothing was queued for it: you hold no key for that session yet, and a mailbox server can hold a message for it only once the session has been seen online, which brings its key. Try again after it is seen online; `.mesh people list` shows when it was last seen."
        )
    );

    let keyed = SingleInputDestination::new(
        TransportIdentity::new_from_rand(OsRng),
        session_destination_name("node-send-unreachable-keyed"),
    )
    .desc;
    let keyed_destination = keyed.address_hash.to_hex_string();
    runtime.peers().observe(
        PeerSighting {
            destination_hash: keyed_destination.clone(),
            identity_hash: keyed.identity.address_hash.to_hex_string(),
            name_hash: hex_lower(keyed.name.as_name_hash_slice()),
            public_key: Some(keyed.identity.to_hex_string()),
            display_name: Some("Kay".to_string()),
            protocol_version: 1,
        },
        SystemTime::now(),
    );
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &keyed_destination,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();

    let asked = Instant::now();
    let err = runtime
        .send_peer(&keyed_destination, &message)
        .await
        .unwrap_err();
    let waited = asked.elapsed();

    assert_eq!(err, SendError::NoPropagationNode);
    assert_eq!(
        err.to_string(),
        "That session is unreachable and no mailbox server is known yet to hold the message for it. Run `.mesh people list` to list the sessions you have seen."
    );
    assert!(
        waited >= PATH_REQUEST_TIMEOUT && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
        "the keyed send waited {waited:?}, one path request and no second"
    );
    slot.stop().await.unwrap();
    relay.stop().await;
}

/// Two nodes through a relay that never replays an announce. B is restarted on its
/// own config dir, so it knows A only from `peers.json` and its transport holds no
/// route to A. Resolving A asks the network once: the relay answers from its path
/// table well inside `PATH_REQUEST_TIMEOUT`, the description comes back, and the
/// answer is filed as a route, not a sighting: A's row keeps its `last_seen`, the
/// trust list keeps its sighting time, and no `mesh.peer.discovered` fires on B. A
/// second resolve, with the identity now held, does not wait.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolving_a_peer_known_only_from_the_persisted_table_asks_for_a_path_and_files_the_answer_as_a_route()
 {
    use crate::mesh::test_support::wait_for_peer;
    use crate::mesh::trust::TrustOptions;

    let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
    let a = started_runtime_on("node-path-route-a", relay.port).await;
    let mut b = started_runtime_on("node-path-route-b", relay.port).await;
    let to_a = a.runtime.current_destination_hash();
    let to_b = b.runtime.current_destination_hash();
    wait_for_peer(&a.runtime, &to_b).await;
    wait_for_peer(&b.runtime, &to_a).await;
    let slot_b = Arc::new(MeshSlot::default());
    slot_b.install(b.runtime.clone()).unwrap();
    let slot_a = Arc::new(MeshSlot::default());
    slot_a.install(a.runtime.clone()).unwrap();
    a.runtime
        .trust()
        .trust_destination(
            slot_a.as_ref(),
            &to_b,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    b.runtime
        .trust()
        .trust_destination(
            slot_b.as_ref(),
            &to_a,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let trust_seen = |runtime: &MeshRuntime| {
        runtime
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == to_a)
            .expect("A is on B's trust list")
            .last_seen_at
    };
    let row_before = b.runtime.peers().get(&to_a).expect("B filed A");
    let trust_before = trust_seen(&b.runtime);

    // `.mesh off` then `.mesh on` on B: the slot's stop writes the peer table.
    let mut relay_announces = relay.announces().await;
    assert!(slot_b.stop().await.unwrap());
    b.restart_on(relay.port).await;
    TransportRelay::heard_from(&mut relay_announces, &to_b).await;
    let peers_b = b.runtime.peers();
    let row_read_back = peers_b.get(&to_a).expect("B reads A back from peers.json");
    assert_eq!(row_read_back.last_seen, row_before.last_seen);
    assert!(
        !b.knows_identity_of(&to_a).await,
        "the restarted B already holds A's identity, so this run proves nothing about path requests"
    );
    let sink = RecordingHookSink::attach(b.runtime.hooks());

    let asked = Instant::now();
    let desc = b.runtime.resolve_destination(&to_a).await;
    let waited = asked.elapsed();
    assert!(
        desc.is_some(),
        "the relay answers the path request from its table"
    );
    assert!(
        waited < PATH_REQUEST_TIMEOUT,
        "the answer came back in {waited:?}, inside the path-request bound"
    );
    assert_eq!(
        desc.unwrap().address_hash.to_hex_string(),
        to_a,
        "the description is A's"
    );
    assert!(b.knows_identity_of(&to_a).await);

    // Let any second copy of the answer land before judging what was filed.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let row_after = peers_b.get(&to_a).unwrap();
    assert_eq!(
        row_after.last_seen, row_before.last_seen,
        "a path response is not a sighting: last_seen stays where A's own announce left it"
    );
    assert_eq!(row_after.identity_hash, row_before.identity_hash);
    assert_eq!(
        trust_seen(&b.runtime),
        trust_before,
        "the trust list's sighting time does not move either"
    );
    let fired: Vec<HookEvent> = sink.drain().into_iter().map(|(event, _)| event).collect();
    assert!(
        !fired.contains(&HookEvent::MeshPeerDiscovered),
        "no discovery fires for the answer to this node's own request: {fired:?}"
    );

    // With the identity held, resolving again is immediate.
    let again = Instant::now();
    assert!(b.runtime.resolve_destination(&to_a).await.is_some());
    assert!(
        again.elapsed() < Duration::from_secs(1),
        "a held identity is not asked for: {:?}",
        again.elapsed()
    );

    // The route works: a message goes over a link without A ever re-announcing.
    let message = OutboundPeer::new(PeerKind::Message, "still here?", None, None, None).unwrap();
    let outcome = b.runtime.send_peer(&to_a, &message).await.unwrap();
    assert_eq!(
        outcome.via,
        PeerVia::Direct,
        "delivered over the requested route: {outcome:?}"
    );

    let slot_b = Arc::new(MeshSlot::default());
    slot_b.install(b.runtime.clone()).unwrap();
    slot_b.stop().await.unwrap();
    slot_a.stop().await.unwrap();
    relay.stop().await;
}

/// A restarted node whose path to a trusted peer only this host's rnsd holds sends
/// that peer its bulletins: the link asks for the path, which the relay answers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bulletin_reaches_a_peer_whose_path_only_rnsd_holds_after_a_restart() {
    use crate::mesh::message::RecipientOutcome;
    use crate::mesh::test_support::RestartedBesideRnsd;

    let restarted = RestartedBesideRnsd::start("node-bulletin-rnsd-only").await;
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "back again", None, None, None).unwrap();
    let outcome = restarted.a.runtime.broadcast(&bulletin).await.unwrap();
    let recipients: Vec<_> = outcome
        .recipients
        .iter()
        .map(|report| (report.destination.clone(), report.outcome.clone()))
        .collect();
    assert_eq!(
        recipients,
        [(restarted.to_b.clone(), RecipientOutcome::Delivered)]
    );
    restarted.stop().await;
}

/// A restarted node leaving the mesh tells a trusted peer whose path only this host's
/// rnsd holds over a link, not through a propagation node. None is filed, so a leg
/// handed to one would be skipped as having none. On a loaded host the link can miss
/// its half of the budget, and the leg then falls back to the propagation node it
/// lacks, or runs past the whole budget and is skipped with no reason. Either way the
/// leg was sent by its path and never held, which the debug log tells apart from a
/// pathless leg; that the link reaches the peer is the bulletin test's above.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_reaches_a_peer_whose_path_only_rnsd_holds_after_a_restart() {
    use crate::mesh::message::FarewellSkips;
    use crate::mesh::test_support::RestartedBesideRnsd;

    install_log_collector();
    let restarted = RestartedBesideRnsd::start("node-farewell-rnsd-only").await;
    let outcome = restarted.a.runtime.send_farewell().await;
    let leg = format!("Mesh farewell for {} ", short(&restarted.to_b));
    let told: Vec<String> = debug_snapshot()
        .into_iter()
        .filter(|line| line.starts_with(&leg))
        .collect();
    assert!(
        !told.iter().any(|line| line.contains(" not held")),
        "{told:?}"
    );
    let link_failed = told.iter().any(|line| line.contains(" not delivered: "));
    let skips = if link_failed {
        FarewellSkips {
            no_propagation_node: 1,
            ..FarewellSkips::default()
        }
    } else {
        FarewellSkips::default()
    };
    assert_eq!(
        (outcome.audience, outcome.held, outcome.skip_reasons),
        (1, 0, skips),
        "{outcome:?} {told:?}"
    );
    restarted.stop().await;
}

/// A leave beside an rnsd that never answers a read of its path table waits no
/// longer than the farewell's budget, and the read leaves the fan-out time to tell
/// the trusted peer by this node's own path.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_beside_an_rnsd_that_never_answers_keeps_to_its_budget() {
    use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
    use crate::mesh::test_support::BesideHungRnsd;

    let beside = BesideHungRnsd::start("node-farewell-hung-rnsd").await;
    let started = Instant::now();
    let outcome = beside.node.runtime.send_farewell().await;
    let took = started.elapsed();
    assert_eq!(
        outcome,
        FarewellOutcome {
            audience: 1,
            delivered: 1,
            ..FarewellOutcome::default()
        }
    );
    assert_eq!(beside.stub.take_farewells().len(), 1);
    assert!(
        took < FAREWELL_BUDGET + Duration::from_millis(500),
        "the leave waited past its budget: {took:?}"
    );
    beside.stop().await;
}

/// A farewell whose link carried it and drew no answer is handed to the propagation
/// node within the farewell's budget, even when rnsd stops answering once the leave
/// has read its path table: nothing reads the table between the link and the post.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_is_held_when_its_link_goes_unanswered_and_rnsd_stops_answering() {
    use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
    use crate::mesh::propagation::pn_announce_app_data;
    use crate::mesh::propagation::test_support::FakeNode as PostingNode;
    use crate::mesh::test_support::FakeRnsd;

    let relay = TransportRelay::start().await;
    let stub = PeerStub::listen("node-farewell-held-peer", TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(stub.port()).await;
    let mut posting = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(posting.port).await;
    let to = stub.destination_hex();
    let trusted = TrustList::default().destination(&to, &stub.identity_hex());
    let hang = Arc::new(AtomicBool::new(false));
    let rnsd = FakeRnsd::holding_until(
        vec![AddressHash::new_from_hex_string(&to).unwrap()],
        hang.clone(),
    )
    .await;
    let rnsd_dir = TempDir::new("node-farewell-held-hung-rnsd");
    let node = TestNode::new("node-farewell-held-hung")
        .rnsd_port(relay.port)
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    stub.trust(
        &node.runtime.current_destination_hash(),
        node.runtime.fingerprint(),
    );
    stub.announce(None).await;
    stub.wait_to_be_filed(&node.runtime.peers(), &to).await;
    let mut relay_heard = relay.announces().await;
    posting.announce(&pn_announce_app_data(true, 0, 256)).await;
    TransportRelay::heard_from(&mut relay_heard, &posting.desc.address_hash.to_hex_string()).await;
    wait_until("the node to file the propagation node", || {
        node.runtime.propagation_nodes().select().is_ok()
    })
    .await;
    stub.stop_answering();

    let started = Instant::now();
    let (outcome, ()) = tokio::join!(node.runtime.send_farewell(), async {
        wait_until("the link to carry the farewell", || !stub.seen().is_empty()).await;
        hang.store(true, Ordering::Relaxed);
    });
    let took = started.elapsed();
    assert_eq!(
        outcome,
        FarewellOutcome {
            audience: 1,
            held: 1,
            ..FarewellOutcome::default()
        },
        "after {took:?}"
    );
    assert!(
        took < FAREWELL_BUDGET + Duration::from_millis(500),
        "the leave waited past its budget: {took:?}"
    );
    assert_eq!(
        stub.take_farewells().len(),
        1,
        "the link carried the farewell"
    );
    tokio::time::timeout(Duration::from_secs(10), posting.next_received())
        .await
        .expect("the propagation node receives the held farewell");

    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
    posting.stop().await;
    relay.stop().await;
}

/// A background send to a peer that went away, whose path was dropped and asked for
/// within `DROP_ASK_COOLDOWN` and that rnsd still holds a path to: the failed link is
/// tried once more as it is, rnsd is not told to drop the path, and the message held
/// at the propagation node deliberately reads no departure, since a route is held.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_failure_inside_the_drop_ask_cooldown_keeps_the_route_and_reads_no_departure() {
    use crate::mesh::message::{PeerSendOptions, PeerVia, SendOutcome};
    use crate::mesh::propagation::pn_announce_app_data;
    use crate::mesh::propagation::test_support::FakeNode as PostingNode;
    use crate::mesh::test_support::FakeRnsd;

    let relay = TransportRelay::start().await;
    let stub = PeerStub::listen("node-cooldown-peer", TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(stub.port()).await;
    let mut posting = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(posting.port).await;
    let to = stub.destination_hex();
    let trusted = TrustList::default().destination(&to, &stub.identity_hex());
    let rnsd = FakeRnsd::holding(vec![AddressHash::new_from_hex_string(&to).unwrap()]).await;
    let rnsd_dir = TempDir::new("node-cooldown-rnsd");
    let node = TestNode::new("node-cooldown")
        .rnsd_port(relay.port)
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    stub.trust(
        &node.runtime.current_destination_hash(),
        node.runtime.fingerprint(),
    );
    stub.announce(None).await;
    stub.wait_to_be_filed(&node.runtime.peers(), &to).await;
    let mut relay_heard = relay.announces().await;
    posting.announce(&pn_announce_app_data(true, 0, 256)).await;
    TransportRelay::heard_from(&mut relay_heard, &posting.desc.address_hash.to_hex_string()).await;
    wait_until("the node to file the propagation node", || {
        node.runtime.propagation_nodes().select().is_ok()
    })
    .await;
    stub.stop().await;
    node.runtime.route_book().start_drop_ask_cooldown(&to);
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    let options = PeerSendOptions {
        request: RequestOptions {
            request_timeout: Duration::from_secs(1),
            link_timeout: Duration::from_secs(1),
            ..PeerSendOptions::default().request
        },
        ..PeerSendOptions::default()
    };

    let sent = node.runtime.send_peer_with(&to, &message, options).await;

    assert_eq!(
        sent,
        Ok(SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: None,
        })
    );
    assert_eq!(rnsd.drops(), 0, "the cooldown kept rnsd's path");
    tokio::time::timeout(Duration::from_secs(10), posting.next_received())
        .await
        .expect("the propagation node receives the message");

    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    posting.stop().await;
    relay.stop().await;
}

/// A background send whose link carries the message and draws no answer, beside an rnsd
/// that has stopped answering reads of its path table, is held at the propagation node
/// once the post-attempt read gives up at `PATH_READ_BUDGET`. The try fails at
/// `request_timeout` over a link that came up, which recovery leaves alone, so no route
/// read, drop or path wait comes before that read and it is the one rnsd wait after the
/// link. The departure comes from this node's own path, which the peer's announce left
/// in place: a route is held, so it reads none. The slack covers the post to the
/// propagation node, a link and an upload over the local relay that take one to two
/// seconds here, and still fails a read that waits a second budget.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_send_beside_an_rnsd_that_stops_answering_is_held_within_the_read_budget() {
    use crate::mesh::message::{PeerSendOptions, PeerVia, SendOutcome};
    use crate::mesh::propagation::pn_announce_app_data;
    use crate::mesh::propagation::test_support::FakeNode as PostingNode;
    use crate::mesh::routes::PATH_READ_BUDGET;
    use crate::mesh::test_support::FakeRnsd;

    let relay = TransportRelay::start().await;
    let stub = PeerStub::listen("node-hung-read-peer", TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(stub.port()).await;
    let mut posting = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(posting.port).await;
    let to = stub.destination_hex();
    let trusted = TrustList::default().destination(&to, &stub.identity_hex());
    let hang = Arc::new(AtomicBool::new(false));
    let rnsd = FakeRnsd::holding_until(
        vec![AddressHash::new_from_hex_string(&to).unwrap()],
        hang.clone(),
    )
    .await;
    let rnsd_dir = TempDir::new("node-hung-read-rnsd");
    let node = TestNode::new("node-hung-read")
        .rnsd_port(relay.port)
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    stub.trust(
        &node.runtime.current_destination_hash(),
        node.runtime.fingerprint(),
    );
    stub.announce(None).await;
    stub.wait_to_be_filed(&node.runtime.peers(), &to).await;
    let mut relay_heard = relay.announces().await;
    posting.announce(&pn_announce_app_data(true, 0, 256)).await;
    TransportRelay::heard_from(&mut relay_heard, &posting.desc.address_hash.to_hex_string()).await;
    wait_until("the node to file the propagation node", || {
        node.runtime.propagation_nodes().select().is_ok()
    })
    .await;
    stub.stop_answering();
    let message = OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
    let request_timeout = Duration::from_secs(1);
    let options = PeerSendOptions {
        request: RequestOptions {
            request_timeout,
            link_timeout: Duration::from_secs(1),
            ..PeerSendOptions::default().request
        },
        ..PeerSendOptions::default()
    };
    let before = rnsd.path_table_reads();
    hang.store(true, Ordering::Relaxed);

    let started = Instant::now();
    let sent = node.runtime.send_peer_with(&to, &message, options).await;
    let took = started.elapsed();

    assert_eq!(
        sent,
        Ok(SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed: None,
        }),
        "after {took:?}"
    );
    let bound = request_timeout + PATH_READ_BUDGET + Duration::from_secs(4);
    assert!(took < bound, "the send took {took:?}, past {bound:?}");
    assert_eq!(stub.seen().len(), 1, "the link carried the message");
    assert_eq!(
        rnsd.path_table_reads(),
        before + 1,
        "only the post-attempt read went to rnsd"
    );
    tokio::time::timeout(Duration::from_secs(10), posting.next_received())
        .await
        .expect("the propagation node receives the message");

    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
    posting.stop().await;
    relay.stop().await;
}

/// A farewell to a peer that went away, over a path a network change marked suspect,
/// is held at the propagation node as soon as its one link fails: rnsd is never told
/// to drop the path, and the mark stays for the next request that recovers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_whose_link_fails_goes_to_the_propagation_node_without_asking_for_a_path() {
    use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
    use crate::mesh::propagation::pn_announce_app_data;
    use crate::mesh::propagation::test_support::FakeNode as PostingNode;
    use crate::mesh::test_support::FakeRnsd;

    let relay = TransportRelay::start().await;
    let stub = PeerStub::listen("node-farewell-no-ask-peer", TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(stub.port()).await;
    let mut posting = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(posting.port).await;
    let to = stub.destination_hex();
    let trusted = TrustList::default().destination(&to, &stub.identity_hex());
    let rnsd = FakeRnsd::holding(vec![AddressHash::new_from_hex_string(&to).unwrap()]).await;
    let rnsd_dir = TempDir::new("node-farewell-no-ask-rnsd");
    let node = TestNode::new("node-farewell-no-ask")
        .rnsd_port(relay.port)
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    stub.trust(
        &node.runtime.current_destination_hash(),
        node.runtime.fingerprint(),
    );
    stub.announce(None).await;
    stub.wait_to_be_filed(&node.runtime.peers(), &to).await;
    let mut relay_heard = relay.announces().await;
    posting.announce(&pn_announce_app_data(true, 0, 256)).await;
    TransportRelay::heard_from(&mut relay_heard, &posting.desc.address_hash.to_hex_string()).await;
    wait_until("the node to file the propagation node", || {
        node.runtime.propagation_nodes().select().is_ok()
    })
    .await;
    stub.stop().await;
    node.runtime.route_book().mark([to.clone()]);

    let started = Instant::now();
    let outcome = node.runtime.send_farewell().await;
    let took = started.elapsed();
    assert_eq!(
        outcome,
        FarewellOutcome {
            audience: 1,
            held: 1,
            ..FarewellOutcome::default()
        },
        "after {took:?}"
    );
    assert!(
        took < FAREWELL_BUDGET + Duration::from_millis(500),
        "the leave waited past its budget: {took:?}"
    );
    assert_eq!(
        rnsd.drops(),
        0,
        "rnsd was told to drop a path: {:?}",
        rnsd.asked()
    );
    assert!(node.runtime.route_book().is_marked(&to));
    tokio::time::timeout(Duration::from_secs(10), posting.next_received())
        .await
        .expect("the propagation node receives the held farewell");

    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    posting.stop().await;
    relay.stop().await;
}

/// With no trusted peer, neither a leave nor a bulletin reads rnsd's path table.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_or_a_bulletin_with_no_trusted_peer_reads_no_path_table() {
    use crate::mesh::message::FarewellOutcome;
    use crate::mesh::test_support::FakeRnsd;

    let (addr, relay_handle, _) = loopback_relay().await;
    let rnsd = FakeRnsd::holding(Vec::new()).await;
    let rnsd_dir = TempDir::new("node-no-trusted-rnsd");
    let node = TestNode::new("node-no-trusted")
        .rnsd_port(addr.port())
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .start()
        .await;
    let reads = rnsd.path_table_reads();

    assert_eq!(
        node.runtime.send_farewell().await,
        FarewellOutcome::default()
    );
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "anyone?", None, None, None).unwrap();
    let outcome = node.runtime.broadcast(&bulletin).await.unwrap();
    assert!(outcome.recipients.is_empty(), "{outcome:?}");
    assert_eq!(rnsd.path_table_reads() - reads, 0, "{:?}", rnsd.asked());

    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    relay_handle.abort();
}

/// First contact with a destination this node has not heard: B, restarted with no
/// peer table, learns A only by asking for it.
#[cfg(unix)]
mod first_contact_tests {
    use super::*;
    use crate::mesh::message::FirstContactMiss;
    use crate::mesh::test_support::{
        derived_sighting, pair_where_b_has_not_heard_a, wait_for_peer,
    };

    struct LateJoiner {
        relay: TransportRelay,
        a: StartedRuntime,
        b: StartedRuntime,
        slot_a: Arc<MeshSlot>,
        slot_b: Arc<MeshSlot>,
        to_a: String,
        to_b: String,
    }

    impl LateJoiner {
        async fn start(tag: &str) -> Self {
            let (relay, a, b) = pair_where_b_has_not_heard_a(tag).await;
            let to_a = a.runtime.current_destination_hash();
            let to_b = b.runtime.current_destination_hash();
            let slot_a = Arc::new(MeshSlot::default());
            slot_a.install(a.runtime.clone()).unwrap();
            let slot_b = Arc::new(MeshSlot::default());
            slot_b.install(b.runtime.clone()).unwrap();
            Self {
                relay,
                a,
                b,
                slot_a,
                slot_b,
                to_a,
                to_b,
            }
        }

        async fn assert_b_lacks_a(&self) {
            assert!(
                self.b.runtime.peers().get(&self.to_a).is_none(),
                "B has no row for A"
            );
            assert!(
                !self.b.knows_identity_of(&self.to_a).await,
                "B's transport holds nothing of A"
            );
        }

        fn identity_of_a(&self) -> String {
            self.a
                .runtime
                .transport_identity
                .address_hash()
                .to_hex_string()
        }

        async fn stop(self) {
            self.slot_b.stop().await.unwrap();
            self.slot_a.stop().await.unwrap();
            self.relay.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unheard_destination_is_asked_for_filed_trusted_and_answers_status_both_ways() {
        let pair = LateJoiner::start("first-contact-trust").await;

        let asked = Instant::now();
        let (row, sent_a_path_request) = pair
            .b
            .runtime
            .peer_asking_if_unheard(&pair.to_a)
            .await
            .expect("the relay answers the path request with A's announce");
        assert!(
            asked.elapsed() < PATH_REQUEST_TIMEOUT + Duration::from_secs(1),
            "one path request and a short grace: {:?}",
            asked.elapsed()
        );
        assert_eq!(row.destination_hash, pair.to_a);
        assert_eq!(row.identity_hash, pair.identity_of_a());
        assert!(pair.b.runtime.peers().get(&pair.to_a).is_some());
        assert!(sent_a_path_request);
        let (_, asked_again) = pair
            .b
            .runtime
            .peer_asking_if_unheard(&pair.to_a)
            .await
            .unwrap();
        assert!(!asked_again, "a filed row is returned without asking");

        pair.b
            .runtime
            .trust()
            .trust_destination(
                pair.slot_b.as_ref(),
                &pair.to_a,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect("B trusts A once the row is filed");
        status_round_trip(&pair.slot_b, &pair.slot_a).await;
        status_round_trip(&pair.slot_a, &pair.slot_b).await;
        pair.stop().await;
    }

    /// A send to an unheard instance of an identity trusted for all destinations asks
    /// for it, then judges the identity the answer carries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_to_an_unheard_instance_of_a_trusted_identity_asks_and_is_delivered() {
        let pair = LateJoiner::start("first-contact-send").await;
        trust_both_ways(&pair);

        let message =
            OutboundPeer::new(PeerKind::Message, "first contact", None, None, None).unwrap();
        let outcome = pair.b.runtime.send_peer(&pair.to_a, &message).await;
        assert!(outcome.is_ok(), "the send reached A: {outcome:?}");
        assert!(pair.b.runtime.peers().get(&pair.to_a).is_some());
        pair.stop().await;
    }

    /// An identity trusted for all destinations that A's is not, so the trust list's
    /// general rule would ask the mesh for any unheard session.
    const OTHER_IDENTITY: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    async fn reply_to_a(pair: &LateJoiner, proven: &str) -> Result<SendOutcome, SendError> {
        let message = OutboundPeer::new(PeerKind::Message, "reply", None, None, None).unwrap();
        pair.b
            .runtime
            .send_peer_reply(&pair.to_a, proven, &message)
            .await
    }

    fn b_trusts_other_identity(pair: &LateJoiner) {
        pair.b
            .runtime
            .trust()
            .trust_identity(
                pair.slot_b.as_ref(),
                OTHER_IDENTITY,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
    }

    /// A reply to a sender B has no row for asks the mesh for it when the identity its
    /// message proved is trusted there, and is delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_to_an_unheard_sender_asks_for_its_proven_identity_and_is_delivered() {
        let pair = LateJoiner::start("first-contact-reply").await;
        trust_both_ways(&pair);

        let outcome = reply_to_a(&pair, &pair.identity_of_a()).await;

        assert!(outcome.is_ok(), "the reply reached A: {outcome:?}");
        assert!(pair.b.runtime.peers().get(&pair.to_a).is_some());
        assert_eq!(messages_sent_by_b(&pair).len(), 1);
        pair.stop().await;
    }

    /// The proven identity, not the trust list's general rule, decides whether a reply
    /// may ask for an unheard sender. The relay answers any path request with A's
    /// announce, so B still lacking A shows none was sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_to_an_unheard_sender_whose_identity_is_not_trusted_asks_for_nothing() {
        let pair = LateJoiner::start("first-contact-reply-untrusted").await;
        b_trusts_other_identity(&pair);
        assert!(pair.b.runtime.trust().may_be_asked_for(&pair.to_a));

        let outcome = reply_to_a(&pair, &pair.identity_of_a()).await;

        assert_eq!(
            outcome.err(),
            Some(SendError::NotTrusted {
                destination: pair.to_a.clone(),
                heard: false,
            })
        );
        pair.assert_b_lacks_a().await;
        assert!(messages_sent_by_b(&pair).is_empty());
        pair.stop().await;
    }

    /// A row whose identity is not the one the replied-to message proved is refused,
    /// though that row's identity is trusted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_whose_row_belongs_to_another_identity_is_refused() {
        let pair = LateJoiner::start("first-contact-reply-mismatch").await;
        trust_both_ways(&pair);
        b_trusts_other_identity(&pair);
        pair.b
            .runtime
            .peer_asking_if_unheard(&pair.to_a)
            .await
            .unwrap();

        let outcome = reply_to_a(&pair, OTHER_IDENTITY).await;

        assert_eq!(
            outcome.err(),
            Some(SendError::NotTrusted {
                destination: pair.to_a.clone(),
                heard: true,
            })
        );
        assert!(messages_sent_by_b(&pair).is_empty());
        pair.stop().await;
    }

    /// Trust is judged when the reply goes, not when the message was admitted: a
    /// sender untrusted in between gets no reply, and is not asked for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_to_a_sender_untrusted_since_its_message_was_admitted_is_not_sent() {
        let pair = LateJoiner::start("first-contact-reply-revoked").await;
        trust_both_ways(&pair);
        pair.b
            .runtime
            .trust()
            .untrust_identity(pair.slot_b.as_ref(), &pair.identity_of_a(), false)
            .unwrap();

        let outcome = reply_to_a(&pair, &pair.identity_of_a()).await;

        assert!(
            matches!(outcome, Err(SendError::NotTrusted { .. })),
            "{outcome:?}"
        );
        pair.assert_b_lacks_a().await;
        assert!(messages_sent_by_b(&pair).is_empty());
        pair.stop().await;
    }

    /// B trusts A's identity for all destinations and A trusts B, so a send from B
    /// is taken as soon as it links. B files A from an answered path request and A
    /// has served B nothing, which admits no background card fetch, so no fetch's
    /// pending link can be handed to the send under test.
    fn trust_both_ways(pair: &LateJoiner) {
        pair.b
            .runtime
            .trust()
            .trust_identity(
                pair.slot_b.as_ref(),
                &pair.identity_of_a(),
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        pair.a
            .runtime
            .trust()
            .trust_destination(
                pair.slot_a.as_ref(),
                &pair.to_b,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
    }

    /// The options of each `/message` request B made.
    fn messages_sent_by_b(pair: &LateJoiner) -> Vec<RequestOptions> {
        pair.b
            .runtime
            .requests_made()
            .into_iter()
            .filter(|(path, _)| path == MESSAGE_PATH)
            .map(|(_, options)| options)
            .collect()
    }

    /// A send the user typed right after asking for an unheard instance goes out as a
    /// first contact, so a link that does not come up is tried once more. The path
    /// that ask brought back is known by then, so the route asked for nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_typed_send_to_an_unheard_instance_links_as_a_first_contact() {
        let pair = LateJoiner::start("first-contact-typed-send").await;
        trust_both_ways(&pair);
        let (_, first_contact) = pair
            .b
            .runtime
            .peer_asking_if_unheard(&pair.to_a)
            .await
            .unwrap();
        assert!(first_contact, "B asked for A");

        let message =
            OutboundPeer::new(PeerKind::Message, "first contact", None, None, None).unwrap();
        let outcome = pair
            .b
            .runtime
            .send_peer_foreground(&pair.to_a, &message, first_contact, None)
            .await;
        assert!(outcome.is_ok(), "the send reached A: {outcome:?}");
        let sent = messages_sent_by_b(&pair);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].foreground && sent[0].first_contact,
            "the send's link is a first contact: {sent:?}"
        );
        assert!(!sent[0].path_requested, "{sent:?}");
        pair.stop().await;
    }

    /// A first contact whose path has expired by the time it sends still has its
    /// link ask for that path, so the send reaches A directly instead of failing for
    /// want of one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_contact_whose_path_expired_still_has_its_link_ask_for_it() {
        let pair = LateJoiner::start("first-contact-expired-path").await;
        trust_both_ways(&pair);
        let (_, first_contact) = pair
            .b
            .runtime
            .peer_asking_if_unheard(&pair.to_a)
            .await
            .unwrap();
        assert!(first_contact, "B asked for A");
        assert!(crate::mesh::test_support::expire_path(&pair.b.runtime, &pair.to_a).await);

        let message =
            OutboundPeer::new(PeerKind::Message, "first contact", None, None, None).unwrap();
        let outcome = pair
            .b
            .runtime
            .send_peer_foreground(&pair.to_a, &message, first_contact, None)
            .await
            .expect("the link asked for the expired path and reached A");
        assert_eq!(outcome.via, PeerVia::Direct);
        let sent = messages_sent_by_b(&pair);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].first_contact && !sent[0].path_requested, "{sent:?}");
        pair.stop().await;
    }

    /// Whether a request to `desc` whose link never comes up was tried a second time:
    /// only then does the error name the session it retried to.
    async fn retried(
        runtime: &MeshRuntime,
        desc: &DestinationDesc,
        foreground: bool,
        first_contact: bool,
    ) -> bool {
        let options = RequestOptions {
            link_timeout: Duration::from_secs(1),
            path_requested: false,
            foreground,
            first_contact,
            ..RequestOptions::default()
        };
        match runtime
            .request(desc, "/echo", rmpv::Value::Nil, options)
            .await
        {
            Err(RequestError::LinkActivationTimeout { retried_to, .. }) => retried_to.is_some(),
            other => panic!("the link never comes up: {other:?}"),
        }
    }

    /// Announces a session `identity` holds through `relay`, which does not serve it,
    /// until `runtime` files it: the node then holds a sound path that no link to it
    /// comes up over. Returns the session's hash.
    async fn file_an_unserved_session(
        runtime: &MeshRuntime,
        relay: &crate::mesh::test_support::FakeNode,
        identity: TransportIdentity,
        name: DestinationName,
    ) -> String {
        let mut unserved = SingleInputDestination::new(identity, name);
        let to = unserved.desc.address_hash.to_hex_string();
        let app_data = AnnounceAppData {
            version: 1,
            display_name: Some("Far".to_string()),
        }
        .encode()
        .unwrap();
        // The relay's transport does not hold the session, so its announce goes out
        // as a prepared packet, broadcast as it is; `send_packet` did not reach the
        // node with it. One can leave before the node's client is registered, so it
        // goes again each second until the node files the session.
        let deadline = Instant::now() + INTEROP_TIMEOUT;
        let mut next_announce = Instant::now();
        while runtime.peers().get(&to).is_none() {
            assert!(Instant::now() < deadline, "the node never filed {to}");
            if Instant::now() >= next_announce {
                let packet = unserved.announce(OsRng, Some(&app_data)).unwrap();
                relay
                    .listener
                    .transport
                    .send_prepared_packet_broadcast_with_trace(packet)
                    .await;
                next_announce = Instant::now() + Duration::from_secs(1);
            }
            sleep(POLL).await;
        }
        to
    }

    /// Bytes `transport` has taken in on every interface that were neither an
    /// announce nor a path request.
    async fn other_inbound_bytes(transport: &Transport) -> u64 {
        transport
            .interface_traffic_snapshots()
            .await
            .iter()
            .map(|traffic| {
                traffic
                    .rx_bytes
                    .saturating_sub(traffic.announce_rx_bytes)
                    .saturating_sub(traffic.path_request_rx_bytes)
            })
            .sum()
    }

    /// A session announced over a sound path that no transport serves, so every link
    /// to it stays pending: a request marked a first contact, with no path request of
    /// its own, is tried a second time as it is, in the foreground or the background.
    /// A foreground one not so marked has its path dropped and asked for instead, and
    /// as nothing answers, its retry finds no path and the first error stands.
    /// That one goes last, as the others need the path it drops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_contact_has_its_link_tried_a_second_time() {
        use crate::mesh::test_support::FakeNode;

        let relay = FakeNode::listen().await;
        let started = started_runtime_on("first-contact-retry", relay.listener.port).await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let to = file_an_unserved_session(
            &runtime,
            &relay,
            TransportIdentity::new_from_rand(OsRng),
            session_destination_name(&fresh_instance_id()),
        )
        .await;
        let desc = runtime.resolve_destination(&to).await.unwrap();

        assert!(
            retried(&runtime, &desc, false, true).await,
            "a background first contact"
        );
        assert!(
            retried(&runtime, &desc, true, true).await,
            "a foreground first contact"
        );
        assert!(
            !retried(&runtime, &desc, true, false).await,
            "a foreground request that is no first contact"
        );

        assert!(slot.stop().await.unwrap());
        relay.stop().await;
    }

    /// A session whose sound path leads nowhere since it came back on another socket,
    /// one that answers only a path request: the first link never comes up, so the
    /// node says so, drops its own path and asks for it, and the retry over the path
    /// that answer brings reaches the session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_that_fails_over_a_sound_path_drops_it_asks_and_reaches_the_session() {
        use crate::mesh::test_support::FakeNode;

        let relay = FakeNode::listen().await;
        let started = started_runtime_on("sound-path-moved", relay.listener.port).await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let identity = TransportIdentity::new_from_rand(OsRng);
        let name = session_destination_name(&fresh_instance_id());
        let to = file_an_unserved_session(&runtime, &relay, identity.clone(), name).await;
        // The path must read as learned before the request starts: one learned during
        // it reads as asked for by the request's own link.
        sleep(Duration::from_millis(100)).await;
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let transport = runtime.transport_handle().await.unwrap();
        let mut answers = started.announces().await;

        let options = RequestOptions {
            link_timeout: Duration::from_secs(2),
            foreground: true,
            ..RequestOptions::default()
        };
        let said = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recovering = Arc::new(tokio::sync::Notify::new());
        let (sink, on_said) = (said.clone(), recovering.clone());
        let request = crate::mesh::with_progress(
            Arc::new(move |text: &str| {
                sink.lock().push(text.to_string());
                on_said.notify_one();
            }),
            runtime.request(&desc, "/echo", rmpv::Value::Nil, options),
        );
        relay.script.reply_with([rmpv::Value::from("pong")]);
        // Never announced, so the path the retry uses can only come from the relay
        // answering a path request. Served once the relay has taken in bytes that are
        // neither an announce nor a path request, which only the first link request
        // sends, plus a moment for the relay to drop it: well inside the 2 s link
        // timeout, so it is in place before the path request comes.
        let inbound_bytes = other_inbound_bytes(&relay.listener.transport).await;
        let come_back = async {
            let deadline = Instant::now() + INTEROP_TIMEOUT;
            while other_inbound_bytes(&relay.listener.transport).await <= inbound_bytes {
                assert!(
                    Instant::now() < deadline,
                    "the first link request never reached the relay"
                );
                sleep(Duration::from_millis(1)).await;
            }
            sleep(Duration::from_millis(250)).await;
            relay
                .listener
                .serve_quietly(identity, name, &["/echo"])
                .await;
        };
        // The progress line comes just before the drop, and the path is back one round
        // trip to the relay after it, so the gap is watched at a millisecond's grain.
        let path_gone = timeout(Duration::from_secs(5), async {
            recovering.notified().await;
            while transport.has_path(&desc.address_hash).await {
                sleep(Duration::from_millis(1)).await;
            }
        });
        let (outcome, (), path_gone) = tokio::join!(request, come_back, path_gone);

        assert_eq!(outcome, Ok(rmpv::Value::from("pong")));
        assert_eq!(
            *said.lock(),
            [crate::mesh::routes::stale_route_sentence(
                &runtime.who_at(&to).to_string()
            )]
        );
        assert!(
            path_gone.is_ok(),
            "the node dropped its own path before asking for it"
        );
        assert_eq!(
            relay.script.seen().len(),
            1,
            "the retry's request reached the session"
        );
        let answered = timeout(Duration::from_secs(1), async {
            loop {
                let event = answers.recv().await.unwrap();
                if event.destination.lock().await.desc.address_hash == desc.address_hash {
                    return;
                }
            }
        })
        .await;
        assert!(
            answered.is_ok(),
            "the node asked for the path and was answered"
        );

        assert!(slot.stop().await.unwrap());
        relay.stop().await;
    }

    /// With no grant that could cover the destination, or with the destination
    /// blocked, a send is refused before any path request: it returns at once and B
    /// still holds nothing of A.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_no_grant_could_allow_is_refused_without_asking() {
        let pair = LateJoiner::start("first-contact-refused").await;
        let message =
            OutboundPeer::new(PeerKind::Message, "first contact", None, None, None).unwrap();
        let refused = |outcome: Result<SendOutcome, SendError>| {
            assert!(
                matches!(outcome, Err(SendError::NotTrusted { .. })),
                "{outcome:?}"
            );
        };

        let asked = Instant::now();
        refused(pair.b.runtime.send_peer(&pair.to_a, &message).await);
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        pair.assert_b_lacks_a().await;

        let trust = pair.b.runtime.trust();
        trust
            .trust_identity(
                pair.slot_b.as_ref(),
                &pair.identity_of_a(),
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        trust
            .deny_destination(
                pair.slot_b.as_ref(),
                &pair.to_a,
                None,
                SystemTime::now(),
                false,
            )
            .unwrap();
        let asked = Instant::now();
        refused(pair.b.runtime.send_peer(&pair.to_a, &message).await);
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        pair.assert_b_lacks_a().await;
        pair.stop().await;
    }

    /// The grant B's start seeds for its own identity covers every destination, but
    /// only of B's own identity, so it is no reason to ask for a foreign one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_under_only_the_own_identitys_grant_is_refused_without_asking() {
        let pair = LateJoiner::start("first-contact-own-grant").await;
        let own = pair
            .b
            .runtime
            .transport_identity
            .address_hash()
            .to_hex_string();
        let records = pair.b.runtime.trust().records();
        assert_eq!(
            records
                .iter()
                .map(|record| (record.hash.as_str(), record.all_destinations))
                .collect::<Vec<_>>(),
            vec![(own.as_str(), true)],
            "B's trust list holds only its own seeded grant"
        );
        let message =
            OutboundPeer::new(PeerKind::Message, "first contact", None, None, None).unwrap();

        let asked = Instant::now();
        let outcome = pair.b.runtime.send_peer(&pair.to_a, &message).await;
        assert!(
            matches!(outcome, Err(SendError::NotTrusted { .. })),
            "{outcome:?}"
        );
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        pair.assert_b_lacks_a().await;
        pair.stop().await;
    }

    /// A row swept after `PEER_TTL` leaves the transport's path standing. Asking for
    /// the destination still sends a path request, and A's answer files the row
    /// again; the held path alone would file nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_destination_the_transport_holds_without_a_row_is_asked_for_and_filed_again() {
        let relay = TransportRelay::start().await;
        let a = started_runtime_on("first-contact-held-a", relay.port).await;
        let b = started_runtime_on("first-contact-held-b", relay.port).await;
        let to_a = a.runtime.current_destination_hash();
        let peers = b.runtime.peers();
        wait_for_peer(&b.runtime, &to_a).await;
        assert_eq!(
            peers.sweep(SystemTime::now() + PEER_TTL + Duration::from_secs(60)),
            vec![to_a.clone()]
        );
        assert!(peers.get(&to_a).is_none());
        assert!(
            b.runtime.path_known(&to_a).await,
            "the transport still holds a path to A"
        );

        let asked = Instant::now();
        let (row, sent_a_path_request) = b
            .runtime
            .peer_asking_if_unheard(&to_a)
            .await
            .expect("A answers the path request and is filed again");
        assert!(
            asked.elapsed() < PATH_REQUEST_TIMEOUT,
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(row.destination_hash, to_a);
        assert!(peers.get(&to_a).is_some());
        assert!(sent_a_path_request, "a swept row is asked for again");

        for started in [b, a] {
            let slot = Arc::new(MeshSlot::default());
            slot.install(started.runtime.clone()).unwrap();
            slot.stop().await.unwrap();
        }
        relay.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_destination_nothing_answers_for_is_given_up_within_the_path_request_bound() {
        let relay = TransportRelay::start().await;
        let started = started_runtime_on("first-contact-unreachable", relay.port).await;
        let stranger =
            derived_sighting("first-contact-unreachable-stranger", None).destination_hash;

        let asked = Instant::now();
        assert_eq!(
            started
                .runtime
                .peer_asking_if_unheard(&stranger)
                .await
                .err(),
            Some(FirstContactMiss::NoAnswer)
        );
        let waited = asked.elapsed();
        assert!(
            waited >= PATH_REQUEST_TIMEOUT
                && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(2),
            "{waited:?}"
        );
        assert!(started.runtime.peers().get(&stranger).is_none());

        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        slot.stop().await.unwrap();
        relay.stop().await;
    }
}

/// The peer table is no gate on resolving: a destination the transport does not hold
/// is asked for once, row or no row. The cached twin a listing uses returns `None` at
/// once for either, so a sweep over silent peers never pays the path-request wait.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_destination_the_transport_lacks_is_asked_for_once_and_the_cached_resolve_never_asks() {
    use crate::mesh::test_support::derived_sighting;

    let relay = TransportRelay::start().await;
    let started = started_runtime_on("node-resolve-no-ask", relay.port).await;
    let runtime = started.runtime.clone();
    let peers = runtime.peers();

    let stranger = derived_sighting("node-resolve-no-ask-stranger", None).destination_hash;
    let asked = Instant::now();
    assert!(
        runtime
            .resolve_destination_cached(&stranger)
            .await
            .is_none()
    );
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "the cached resolve of a destination without a row does not wait: {:?}",
        asked.elapsed()
    );
    let asked = Instant::now();
    assert!(runtime.resolve_destination(&stranger).await.is_none());
    assert!(
        asked.elapsed() >= PATH_REQUEST_TIMEOUT,
        "a destination without a row is still asked for: {:?}",
        asked.elapsed()
    );

    let silent = derived_sighting("node-resolve-no-ask-silent", Some("Sol"));
    let silent_destination = silent.destination_hash.clone();
    peers.observe(silent, SystemTime::now());
    let asked = Instant::now();
    assert!(
        runtime
            .resolve_destination_cached(&silent_destination)
            .await
            .is_none()
    );
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "the cached resolve does not wait: {:?}",
        asked.elapsed()
    );

    // The waiting resolve on the same row does ask.
    let asked = Instant::now();
    assert!(
        runtime
            .resolve_destination(&silent_destination)
            .await
            .is_none()
    );
    assert!(asked.elapsed() >= PATH_REQUEST_TIMEOUT);

    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.stop().await.unwrap();
    relay.stop().await;
}

/// Without a row the description is the transport's: a peer whose row the sweep has
/// aged out still resolves, at once, for as long as the transport holds what its
/// announce taught.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_whose_row_was_swept_still_resolves_through_the_transport() {
    let stub = PeerStub::listen("node-resolve-swept-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-resolve-swept", stub.port()).await;
    let runtime = started.runtime.clone();
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    let desc = runtime.resolve_destination(&to).await.unwrap();
    assert_eq!(desc.address_hash.to_hex_string(), to);

    assert_eq!(peers.sweep(SystemTime::now() + PEER_TTL), vec![to.clone()]);
    assert!(peers.get(&to).is_none());

    let asked = Instant::now();
    let cached = runtime.resolve_destination_cached(&to).await.unwrap();
    let again = runtime.resolve_destination(&to).await.unwrap();
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "a held description is not asked for: {:?}",
        asked.elapsed()
    );
    assert_eq!(cached.address_hash, desc.address_hash);
    assert_eq!(again.address_hash, desc.address_hash);
    assert_eq!(
        again.name.as_name_hash_slice(),
        desc.name.as_name_hash_slice()
    );

    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.stop().await.unwrap();
}

/// A filed peer, trusted both ways, whose path this node's transport has dropped while
/// it keeps the description: what a held peer looks like once its route has expired.
#[cfg(unix)]
async fn held_peer_whose_path_expired(
    tag: &str,
) -> (PeerStub, StartedRuntime, Arc<MeshSlot>, DestinationDesc) {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on(tag, stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    stub.wait_to_be_filed(&runtime.peers(), &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let desc = runtime.resolve_destination(&to).await.unwrap();
    let transport = runtime.transport_handle().await.unwrap();
    assert!(
        transport.expire_path(&desc.address_hash).await,
        "the announce left a path to expire"
    );
    assert!(!transport.has_path(&desc.address_hash).await);
    (stub, started, slot, desc)
}

/// A held description whose path expired still resolves at once and asks nothing, and
/// the request to it asks the network for the path once, inside its link: the peer
/// answers, the link is tried again and the message is delivered directly, well
/// inside one `PATH_REQUEST_TIMEOUT`. The peer is resolved by its stored key, which
/// asked nothing because the description was held, so the link is the one that asks.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_destination_whose_path_expired_resolves_at_once_and_its_request_asks_for_the_path()
{
    let (stub, started, slot, desc) =
        held_peer_whose_path_expired("node-resolve-stale-reachable").await;
    let runtime = started.runtime.clone();
    let to = stub.destination_hex();

    let asked = Instant::now();
    let resolved = runtime.resolve_destination(&to).await;
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "a held description is answered at once: {:?}",
        asked.elapsed()
    );
    assert_eq!(resolved.unwrap().address_hash, desc.address_hash);

    let message = OutboundPeer::new(PeerKind::Message, "still here", None, None, None).unwrap();
    let asked = Instant::now();
    let sent = runtime.send_peer(&to, &message).await.unwrap();
    let waited = asked.elapsed();

    assert_eq!(sent.via, PeerVia::Direct);
    assert!(
        waited < PATH_REQUEST_TIMEOUT,
        "one answered path request, not a timed-out one: {waited:?}"
    );
    let transport = runtime.transport_handle().await.unwrap();
    assert!(transport.has_path(&desc.address_hash).await);
    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].content, "still here");

    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// The same held peer with nothing left to answer for it: the request's one path
/// request goes unanswered, so it fails as `LinkNotOpened` naming no known path after
/// one `PATH_REQUEST_TIMEOUT`, not at once and not after a second wait.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_destination_whose_path_expired_and_whose_peer_is_gone_fails_after_one_path_request()
{
    let (stub, started, slot, desc) =
        held_peer_whose_path_expired("node-resolve-stale-unreachable").await;
    let runtime = started.runtime.clone();
    stub.stop().await;

    let asked = Instant::now();
    let result = runtime
        .request(&desc, "/echo", rmpv::Value::Nil, RequestOptions::default())
        .await;
    let waited = asked.elapsed();

    assert!(
        matches!(&result, Err(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
        "{result:?}"
    );
    assert!(
        waited >= PATH_REQUEST_TIMEOUT && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
        "the request waited {waited:?} for the path request"
    );

    assert!(slot.stop().await.unwrap());
}

/// The same held peer, marked as having said it left while it answers path requests:
/// a foreground request waits on the path request it sends, so the session that is
/// back is reached on the request the user typed. A background request in the same
/// setup sends the path request without waiting and fails at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_session_that_answers_the_path_request_is_reached_on_the_same_foreground_request() {
    let message = OutboundPeer::new(PeerKind::Message, "back again", None, None, None).unwrap();

    let (stub, started, slot, desc) = held_peer_whose_path_expired("node-left-foreground").await;
    let runtime = started.runtime.clone();
    runtime.peers().mark_left(
        &stub.destination_hex(),
        FarewellTime::Stamped(SystemTime::now()),
    );
    let foreground = RequestOptions {
        foreground: true,
        ..RequestOptions::default()
    };
    let reply = runtime
        .request(
            &desc,
            MESSAGE_PATH,
            to_request_body(&message, unix_now()),
            foreground,
        )
        .await;
    assert!(
        matches!(&reply, Ok(reply) if is_received_reply(reply, &message.id)),
        "{reply:?}"
    );
    assert_eq!(stub.seen().len(), 1);
    assert!(slot.stop().await.unwrap());
    stub.stop().await;

    let (stub, started, slot, desc) = held_peer_whose_path_expired("node-left-background").await;
    let runtime = started.runtime.clone();
    runtime.peers().mark_left(
        &stub.destination_hex(),
        FarewellTime::Stamped(SystemTime::now()),
    );
    let asked = Instant::now();
    let result = runtime
        .request(
            &desc,
            MESSAGE_PATH,
            to_request_body(&message, unix_now()),
            RequestOptions::default(),
        )
        .await;
    let waited = asked.elapsed();
    assert!(
        matches!(&result, Err(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
        "{result:?}"
    );
    assert!(
        waited < GONE_PATH_GRACE,
        "a background request does not wait on the path request: {waited:?}"
    );
    assert!(stub.seen().is_empty());
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// A session that said it left and that nothing answers for: a foreground request
/// waits out `GONE_PATH_GRACE` on the path request it sends, then fails naming no
/// known path without a second wait.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreground_request_to_a_gone_session_fails_after_about_the_gone_path_grace() {
    let (stub, started, slot, desc) =
        held_peer_whose_path_expired("node-gone-foreground-silent").await;
    let runtime = started.runtime.clone();
    runtime.peers().mark_left(
        &stub.destination_hex(),
        FarewellTime::Stamped(SystemTime::now()),
    );
    stub.stop().await;
    let foreground = RequestOptions {
        foreground: true,
        ..RequestOptions::default()
    };
    assert!(foreground.link_timeout > GONE_PATH_GRACE);

    let asked = Instant::now();
    let result = runtime
        .request(&desc, "/echo", rmpv::Value::Nil, foreground)
        .await;
    let waited = asked.elapsed();

    assert!(
        matches!(&result, Err(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
        "{result:?}"
    );
    assert!(
        waited >= GONE_PATH_GRACE && waited < GONE_PATH_GRACE + Duration::from_secs(2),
        "the foreground request waited {waited:?} for the path"
    );
    assert!(slot.stop().await.unwrap());
}

/// The same silent gone session under a link timeout shorter than `GONE_PATH_GRACE`:
/// the foreground wait stops at the link timeout instead.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_link_timeout_caps_the_gone_path_grace() {
    let (stub, started, slot, desc) =
        held_peer_whose_path_expired("node-gone-foreground-capped").await;
    let runtime = started.runtime.clone();
    runtime.peers().mark_left(
        &stub.destination_hex(),
        FarewellTime::Stamped(SystemTime::now()),
    );
    stub.stop().await;
    let link_timeout = Duration::from_millis(500);
    let foreground = RequestOptions {
        foreground: true,
        link_timeout,
        ..RequestOptions::default()
    };

    let asked = Instant::now();
    let result = runtime
        .request(&desc, "/echo", rmpv::Value::Nil, foreground)
        .await;
    let waited = asked.elapsed();

    assert!(
        matches!(&result, Err(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
        "{result:?}"
    );
    assert!(
        waited >= link_timeout && waited < link_timeout + Duration::from_secs(1),
        "the foreground request waited {waited:?}, past its {link_timeout:?} link timeout"
    );
    assert!(waited < GONE_PATH_GRACE, "{waited:?}");
    assert!(slot.stop().await.unwrap());
}

/// After a restart the runtime has heard no announce, so its transport holds neither
/// the peer's description nor a path, and the key the peer table kept is what resolves
/// it. The one path request the resolve sends is answered by the peer, and the
/// description returned is the one rebuilt from the stored key.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_node_resolves_a_peer_by_its_stored_key_once_a_path_request_is_answered() {
    let stub = PeerStub::listen(
        "node-resolve-stored-key-stub",
        TcpServer::DEFAULT_CLIENT_MTU,
    )
    .await;
    let mut started = started_runtime_on("node-resolve-stored-key", stub.port()).await;
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    stub.wait_to_be_filed(&started.runtime.peers(), &to).await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    started.restart_on(stub.port()).await;

    let stored = started
        .runtime
        .peers()
        .get(&to)
        .expect("the row is read back from peers.json");
    let expected = stored
        .verified_destination()
        .expect("the announce's key was stored with the row and verifies");
    let hash = expected.address_hash;
    let transport = started.runtime.transport_handle().await.unwrap();
    assert!(!started.knows_identity_of(&to).await);
    assert!(transport.destination_desc(&hash).await.is_none());
    assert!(!transport.has_path(&hash).await);

    let desc = started
        .runtime
        .resolve_destination(&to)
        .await
        .expect("the peer answers the path request");

    assert_eq!(desc.address_hash, hash);
    assert_eq!(
        desc.identity.to_hex_string(),
        expected.identity.to_hex_string()
    );
    assert_eq!(
        desc.name.as_name_hash_slice(),
        expected.name.as_name_hash_slice()
    );
    assert!(transport.has_path(&hash).await);

    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.stop().await.unwrap();
    stub.stop().await;
}

/// The same restart with the peer marked as having said it left: its transport holds
/// neither its description nor a path, so the send waits on the path request the
/// resolve sends as it would for any peer, and the peer, which answers it, is reached
/// over the link on that same send.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_peer_known_by_its_stored_key_that_answers_the_path_request_is_reached_on_the_same_send()
 {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-left-stored-key-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let mut started = started_runtime_on("node-left-stored-key", stub.port()).await;
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    stub.wait_to_be_filed(&started.runtime.peers(), &to).await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    assert!(slot.stop().await.unwrap());
    started.restart_on(stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    assert_eq!(
        runtime
            .peers()
            .mark_left(&to, FarewellTime::Stamped(SystemTime::now())),
        LeftMark::Marked
    );
    let hash = AddressHash::new_from_hex_string(&to).unwrap();
    let transport = runtime.transport_handle().await.unwrap();
    assert!(transport.destination_desc(&hash).await.is_none());
    assert!(!transport.has_path(&hash).await);
    let message = OutboundPeer::new(PeerKind::Message, "back yet?", None, None, None).unwrap();

    let sent = runtime.send_peer(&to, &message).await;

    assert_eq!(
        sent,
        Ok(SendOutcome {
            id: message.id.clone(),
            via: PeerVia::Direct,
            departed: None,
        })
    );
    assert_eq!(stub.seen().len(), 1);

    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// A reference the send never carried is not left lent: the one-off grant written
/// before the send is taken back when the send fails, and the error is the send's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lend_whose_send_fails_takes_the_grant_back() {
    use crate::mesh::message::SendError;

    let started = started_runtime("node-lend-unsent").await;
    let runtime = &started.runtime;
    let destination = "ab".repeat(16);
    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: None,
        content: "see the attached".to_string(),
        fields: None,
        parts: vec![RawPart::File {
            name: "docs/big.md".to_string(),
            size: 4_096,
            sha256: [7u8; 32],
            bytes: None,
            reference: Some("docs/big.md".to_string()),
        }],
        thread: None,
        disposition: None,
        retry_after: None,
    };
    // The send fails on trust before any link, so whether it is a first contact
    // does not matter.
    let first_contact = false;

    let err = runtime
        .send_peer_lending_reference(&destination, &message, first_contact, None)
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(
        err,
        SendError::NotTrusted {
            destination: destination.clone(),
            heard: false,
        }
        .to_string()
    );
    assert!(runtime.serving().grants().list().unwrap().is_empty());
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

#[cfg(unix)]
fn fires_of<'a>(
    fired: &'a [(HookEvent, Vec<(&'static str, String)>)],
    event: HookEvent,
) -> Vec<&'a Vec<(&'static str, String)>> {
    fired
        .iter()
        .filter(|(fired_event, _)| *fired_event == event)
        .map(|(_, envs)| envs)
        .collect()
}

/// A trusted, reachable peer: a message reports once through `mesh.message.sent`, a
/// bulletin once through `mesh.bulletin.sent`, and neither carries the content.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_peer_fires_message_sent_and_broadcast_fires_bulletin_sent_alone() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-sent-hook-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-sent-hook", stub.port()).await;
    let runtime = started.runtime.clone();
    let sink = RecordingHookSink::attach(runtime.hooks());
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    sink.drain();
    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: Some("hello".to_string()),
        content: "the secret words for the peer".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };

    let sent = runtime.send_peer(&to, &message).await.unwrap();

    assert_eq!(sent.via, PeerVia::Direct);
    let fired = sink.drain();
    let sent_fires = fires_of(&fired, HookEvent::MeshMessageSent);
    assert_eq!(sent_fires.len(), 1, "{fired:?}");
    assert!(fires_of(&fired, HookEvent::MeshMessageFailed).is_empty());
    let envs = sent_fires[0];
    assert_eq!(env_value(envs, "COYOTE_MESH_VIA"), Some("direct"));
    assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_KIND"), Some("message"));
    assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_ID"), Some("m-1"));
    assert_eq!(
        env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
        Some(to.as_str())
    );
    for (key, value) in envs {
        assert!(
            !value.contains(&message.content) && !value.contains("hello"),
            "{key}={value} carries the message"
        );
    }

    let bulletin = OutboundPeer {
        kind: PeerKind::Bulletin,
        id: "b-1".to_string(),
        in_reply_to: None,
        title: None,
        content: "the bulletin words for everyone".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };

    let outcome = runtime.broadcast(&bulletin).await.unwrap();

    assert_eq!(outcome.recipients.len(), 1, "{:?}", outcome.recipients);
    let fired = sink.drain();
    let bulletin_fires = fires_of(&fired, HookEvent::MeshBulletinSent);
    assert_eq!(bulletin_fires.len(), 1, "{fired:?}");
    assert!(
        fires_of(&fired, HookEvent::MeshMessageSent).is_empty()
            && fires_of(&fired, HookEvent::MeshMessageFailed).is_empty(),
        "the per-recipient sends of a bulletin report nothing of their own: {fired:?}"
    );
    let envs = bulletin_fires[0];
    assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_ID"), Some("b-1"));
    assert_eq!(env_value(envs, "COYOTE_MESH_RECIPIENTS"), Some("1"));
    assert_eq!(env_value(envs, "COYOTE_MESH_DELIVERED"), Some("1"));
    assert_eq!(env_value(envs, "COYOTE_MESH_STORED"), Some("0"));
    assert_eq!(env_value(envs, "COYOTE_MESH_UNREACHABLE"), Some("0"));
    assert_eq!(env_value(envs, "COYOTE_MESH_REFUSED"), Some("0"));
    for (key, value) in envs {
        assert!(
            !value.contains(&bulletin.content),
            "{key}={value} carries the bulletin"
        );
    }
    let seen = stub.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// Once `start` has built the request handler, every `abandon_start` below it hands
/// the handler over, so an unwinding start drains it like `stop` does; only the
/// failure before the handler exists passes `None`. The scan reads production code
/// only, so this test module's own spelling of the construction is not a match.
#[test]
fn every_abandon_after_the_handler_exists_drains_it() {
    let code = node_module_code();
    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let handler = "let request_handler = Arc::new(LibraryHandler::new(";
    let constructions: usize = code
        .iter()
        .flat_map(|(_, lines)| lines)
        .map(|line| line.matches(handler).count())
        .sum();
    assert_eq!(constructions, 1, "one handler construction in the node");
    let mut starts: Vec<source_scan::Function> =
        source_scan::function_definitions_named("start", &roots)
            .into_iter()
            .filter(|start| start.text.contains(handler))
            .collect();
    assert_eq!(
        starts.len(),
        1,
        "exactly one `start` in the node constructs the request handler"
    );
    let start = starts.remove(0);
    let (before, after) = start
        .text
        .split_once(handler)
        .expect("start constructs the handler");
    let call = "abandon_start(";
    let early: Vec<&str> = before
        .match_indices(call)
        .map(|(at, _)| &before[at..])
        .collect();
    assert_eq!(early.len(), 1, "exactly one abandon before the handler");
    assert!(
        early[0].starts_with(&format!("{call}Arc::new(transport), Vec::new(), None)")),
        "the abandon before the handler passes None: {}",
        early[0]
    );
    let calls: Vec<&str> = after
        .match_indices(call)
        .map(|(at, _)| &after[at..])
        .collect();
    assert!(!calls.is_empty(), "start unwinds after the handler exists");
    for call in calls {
        let args = call.split(')').next().unwrap_or_default();
        assert!(
            args.contains("Some(&request_handler"),
            "an abandon after the handler exists must drain it: {args}"
        );
    }
}

/// A propagation node is named `propagation node <hash8>`, with `(configured)` when
/// `mesh.propagation_nodes` pins it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_propagation_node_is_labelled_by_its_short_hash_and_whether_it_is_configured() {
    let pinned = "9af2fd9114dc43947dbcfb810276a19c";
    let started = crate::mesh::test_support::started_runtime_with("node-pn-label", |config| {
        config.propagation_nodes = vec![pinned.to_string()];
    })
    .await;
    let runtime = &started.runtime;
    assert_eq!(
        runtime.propagation_node_label(pinned),
        "mailbox server 9af2fd91 (configured)"
    );
    assert_eq!(
        runtime.propagation_node_label(&"ab".repeat(16)),
        "mailbox server abababab"
    );
    runtime.shutdown().await.unwrap();
}

/// A lone session's table holds no row of its own, so what it lists and resolves is
/// the whole table.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lone_session_lists_its_whole_table() {
    let started = crate::mesh::test_support::started_runtime("node-lone-listed").await;
    let runtime = started.runtime.clone();
    let stranger = runtime.own_session_sighting("elsewhere", "Laptop");
    let stranger_dest = stranger.destination_hash.clone();
    runtime.peers().observe(stranger, SystemTime::now());
    assert_eq!(runtime.listed_peers(), runtime.peers().snapshot());
    assert_eq!(
        runtime.listed_peer(&stranger_dest),
        runtime.peers().get(&stranger_dest)
    );
    assert!(runtime.listed_peer(&stranger_dest).is_some());
    runtime.shutdown().await.unwrap();
}

/// Files this session's own row as a sibling session sharing the home would, and
/// checks the own identity's grant lets it past the trust check.
#[cfg(unix)]
fn sibling_filed_own_row(runtime: &MeshRuntime) {
    let own = runtime.current_destination_hash();
    let sighting = runtime.own_session_sighting(&runtime.current_instance_id(), "me");
    runtime.peers().observe(sighting, SystemTime::now());
    let record = runtime
        .peers()
        .get(&own)
        .expect("the sibling filed the own row");
    assert_eq!(
        runtime
            .trust()
            .authorize(&record.identity_hash, &own)
            .decision,
        Decision::Allow,
        "the own row passes the trust check"
    );
}

/// The own row is no bulletin recipient, even with a path to it. A trusted stub this
/// node holds a path to stands in for that row, since the transport files no path to
/// the destination it serves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_sends_no_bulletin_to_the_own_row_it_holds_a_path_to() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-own-row-bulletin-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-own-row-bulletin", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.announce(Some("Stub")).await;
    let own = stub.destination_hex();
    stub.wait_to_be_filed(&runtime.peers(), &own).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &own,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    runtime.take_as_own_destination(&own);
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "to everyone", None, None, None).unwrap();

    let outcome = runtime.broadcast(&bulletin).await.unwrap();

    assert!(
        outcome.recipients.is_empty(),
        "{own}: {:?}",
        outcome.recipients
    );
    runtime.shutdown().await.unwrap();
}

/// Leaving the mesh tells a sibling-filed own row nothing: it is not among the
/// farewell's audience, so no leg is built for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_sends_no_farewell_to_a_sibling_filed_own_row() {
    let started = crate::mesh::test_support::started_runtime("node-own-row-farewell").await;
    let runtime = started.runtime.clone();
    sibling_filed_own_row(&runtime);

    let outcome = runtime.send_farewell().await;

    assert_eq!(outcome, crate::mesh::message::FarewellOutcome::default());
    runtime.shutdown().await.unwrap();
}

/// A session that joins again under its own destination, in a home whose peer table a
/// running sibling filed that destination's farewell in, finds its own row not left;
/// a farewell for its own destination heard while it runs changes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_never_reads_its_own_farewell() {
    install_log_collector();
    let relay = TransportRelay::start().await;
    let mut started =
        crate::mesh::test_support::started_runtime_on("node-own-farewell", relay.port).await;
    let first = started.runtime.clone();
    let own = first.current_destination_hash();
    let sighting = first.own_session_sighting(&first.current_instance_id(), "me");
    first
        .peers()
        .observe(sighting, SystemTime::now() - Duration::from_secs(600));
    assert_eq!(
        first.peers().mark_left(
            &own,
            FarewellTime::Arrived(SystemTime::now() - Duration::from_secs(60))
        ),
        LeftMark::Marked,
        "the sibling filed this session's farewell"
    );
    first.peers().persist_if_dirty().unwrap();
    first.shutdown().await.unwrap();

    started.restart_on(relay.port).await;
    let again = started.runtime.clone();
    assert_eq!(
        again.current_destination_hash(),
        own,
        "the same destination"
    );
    assert!(
        again
            .peers()
            .get(&own)
            .is_some_and(|row| row.left_at.is_none()),
        "own row not left: {:?}",
        again.peers().get(&own)
    );

    let slot = Arc::new(MeshSlot::default());
    slot.install(again.clone()).unwrap();
    let first_told = debug_snapshot().len();
    slot.note_farewell(Farewell {
        message_id: "bye".to_string(),
        source_identity: again.fingerprint().to_string(),
        source_destination: own.clone(),
        via: PeerVia::Direct,
        received_at: SystemTime::now(),
        sent_at: SystemTime::now(),
    });
    assert_eq!(
        again.peers().get(&own).unwrap().left_at,
        None,
        "a farewell for this session while it runs is ignored"
    );
    assert_eq!(
        debug_snapshot()[first_told..]
            .iter()
            .filter(|line| line.contains("for this session's own destination"))
            .count(),
        1,
        "the first is logged"
    );
    let before = debug_snapshot().len();
    for id in ["bye-again", "bye-a-third-time"] {
        slot.note_farewell(Farewell {
            message_id: id.to_string(),
            source_identity: again.fingerprint().to_string(),
            source_destination: own.clone(),
            via: PeerVia::Direct,
            received_at: SystemTime::now(),
            sent_at: SystemTime::now(),
        });
    }
    assert_eq!(again.peers().get(&own).unwrap().left_at, None);
    let told = debug_snapshot()[before..]
        .iter()
        .filter(|line| line.contains("for this session's own destination"))
        .count();
    assert_eq!(told, 0, "logged once, at the first: {told}");
    assert!(slot.stop().await.unwrap());
    relay.stop().await;
}

/// A node always reads the local rnsd it joined, so its upstream watch can greet.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_always_reads_the_local_rnsd() {
    let relay = TransportRelay::start().await;
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-private-loopback-reader")
        .rnsd_port(relay.port)
        .options(short_connect())
        .start()
        .await;
    assert!(runtime.rnsd_reader().is_some());
    runtime.shutdown().await.unwrap();
    relay.stop().await;
}

/// A node configured with `mesh.rnsd.port` attaches to the shared instance on that
/// loopback port, whatever the platform.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_rnsd_port_joins_the_shared_instance_over_loopback_tcp() {
    let relay = TransportRelay::start().await;
    let config: MeshConfig =
        serde_yaml::from_str(&format!("rnsd: {{port: {}}}", relay.port)).unwrap();
    let TestNodeAttempt {
        tmp: _tmp,
        session: _session,
        result,
    } = TestNode::new("node-rnsd-port")
        .config(config)
        .options(short_connect())
        .try_start()
        .await;
    let runtime = result.expect("the node joins the shared instance on the configured port");
    assert_eq!(
        runtime.interfaces(),
        vec![format!("mesh service at 127.0.0.1:{}", relay.port)]
    );
    runtime.shutdown().await.unwrap();
    relay.stop().await;
}

#[tokio::test]
async fn start_refuses_invalid_config_before_touching_disk() {
    let TestNodeAttempt {
        tmp,
        session,
        result,
    } = TestNode::new("node-invalid")
        .config(MeshConfig {
            rnsd: MeshRnsd {
                port: Some(0),
                instance: None,
            },
            ..MeshConfig::default()
        })
        .try_start()
        .await;
    let identity_path = mesh_paths(&tmp).identity_path;

    let err = result
        .err()
        .expect("rnsd.port 0 must be refused")
        .to_string();

    assert!(err.contains("mesh.rnsd.port"), "{err}");
    assert!(!tmp.path.join("cache").exists());
    assert!(!identity_path.exists());
    assert_eq!(session.mesh_instance_id(), None);
}

#[tokio::test]
async fn start_refuses_invisible_display_name_before_touching_disk() {
    let TestNodeAttempt {
        tmp,
        session,
        result,
    } = TestNode::new("node-invisible-name")
        .config(MeshConfig {
            display_name: Some("Al\u{202E}ex".into()),
            ..MeshConfig::default()
        })
        .try_start()
        .await;
    let identity_path = mesh_paths(&tmp).identity_path;

    let err = result
        .err()
        .expect("a display name with a bidi override must be refused")
        .to_string();

    assert!(err.contains("mesh.display_name"), "{err}");
    assert!(!tmp.path.join("cache").join("mesh").exists());
    assert!(!identity_path.exists());
    assert_eq!(session.mesh_instance_id(), None);
}

/// Starts a node for a session already holding `instance_id`, so a test can plant
/// that instance's files before the start opens them.
async fn start_as_instance(
    tmp: &TempDir,
    config: &MeshConfig,
    instance_id: &str,
) -> Result<Arc<MeshRuntime>> {
    let mut session = Session::default();
    session.set_mesh_instance_id(instance_id.to_string());
    MeshRuntime::start(
        config,
        true,
        &mut session,
        mesh_paths(tmp),
        NodeOptions::default(),
    )
    .await
}

fn plant(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn start_opens_grants_before_sent_threads_and_files_no_row_when_grants_fail() {
    let tmp = TempDir::new("node-start-grants-fail");
    let paths = mesh_paths(&tmp);
    let instance_id = "ab".repeat(16);
    let grants = GrantStore::new(&paths.cache_dir, &instance_id);
    plant(grants.path(), "not a grant record\n");
    let shared_sent_threads = mesh_cache_dir(&paths.cache_dir).join("sent-threads.json");
    plant(
        &shared_sent_threads,
        r#"{"version":1,"sent":[],"received":[]}"#,
    );

    let err = start_as_instance(&tmp, &rnsd_config(1), &instance_id)
        .await
        .err()
        .expect("a corrupt grants file must refuse the start");
    let err = format!("{err:#}");

    assert!(
        err.contains(&format!("Mesh grant store '{}'", grants.path().display())),
        "{err}"
    );
    assert!(
        shared_sent_threads.exists(),
        "the sent-threads open, which deletes the shared leftover, never ran"
    );
    assert!(
        !instances::sessions_by_instance(&paths.cache_dir).contains_key(&instance_id),
        "a failed start files no registry row"
    );
    assert!(
        InstanceLock::acquire(&paths.cache_dir, &instance_id).is_ok(),
        "a failed start releases its instance lock"
    );
    assert!(
        paths.identity_path.exists(),
        "the stores open after the identity is minted"
    );
}

#[tokio::test]
async fn start_opens_sent_threads_before_the_card_refusals() {
    let tmp = TempDir::new("node-start-sent-threads-fail");
    let paths = mesh_paths(&tmp);
    let instance_id = "ab".repeat(16);
    let sent_threads =
        mesh_cache_dir(&paths.cache_dir).join(format!("sent-threads-{instance_id}.json"));
    plant(&sent_threads, r#"{"version":99,"sent":[],"received":[]}"#);
    plant(
        &card_refusals_path(&paths.cache_dir, &instance_id),
        "not json",
    );

    let err = start_as_instance(&tmp, &rnsd_config(1), &instance_id)
        .await
        .err()
        .expect("a sent-threads list of another version must refuse the start");
    let err = format!("{err:#}");

    assert!(
        err.contains(&format!(
            "Mesh sent-threads list '{}' is version 99",
            sent_threads.display()
        )),
        "{err}"
    );
}

#[tokio::test]
async fn start_opens_the_card_refusals_before_it_prunes_the_envoy_memory() {
    let tmp = TempDir::new("node-start-card-refusals-fail");
    let paths = mesh_paths(&tmp);
    let instance_id = "ab".repeat(16);
    let card_refusals = card_refusals_path(&paths.cache_dir, &instance_id);
    let config = MeshConfig {
        envoy_memory: EnvoyMemoryConfig {
            enabled: true,
            ttl_hours: 1,
            ..EnvoyMemoryConfig::default()
        },
        ..rnsd_config(1)
    };
    let planted =
        EnvoySessions::open(&paths.cache_dir, &instance_id, &config.envoy_memory).unwrap();
    planted
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "stale",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    plant(&card_refusals, "not json");

    let err = start_as_instance(&tmp, &config, &instance_id)
        .await
        .err()
        .expect("a corrupt card-refusal list must refuse the start");
    let err = format!("{err:#}");

    assert!(
        err.contains(&format!(
            "Mesh card-refusal list '{}'",
            card_refusals.display()
        )),
        "{err}"
    );
    assert!(
        remembered_record(&planted, "stale").exists(),
        "the envoy memory is pruned only after the card refusals open"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn start_refused_by_a_held_instance_lock_touches_neither_identity_nor_stores() {
    let tmp = TempDir::new("node-start-lock-held");
    let paths = mesh_paths(&tmp);
    let instance_id = "ab".repeat(16);
    let _held = InstanceLock::acquire(&paths.cache_dir, &instance_id).unwrap();
    let shared_sent_threads = mesh_cache_dir(&paths.cache_dir).join("sent-threads.json");
    plant(
        &shared_sent_threads,
        r#"{"version":1,"sent":[],"received":[]}"#,
    );

    let err = start_as_instance(&tmp, &rnsd_config(1), &instance_id)
        .await
        .err()
        .expect("a held instance lock must refuse the start");

    assert_eq!(
        err.to_string(),
        "This session already has mesh enabled in this Coyote process. Run `.mesh off` first, then `.mesh on` to start it again."
    );
    assert!(shared_sent_threads.exists());
    assert!(!paths.identity_path.exists());
}

#[tokio::test]
async fn start_with_function_calling_disabled_is_refused() {
    let TestNodeAttempt {
        tmp,
        session: _session,
        result,
    } = TestNode::new("node-no-fc")
        .config(rnsd_config(1))
        .function_calling(false)
        .try_start()
        .await;
    let identity_path = mesh_paths(&tmp).identity_path;

    let err = result
        .err()
        .expect("a node without function calling must be refused")
        .to_string();

    assert!(err.contains("function_calling_support"), "{err}");
    assert!(!tmp.path.join("cache").exists());
    assert!(!identity_path.exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_naming_the_unreachable_local_rnsd() {
    let port = closed_port().await;
    let tmp = TempDir::new("node-unreachable");
    let cache_dir = mesh_paths(&tmp).cache_dir;
    let mut session = Session::default();

    let err = TestNode::untagged()
        .rnsd_port(port)
        .options(NodeOptions {
            connect_timeout: Duration::from_millis(300),
            ..NodeOptions::default()
        })
        .start_in(&tmp, &mut session)
        .await
        .err()
        .expect("a closed rnsd port must be refused")
        .to_string();

    assert!(
        err.starts_with(&format!(
            "The mesh service at 127.0.0.1:{port} is not reachable: "
        )),
        "{err}"
    );
    assert!(
        err.ends_with("This session cannot join the mesh until the mesh service answers there; start the mesh service (`rnsd`) or fix `mesh.rnsd`."),
        "{err}"
    );
    let instance_id = session.mesh_instance_id().unwrap();
    assert!(lock_path(&cache_dir, instance_id).exists());
    let _reacquired = InstanceLock::acquire(&cache_dir, instance_id)
        .expect("a failed start must release the instance lock");
    let metrics = tokio::runtime::Handle::current().metrics();
    wait_until("the transport's tasks to exit", || {
        metrics.num_alive_tasks() == 0
    })
    .await;
}

/// Keeps the sequential join quick when a plan in the list is refused or unroutable.
#[cfg(unix)]
fn short_connect() -> NodeOptions {
    NodeOptions {
        connect_timeout: Duration::from_millis(300),
        ..NodeOptions::default()
    }
}

#[cfg(unix)]
fn states_of(runtime: &MeshRuntime) -> Vec<(String, InterfaceState)> {
    runtime
        .interface_states()
        .into_iter()
        .map(|status| (status.label, status.state))
        .collect()
}

/// Where a node configured with `rnsd.port = port` dials.
#[cfg(unix)]
fn local_endpoint(port: u16) -> LocalEndpoint {
    LocalEndpoint::of(Some(port), None)
}

/// Stands in for rnsd's shared-instance listener at `endpoint`: every connection is
/// accepted and drained. `socket` is the held port the TCP shape listens on. The
/// listener and every stream it accepted close with the returned task, so the
/// attached client sees the drop.
#[cfg(unix)]
async fn serve_local_stub(
    endpoint: &LocalEndpoint,
    socket: tokio::net::TcpSocket,
) -> JoinHandle<()> {
    match endpoint {
        LocalEndpoint::Tcp(_) => serve_as_daemon(socket.listen(16).unwrap()).await,
        #[cfg(target_os = "linux")]
        LocalEndpoint::Abstract(value) => serve_abstract_stub(value),
        #[cfg(not(target_os = "linux"))]
        LocalEndpoint::Abstract(value) => {
            panic!("{value}: abstract sockets exist on Linux only")
        }
    }
}

/// Serves the stub at `endpoint` where nothing holds the port: a closed one, or one
/// whose listener went away (an aborted `serve_local_stub`, or
/// `accept_once_then_close` done with its one connection), the way a restarted rnsd
/// listens where the old one did.
#[cfg(unix)]
async fn restart_local_stub(endpoint: &LocalEndpoint) -> JoinHandle<()> {
    match endpoint {
        LocalEndpoint::Tcp(addr) => serve_as_daemon(rebind_local_port(addr).await).await,
        #[cfg(target_os = "linux")]
        LocalEndpoint::Abstract(value) => serve_abstract_stub(value),
        #[cfg(not(target_os = "linux"))]
        LocalEndpoint::Abstract(value) => {
            panic!("{value}: abstract sockets exist on Linux only")
        }
    }
}

/// Binds `addr` afresh, retrying while the listener that held it is still letting
/// it go.
#[cfg(unix)]
async fn rebind_local_port(addr: &SocketAddr) -> tokio::net::TcpListener {
    let deadline = tokio::time::Instant::now() + CONNECT_LATER_TIMEOUT;
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return listener,
            Err(err) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the stub's port {addr} was not released: {err}"
                );
                sleep(POLL).await;
            }
        }
    }
}

/// Stands in for an rnsd that takes one connection and nothing after it: the task
/// accepts one connection, closes the listener and only then that stream, so the
/// client's first sight of the drop comes after the port is closed. A dial that
/// reached the backlog before the close can still land one short cycle, so a test
/// counting connects ties them to the drops it saw. Awaiting the task proves the port
/// is free for `restart_local_stub`.
#[cfg(unix)]
fn accept_once_then_close(listener: tokio::net::TcpListener) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(listener);
        drop(stream);
    })
}

/// `serve_as_daemon` for the abstract socket `value` names.
#[cfg(target_os = "linux")]
fn serve_abstract_stub(value: &str) -> JoinHandle<()> {
    use std::os::linux::net::SocketAddrExt;
    use tokio::io::AsyncReadExt;
    let name = value.strip_prefix('@').unwrap();
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        let mut streams = tokio::task::JoinSet::new();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            streams.spawn(async move {
                let mut sink = [0u8; 1024];
                while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
            });
        }
    })
}

/// Waits up to `CONNECT_LATER_TIMEOUT` for the interface at `index` to read `state`.
#[cfg(unix)]
async fn wait_for_state(
    runtime: &MeshRuntime,
    index: usize,
    what: &str,
    state: impl Fn(&InterfaceState) -> bool,
) {
    let deadline = tokio::time::Instant::now() + CONNECT_LATER_TIMEOUT;
    while !state(&runtime.interface_states()[index].state) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; states {:?}",
            states_of(runtime)
        );
        sleep(POLL).await;
    }
}

/// Whether `reason` is the dial failure of a `local` client with nothing listening at
/// `endpoint`. A loopback port reads as refused; an unbound abstract name reads as
/// refused from the Linux kernel, and as a missing socket is accepted too there.
#[cfg(unix)]
fn names_nothing_listening(reason: &str, endpoint: &LocalEndpoint) -> bool {
    reason == dial_failure_sentence(DialFailureKind::Refused, endpoint)
        || (matches!(endpoint, LocalEndpoint::Abstract(_))
            && reason == dial_failure_sentence(DialFailureKind::NotFound, endpoint))
}

/// A `local`-only config with no rnsd bails on the client's dial failure with one next
/// step (its own), not the relay hint stacked on it, and nothing stays attached.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_with_one_next_step_when_the_local_rnsd_is_not_listening() {
    let port = closed_port().await;
    let endpoint = local_endpoint(port);
    let TestNodeAttempt {
        tmp: _tmp,
        session: _session,
        result,
    } = TestNode::new("node-local-absent")
        .rnsd_port(port)
        .options(short_connect())
        .try_start()
        .await;

    let err = result
        .err()
        .expect("a local rnsd that is not listening must be refused")
        .to_string();

    let reason = err
        .strip_prefix(&format!(
            "The mesh service at {endpoint} is not reachable: "
        ))
        .and_then(|rest| rest.split_once(". This session cannot join"))
        .map(|(reason, _)| reason)
        .unwrap_or_else(|| panic!("{err}"));
    assert!(names_nothing_listening(reason, &endpoint), "{err}");
    assert!(
        err.ends_with("start the mesh service (`rnsd`) or fix `mesh.rnsd`."),
        "{err}"
    );
    assert!(!err.contains("Nothing is listening on"), "{err}");
    let metrics = tokio::runtime::Handle::current().metrics();
    wait_until("the transport's tasks to exit", || {
        metrics.num_alive_tasks() == 0
    })
    .await;
}

/// The `local` row follows the shared-instance client's events: `connected` from
/// start, `lost, retrying` with the orderly close's sentence when the listener goes
/// away, and it stays there while the client's redials are refused. When the
/// listener is back on the same port the client's redial lands and the row is
/// `connected` again, each connect told at info exactly once; `stop` detaches the
/// shared-instance client.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_row_follows_the_events_from_connected_to_lost_and_back() {
    use crate::testing::info_snapshot;

    install_log_collector();
    let (port, socket) = held_port().await;
    let endpoint = local_endpoint(port);
    let label = format!("mesh service at {endpoint}");
    let connected_line = format!("Mesh interface {label} connected");
    let connects_told = || {
        info_snapshot()
            .iter()
            .filter(|line| *line == &connected_line)
            .count()
    };
    let stub = serve_local_stub(&endpoint, socket).await;
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-local-later")
        .rnsd_port(port)
        .options(short_connect())
        .start()
        .await;
    assert_eq!(
        states_of(&runtime),
        vec![(label.clone(), InterfaceState::Connected)]
    );
    let (slot, notifier) = notified_slot();
    slot.install(runtime.clone()).unwrap();
    assert_eq!(runtime.interfaces(), vec![label.clone()]);
    sleep(WATCH_SETTLE * 2).await;
    assert_eq!(connects_told(), 1, "{:?}", info_snapshot());

    stub.abort();
    let lost = InterfaceState::Disconnected {
        reason: "the mesh service closed the connection".to_string(),
    };
    wait_for_state(&runtime, 0, "the local row to report the drop", |state| {
        *state == lost
    })
    .await;
    // The client's `Connecting` follows the drop at once; the row keeps the drop
    // through it and through the redials the held port refuses.
    sleep(LOCAL_RECONNECT_WAIT + WATCH_SETTLE).await;
    assert_eq!(states_of(&runtime)[0].1, lost);

    // rnsd is back where it was: the client's next redial lands, the row moves from
    // the drop to `connected` and that move is the second connect told.
    let restarted = restart_local_stub(&endpoint).await;
    wait_for_state(&runtime, 0, "the local row to reconnect", |state| {
        *state == InterfaceState::Connected
    })
    .await;
    sleep(WATCH_SETTLE * 2).await;
    assert_eq!(connects_told(), 2, "{:?}", info_snapshot());
    let told: Vec<String> = notifier
        .received()
        .iter()
        .flat_map(|rendered| rendered.lines())
        .collect();
    assert_eq!(
        told,
        [
            format!(
                "[mesh:relay] Lost the mesh service ({endpoint}); redialing every {} s. Other sessions cannot reach this one until it is back.",
                LOCAL_RECONNECT_WAIT.as_secs()
            ),
            format!(
                "[mesh:relay] Back on the mesh service ({endpoint}); this session is online again, and other sessions become reachable as they come online or when you address one."
            ),
        ],
        "the first connect and the redials tell nothing; the loss and the return once each"
    );

    let transport = runtime.transport_handle().await.unwrap();
    assert!(transport.shared_instance().is_some());
    assert!(slot.stop().await.unwrap());
    assert!(transport.shared_instance().is_none());
    restarted.abort();
}

/// The shipped default as it is used: a `local`-only config with rnsd already
/// listening comes up at once with the row `connected`, because the client's first
/// `Connected` arrived within the start wait and was told at info there; no idle
/// line is printed for it, the watcher does not tell the connect a second time, and
/// `stop` detaches the shared-instance client.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_only_node_with_rnsd_listening_is_connected_at_start() {
    use crate::testing::info_snapshot;

    install_log_collector();
    let (port, socket) = held_port().await;
    let endpoint = local_endpoint(port);
    let label = format!("mesh service at {endpoint}");
    let stub = serve_local_stub(&endpoint, socket).await;
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-local-present")
        .rnsd_port(port)
        .options(short_connect())
        .start()
        .await;

    assert_eq!(
        states_of(&runtime),
        vec![(label.clone(), InterfaceState::Connected)],
        "the client's first Connected arrived within the start wait"
    );
    assert_eq!(runtime.interfaces(), vec![label.clone()]);
    let transport = runtime.transport_handle().await.unwrap();
    assert!(
        transport.shared_instance().is_some(),
        "the transport is attached to the shared instance"
    );

    let (slot, notifier) = notified_slot();
    slot.install(runtime.clone()).unwrap();

    // A while later the row is still `connected`, nothing was said, and the watcher,
    // which only tells a connect that moved the row, has not repeated the one start
    // told.
    sleep(WATCH_SETTLE * 2).await;
    assert_eq!(states_of(&runtime)[0].1, InterfaceState::Connected);
    assert!(
        notifier.received().is_empty(),
        "a local row prints no idle line: {:?}",
        notifier.received()
    );
    let connected_line = format!("Mesh interface {label} connected");
    assert_eq!(
        info_snapshot()
            .iter()
            .filter(|line| *line == &connected_line)
            .count(),
        1,
        "the connect is told once, at start: {:?}",
        info_snapshot()
    );

    assert!(slot.stop().await.unwrap());
    assert!(transport.shared_instance().is_none());
    stub.abort();
}

/// An rnsd that takes the client's connection and closes it at once: the client's
/// `Connected` arrives within the start wait, so a `local`-only config starts with the
/// row `connected`, told once, and the drop that follows is the watcher's to read,
/// which moves the row to `lost, retrying` with no idle line. The
/// row keeps the drop until a listener is back on the port and the client's redial
/// lands. The client redials at once after a short-lived first stream, and under
/// load that redial can land one extra cycle before the restart; every move into
/// `connected` is told once, so the count is one per drop told plus the start's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_rnsd_that_drops_the_client_at_once_starts_connected_then_reads_lost() {
    use crate::testing::{info_snapshot, warn_snapshot};

    install_log_collector();
    let (port, socket) = held_port().await;
    let endpoint = local_endpoint(port);
    let label = format!("mesh service at {endpoint}");
    let connected_line = format!("Mesh interface {label} connected");
    let connects_told = || {
        info_snapshot()
            .iter()
            .filter(|line| *line == &connected_line)
            .count()
    };
    let stub = accept_once_then_close(socket.listen(16).unwrap());
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-local-drop-at-once")
        .rnsd_port(port)
        .options(short_connect())
        .start()
        .await;
    assert_eq!(
        states_of(&runtime),
        vec![(label.clone(), InterfaceState::Connected)]
    );
    assert_eq!(connects_told(), 1, "{:?}", info_snapshot());
    stub.await.unwrap();
    let (slot, notifier) = notified_slot();
    slot.install(runtime.clone()).unwrap();

    wait_for_state(&runtime, 0, "the local row to report the drop", |state| {
        matches!(state, InterfaceState::Disconnected { .. })
    })
    .await;

    let daemon = restart_local_stub(&endpoint).await;
    wait_for_state(&runtime, 0, "the local row to reconnect", |state| {
        *state == InterfaceState::Connected
    })
    .await;
    sleep(WATCH_SETTLE * 2).await;
    let lost_line = format!("Mesh interface {label} lost rnsd; the transport is redialing it");
    let losses_told = warn_snapshot()
        .iter()
        .filter(|line| **line == lost_line)
        .count();
    assert!(losses_told >= 1, "{:?}", warn_snapshot());
    assert_eq!(
        connects_told(),
        losses_told + 1,
        "{:?} / {:?}",
        info_snapshot(),
        warn_snapshot()
    );
    let lost_told = format!(
        "[mesh:relay] Lost the mesh service ({endpoint}); redialing every {} s. Other sessions cannot reach this one until it is back.",
        LOCAL_RECONNECT_WAIT.as_secs()
    );
    let back_told = format!(
        "[mesh:relay] Back on the mesh service ({endpoint}); this session is online again, and other sessions become reachable as they come online or when you address one."
    );
    let told: Vec<String> = notifier
        .received()
        .iter()
        .flat_map(|rendered| rendered.lines())
        .collect();
    assert_eq!(
        told,
        [lost_told.as_str(), back_told.as_str()].repeat(losses_told),
        "each loss of the local rnsd and each return from it is told once"
    );

    let transport = runtime.transport_handle().await.unwrap();
    assert!(slot.stop().await.unwrap());
    assert!(transport.shared_instance().is_none());
    daemon.abort();
}

/// The client is attached with reasoned drops: an rnsd that resets the stream reads
/// as a reset on the row, not as the orderly close.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_rnsd_that_resets_the_stream_reads_lost_with_the_reset() {
    let (port, socket) = held_port().await;
    let listener = socket.listen(16).unwrap();
    let (reset, reset_now) = tokio::sync::oneshot::channel::<()>();
    let stub = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = reset_now.await;
        stream.set_zero_linger().unwrap();
        drop(stream);
    });
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-local-reset")
        .rnsd_port(port)
        .options(short_connect())
        .start()
        .await;
    assert_eq!(states_of(&runtime)[0].1, InterfaceState::Connected);
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();

    reset.send(()).unwrap();
    stub.await.unwrap();
    wait_for_state(&runtime, 0, "the local row to report the reset", |state| {
        matches!(state, InterfaceState::Disconnected { .. })
    })
    .await;

    let lost = InterfaceState::Disconnected {
        reason: disconnect_sentence(DisconnectReason::Reset),
    };
    assert_eq!(states_of(&runtime)[0].1, lost);
    assert_ne!(
        lost.to_string(),
        "lost, retrying: the mesh service closed the connection"
    );
    assert!(slot.stop().await.unwrap());
}

/// On a `local`-only config the start is refused on the client's first dial failure,
/// not after the whole `connect_timeout`: with a timeout far longer than any refused
/// dial takes, `start` still bails within a few seconds, and the reason is the dial
/// failure the client reported.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_only_start_is_refused_on_the_first_dial_failure_not_the_timeout() {
    use crate::testing::info_snapshot;

    install_log_collector();
    let connect_timeout = Duration::from_secs(60);
    let tmp = TempDir::new("node-local-dialing-bound");
    let port = closed_port().await;
    let endpoint = local_endpoint(port);
    let mut session = Session::default();
    let started_at = tokio::time::Instant::now();
    let err = TestNode::untagged()
        .rnsd_port(port)
        .options(NodeOptions {
            connect_timeout,
            ..NodeOptions::default()
        })
        .start_in(&tmp, &mut session)
        .await
        .err()
        .expect("a local rnsd that refuses every dial must be refused")
        .to_string();
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "the refusal waits for the first dial failure, not connect_timeout ({connect_timeout:?}); took {elapsed:?}"
    );
    let reason = err
        .strip_prefix(&format!(
            "The mesh service at {endpoint} is not reachable: "
        ))
        .and_then(|rest| rest.split_once(". This session cannot join"))
        .map(|(reason, _)| reason)
        .unwrap_or_else(|| panic!("{err}"));
    assert!(names_nothing_listening(reason, &endpoint), "{err}");
    let label = format!("mesh service at {endpoint}");
    assert!(
        !info_snapshot()
            .iter()
            .any(|line| line == &format!("Mesh interface {label} connected")),
        "a bailed start tells no connect: {:?}",
        info_snapshot()
    );
    let metrics = tokio::runtime::Handle::current().metrics();
    wait_until("the transport's tasks to exit", || {
        metrics.num_alive_tasks() == 0
    })
    .await;
}

/// The peer table is not a routing input: a row whose stored name hash is not the
/// announce's (a hand-edited or corrupted `peers.json`) still resolves at once, because
/// the description is the transport's, and the operator's upper-case spelling of the
/// hash resolves the same destination, lower-cased first. No path request is paid for
/// either.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_name_hash_in_the_row_and_an_upper_case_hash_still_resolve() {
    let stub = PeerStub::listen(
        "node-resolve-foreign-name-stub",
        TcpServer::DEFAULT_CLIENT_MTU,
    )
    .await;
    let started = started_runtime_on("node-resolve-foreign-name", stub.port()).await;
    let runtime = started.runtime.clone();
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    let desc = runtime.resolve_destination(&to).await.unwrap();

    let row = peers.get(&to).unwrap();
    let foreign = "00".repeat(NAME_HASH_LEN);
    assert_ne!(row.name_hash, foreign);
    peers.observe(
        PeerSighting {
            destination_hash: row.destination_hash.clone(),
            identity_hash: row.identity_hash.clone(),
            name_hash: foreign.clone(),
            public_key: None,
            display_name: row.display_name.clone(),
            protocol_version: row.protocol_version,
        },
        SystemTime::now(),
    );
    assert_eq!(peers.get(&to).unwrap().name_hash, foreign);

    let asked = Instant::now();
    let again = runtime
        .resolve_destination(&to)
        .await
        .expect("a row with a foreign name hash does not gate the transport's description");
    let upper = runtime
        .resolve_destination_cached(&to.to_uppercase())
        .await
        .expect("an upper-case hash is lower-cased before the lookup");
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "a held description is not asked for: {:?}",
        asked.elapsed()
    );
    assert_eq!(again.address_hash, desc.address_hash);
    assert_eq!(
        again.name.as_name_hash_slice(),
        desc.name.as_name_hash_slice()
    );
    assert_eq!(upper.address_hash, desc.address_hash);

    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    slot.stop().await.unwrap();
}

/// The farewell between two in-process nodes on one relay, each trusting the other.
#[cfg(unix)]
mod farewell_tests {
    use super::*;
    use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
    use crate::mesh::test_support::StartedRuntime;

    struct Pair {
        relay: TransportRelay,
        a: StartedRuntime,
        b: StartedRuntime,
        slot_a: Arc<MeshSlot>,
        slot_b: Arc<MeshSlot>,
        hooks_a: Arc<RecordingHookSink>,
        hooks_b: Arc<RecordingHookSink>,
    }

    impl Pair {
        async fn start(tag: &str) -> Self {
            let relay = TransportRelay::start().await;
            let a = started_runtime_on(&format!("{tag}-a"), relay.port).await;
            let b = started_runtime_on(&format!("{tag}-b"), relay.port).await;
            let slot_a = Arc::new(MeshSlot::default());
            let hooks_a = RecordingHookSink::attach(&slot_a.hooks());
            slot_a.install(a.runtime.clone()).unwrap();
            let slot_b = Arc::new(MeshSlot::default());
            let hooks_b = RecordingHookSink::attach(&slot_b.hooks());
            slot_b.install(b.runtime.clone()).unwrap();
            status_round_trip(&slot_a, &slot_b).await;
            status_round_trip(&slot_b, &slot_a).await;
            hooks_a.drain();
            hooks_b.drain();
            Self {
                relay,
                a,
                b,
                slot_a,
                slot_b,
                hooks_a,
                hooks_b,
            }
        }

        fn to_b(&self) -> String {
            self.b.runtime.current_destination_hash()
        }

        fn left_at_on_a(&self) -> Option<SystemTime> {
            self.a
                .runtime
                .peers()
                .get(&self.to_b())
                .and_then(|row| row.left_at)
        }
    }

    /// B stopping through its slot tells A at once: A's row for B reads left, nothing
    /// is filed, counted or handed to the envoy, B is still trusted, and A's
    /// `mesh.bulletin.received` carries the presence. B fires neither
    /// `mesh.bulletin.sent` nor `mesh.message.sent` for it. B's next start announces
    /// and lifts the mark.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_peer_reads_left_until_its_next_announce_and_nothing_is_filed() {
        let mut pair = Pair::start("node-farewell").await;
        let to_b = pair.to_b();
        let identity_b = pair.b.runtime.fingerprint().to_string();
        let envoy = RecordingEnvoy::new(true, false);
        pair.slot_a
            .set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
        let trust_before = pair.a.runtime.trust().records().len();
        assert_eq!(pair.left_at_on_a(), None);

        assert!(pair.slot_b.stop().await.unwrap());

        wait_until("A to mark B left", || pair.left_at_on_a().is_some()).await;
        let fired_b = pair.hooks_b.drain();
        assert!(
            fires_of(&fired_b, HookEvent::MeshBulletinSent).is_empty()
                && fires_of(&fired_b, HookEvent::MeshMessageSent).is_empty()
                && fires_of(&fired_b, HookEvent::MeshMessageFailed).is_empty(),
            "a farewell reports nothing on the node that sends it: {fired_b:?}"
        );
        let fired_a = pair.hooks_a.drain();
        let received = fires_of(&fired_a, HookEvent::MeshBulletinReceived);
        assert_eq!(received.len(), 1, "{fired_a:?}");
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_PRESENCE"),
            Some("leaving")
        );
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_PEER_DESTINATION"),
            Some(to_b.as_str())
        );
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_PEER_IDENTITY"),
            Some(identity_b.as_str())
        );
        assert_eq!(env_value(received[0], "COYOTE_MESH_VIA"), Some("direct"));
        assert!(
            fires_of(&fired_a, HookEvent::MeshMessageReceived).is_empty(),
            "{fired_a:?}"
        );
        assert_eq!(pair.slot_a.peer_inbox().len(), 0, "a farewell is not filed");
        assert!(envoy.job_ids().is_empty(), "a farewell is not the envoy's");
        assert_eq!(
            pair.slot_a
                .limits()
                .window_of(&identity_b, Instant::now())
                .map_or(0, |window| window.messages),
            0,
            "a farewell is not counted against the sender"
        );
        assert_eq!(pair.a.runtime.trust().records().len(), trust_before);
        assert_eq!(
            pair.a
                .runtime
                .trust()
                .authorize(&identity_b, &to_b)
                .decision,
            Decision::Allow,
            "a farewell changes no trust"
        );
        let row = pair.a.runtime.peers().get(&to_b).expect("the row stays");
        assert!(row.left_at.unwrap() >= row.last_seen);
        PeerSurface::note_farewell(
            pair.slot_a.as_ref(),
            Farewell {
                source_identity: identity_b.clone(),
                source_destination: to_b.clone(),
                message_id: "repeat".to_string(),
                sent_at: SystemTime::now(),
                received_at: SystemTime::now(),
                via: PeerVia::Direct,
            },
        );
        assert_eq!(
            pair.left_at_on_a(),
            row.left_at,
            "a repeated farewell keeps the first one's time"
        );
        assert!(
            pair.hooks_a.drain().is_empty(),
            "a repeated farewell fires nothing"
        );

        pair.b.restart_on(pair.relay.port).await;
        pair.slot_b.install(pair.b.runtime.clone()).unwrap();
        wait_until("B's announce to lift the mark on A", || {
            pair.left_at_on_a().is_none()
        })
        .await;

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// After B's farewell, A drops its path to B and asks again: the relay answers
    /// from the announce it stored, made before the farewell, and B still reads left
    /// on A.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replayed_path_response_after_the_farewell_does_not_clear_left() {
        let pair = Pair::start("node-farewell-replay").await;
        let to_b = pair.to_b();
        assert!(pair.slot_b.stop().await.unwrap());
        wait_until("A to mark B left", || pair.left_at_on_a().is_some()).await;
        let left_at = pair.left_at_on_a();

        let b = AddressHash::new_from_hex_string(&to_b).unwrap();
        let transport = pair.a.runtime.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b).await, "A held a path to B");
        transport.request_path(&b, None, None).await;
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        while !transport.has_path(&b).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the relay to answer with B's stored announce"
            );
            sleep(POLL).await;
        }
        sleep(Duration::from_secs(1)).await;
        assert_eq!(
            pair.left_at_on_a(),
            left_at,
            "a replayed announce does not lift the mark"
        );

        assert!(pair.slot_a.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// A farewell that arrives over a link marks the sender's row left at the time it
    /// arrived, not the time the sender stamped, when the row was last heard well
    /// before it, and keeps the row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_marks_a_row_heard_well_before_it_left() {
        let started = started_runtime("node-farewell-marks-left").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let sighting =
            crate::mesh::test_support::derived_sighting("node-farewell-marks-left-peer", None);
        let (destination, identity) = (
            sighting.destination_hash.clone(),
            sighting.identity_hash.clone(),
        );
        runtime
            .peers()
            .observe(sighting, SystemTime::now() - Duration::from_secs(600));
        assert_eq!(runtime.peers().get(&destination).unwrap().left_at, None);

        let received_at = SystemTime::now();
        let sent_at = received_at - Duration::from_secs(30);
        PeerSurface::note_farewell(
            slot.as_ref(),
            Farewell {
                source_identity: identity,
                source_destination: destination.clone(),
                message_id: "leaving".to_string(),
                sent_at,
                received_at,
                via: PeerVia::Direct,
            },
        );

        let row = runtime.peers().get(&destination).expect("the row stays");
        assert_eq!(
            row.left_at,
            Some(received_at),
            "the row is left as of the farewell's arrival"
        );
        assert!(slot.stop().await.unwrap());
    }

    /// A has a question open with B when B leaves; B's next start announces, and A's
    /// owner gets one idle line saying B is back and the question is still open. The
    /// mark is gone with that announce, so the next one says nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_that_left_with_a_question_open_is_back_with_one_idle_line() {
        let mut pair = Pair::start("node-farewell-back").await;
        let to_b = pair.to_b();
        let idle = RecordingIdleSink::new(true);
        pair.slot_a.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
        let mut question = pending("q-back");
        question.peer_destination = to_b.clone();
        question.peer_identity = pair.b.runtime.fingerprint().to_string();
        pair.slot_a.correlations().open(question).unwrap();

        assert!(pair.slot_b.stop().await.unwrap());
        wait_until("A to mark B left", || pair.left_at_on_a().is_some()).await;
        assert!(idle.notes().is_empty(), "leaving says nothing");

        pair.b.restart_on(pair.relay.port).await;
        pair.slot_b.install(pair.b.runtime.clone()).unwrap();
        wait_until("A's owner to hear that B is back", || {
            !idle.notes().is_empty()
        })
        .await;
        let name = pair.slot_a.who_at(&to_b);
        assert_eq!(
            name,
            format!("{} / {}", short(&pair.b.runtime.fingerprint), short(&to_b))
        );
        {
            let pushed = idle.notes();
            assert_eq!(pushed.len(), 1);
            assert_eq!(pushed[0].source, Source::Reply);
            let text = pushed[0].text.plain();
            assert!(
                text.starts_with(&format!("{name} is back; your question from "))
                    && text.ends_with(" ago is still open; .mesh messaging sent lists it"),
                "{text}"
            );
        }
        assert_eq!(pair.left_at_on_a(), None);

        let seen = || pair.a.runtime.peers().get(&to_b).map(|row| row.last_seen);
        let first = seen();
        // A repeat within the same second can be dropped as no newer, so B announces
        // until A has filed one.
        let deadline = Instant::now() + Duration::from_secs(20);
        while seen() == first {
            assert!(Instant::now() < deadline, "A never filed B's next announce");
            pair.b
                .runtime
                .announce_on_connect()
                .await
                .expect("B announces again");
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        assert_eq!(idle.notes().len(), 1, "the line comes once");

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// Opens a question on A to B and returns the idle sink A's owner hears on.
    fn question_open_with_b(pair: &Pair, id: &str) -> Arc<RecordingIdleSink> {
        let idle = RecordingIdleSink::new(true);
        pair.slot_a.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
        let mut question = pending(id);
        question.peer_destination = pair.to_b();
        question.peer_identity = pair.b.runtime.fingerprint().to_string();
        pair.slot_a.correlations().open(question).unwrap();
        idle
    }

    /// The idle lines A's owner heard that say a peer is back.
    fn back_lines(idle: &RecordingIdleSink) -> Vec<String> {
        idle.notes()
            .iter()
            .map(|note| note.text.plain())
            .filter(|text| text.contains(" is back; "))
            .collect()
    }

    /// A holds B marked left, though B is still up: A's path to it was heard before
    /// then, so a send from A skips the link. B asks A over a link, which lifts the
    /// mark at once and tells A's owner once that B is back; A's reply then goes over
    /// the link. B's next request says nothing more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_left_peer_that_asks_over_a_link_is_back_and_its_reply_goes_over_the_link() {
        let pair = Pair::start("node-left-asks").await;
        let to_a = pair.a.runtime.current_destination_hash();
        let to_b = pair.to_b();
        let idle = question_open_with_b(&pair, "q-left-asks");
        assert_eq!(
            pair.a
                .runtime
                .peers()
                .mark_left(&to_b, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        let stale = OutboundPeer::new(PeerKind::Message, "still there?", None, None, None).unwrap();
        let err = pair.a.runtime.send_peer(&to_b, &stale).await.unwrap_err();
        assert!(
            matches!(&err, SendError::LeftNoPropagationNode { destination, .. } if *destination == to_b),
            "while marked left, no link is tried to B: {err:?}"
        );

        let ask = OutboundPeer::new(PeerKind::Ask, "are you up?", None, None, None).unwrap();
        let asked = pair.b.runtime.send_peer(&to_a, &ask).await.unwrap();

        assert_eq!(asked.via, PeerVia::Direct);
        assert_eq!(pair.left_at_on_a(), None, "B's request lifted the mark");
        let back = back_lines(&idle);
        assert_eq!(back.len(), 1, "{back:?}");
        let name = pair.slot_a.who_at(&to_b);
        assert!(
            back[0].starts_with(&format!("{name} is back; your question from ")),
            "{back:?}"
        );
        let reply = OutboundPeer::new(PeerKind::Reply, "yes", None, Some(&ask.id), None).unwrap();
        let replied = pair.a.runtime.send_peer(&to_b, &reply).await.unwrap();
        assert_eq!(
            replied,
            SendOutcome {
                id: reply.id.clone(),
                via: PeerVia::Direct,
                departed: None,
            }
        );
        let again = OutboundPeer::new(PeerKind::Message, "thanks", None, None, None).unwrap();
        pair.b.runtime.send_peer(&to_a, &again).await.unwrap();
        assert_eq!(back_lines(&idle).len(), 1, "the line comes once");

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// The farewell is the one request over a link that does not lift the mark: B's
    /// second farewell neither moves the time of the first nor tells A's owner B is back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_farewell_over_a_link_keeps_the_mark_and_says_nothing() {
        let pair = Pair::start("node-left-repeat").await;
        let idle = question_open_with_b(&pair, "q-left-repeat");
        let farewell = FarewellOutcome {
            audience: 1,
            delivered: 1,
            held: 0,
            skipped: 0,
            skip_reasons: Default::default(),
        };
        assert_eq!(pair.b.runtime.send_farewell().await, farewell);
        let first = pair.left_at_on_a();
        assert!(first.is_some(), "the first farewell marks B left");
        // A second's gap, so a farewell that re-marked the row would move its time.
        tokio::time::sleep(Duration::from_millis(1100)).await;

        assert_eq!(pair.b.runtime.send_farewell().await, farewell);

        assert_eq!(
            pair.left_at_on_a(),
            first,
            "the first farewell's time is kept"
        );
        assert!(back_lines(&idle).is_empty(), "a farewell is not a return");

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// Held mail from a peer marked left is filed as any other but leaves the mark: a
    /// held message can be older than the farewell.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_mail_from_a_left_peer_is_filed_and_leaves_the_mark() {
        let pair = Pair::start("node-left-held").await;
        let to_b = pair.to_b();
        let idle = question_open_with_b(&pair, "q-left-held");
        let left_at = SystemTime::now();
        assert_eq!(
            pair.a
                .runtime
                .peers()
                .mark_left(&to_b, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        let origin_b = pair.b.runtime.destination.lock().await.origin;
        let out = OutboundPeer::new(PeerKind::Message, "held", None, None, None).unwrap();
        let lxmf = peer_lxmf_message(&out, &origin_b);
        let inner = NullSink;
        let routing = PeerRouting {
            trust: &pair.a.runtime.trust,
            surface: Some(pair.slot_a.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };

        routing.deliver(InboundMessage {
            transient_id: [1u8; 32],
            message_id: [2u8; 32],
            source_identity_hash: pair.b.runtime.fingerprint().to_string(),
            source_delivery_hash: hex_lower(&[0x03; 16]),
            timestamp: unix_now(),
            title: None,
            content: Some(lxmf.content),
            fields: lxmf.fields,
            raw_fields: None,
            stamp_value: None,
        });

        assert_eq!(
            pair.slot_a.peer_inbox().len(),
            1,
            "the held message is filed"
        );
        assert_eq!(pair.left_at_on_a(), Some(left_at));
        assert!(back_lines(&idle).is_empty(), "held mail is not a return");

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// A farewell fetched from a propagation node is presence: it marks B's row left
    /// at the time B sent it, files nothing, runs no envoy and reports that it came
    /// store-and-forward. One B sent no later than the newest announce A holds from it
    /// is discarded and leaves the row live.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetched_farewell_marks_the_row_left_unless_the_peer_announced_since() {
        let pair = Pair::start("node-farewell-fetched").await;
        let to_b = pair.to_b();
        let identity_b = pair.b.runtime.fingerprint().to_string();
        let envoy = RecordingEnvoy::new(true, false);
        pair.slot_a
            .set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
        let idle = question_open_with_b(&pair, "q-left-fetched");
        let origin_b = pair.b.runtime.destination.lock().await.origin;
        let inner = NullSink;
        let routing = PeerRouting {
            trust: &pair.a.runtime.trust,
            surface: Some(pair.slot_a.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let fetched = |timestamp: f64, id: u8| {
            let farewell = crate::mesh::message::farewell_message().unwrap();
            let lxmf = peer_lxmf_message(&farewell, &origin_b);
            InboundMessage {
                transient_id: [id; 32],
                message_id: [id.wrapping_add(1); 32],
                source_identity_hash: identity_b.clone(),
                source_delivery_hash: hex_lower(&[0x03; 16]),
                timestamp,
                title: None,
                content: Some(lxmf.content),
                fields: lxmf.fields,
                raw_fields: None,
                stamp_value: None,
            }
        };
        let at_latest_announce = pair
            .a
            .runtime
            .peers()
            .latest_emitted(&to_b)
            .expect("A holds B's announce time") as f64;
        pair.hooks_a.drain();

        routing.deliver(fetched(at_latest_announce, 1));

        assert_eq!(
            pair.left_at_on_a(),
            None,
            "a farewell sent no later than B's latest announce is discarded"
        );
        let fired_a = pair.hooks_a.drain();
        assert!(
            fires_of(&fired_a, HookEvent::MeshBulletinReceived).is_empty(),
            "{fired_a:?}"
        );

        let sent = unix_now();
        routing.deliver(fetched(sent, 3));

        assert_eq!(
            pair.left_at_on_a(),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(sent)),
            "the mark carries the time B sent the farewell"
        );
        let fired_a = pair.hooks_a.drain();
        let received = fires_of(&fired_a, HookEvent::MeshBulletinReceived);
        assert_eq!(received.len(), 1, "{fired_a:?}");
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_PRESENCE"),
            Some("leaving")
        );
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_VIA"),
            Some("store-and-forward")
        );
        assert_eq!(
            env_value(received[0], "COYOTE_MESH_PEER_DESTINATION"),
            Some(to_b.as_str())
        );
        assert!(
            fires_of(&fired_a, HookEvent::MeshMessageReceived).is_empty(),
            "{fired_a:?}"
        );
        assert_eq!(pair.slot_a.peer_inbox().len(), 0, "a farewell is not filed");
        assert!(envoy.job_ids().is_empty(), "a farewell is not the envoy's");
        assert!(idle.notes().is_empty(), "a farewell says nothing");

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// A farewell over a link is ordered by when it arrived: B's clock running an hour
    /// behind does not age it past the request B made over a link just before, so A
    /// still marks B left, at the arrival.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_direct_farewell_stamped_an_hour_behind_still_marks_the_peer_left() {
        let pair = Pair::start("node-farewell-behind").await;
        let to_b = pair.to_b();
        let identity_b = pair
            .a
            .runtime
            .peers()
            .get(&to_b)
            .and_then(|row| row.verified_destination())
            .expect("A holds B's announced key")
            .identity;
        status_round_trip(&pair.slot_b, &pair.slot_a).await;
        let handler =
            PeerMessageHandler::new(Arc::downgrade(&pair.slot_a) as Weak<dyn PeerSurface>);
        let farewell = crate::mesh::message::farewell_message().unwrap();
        let before = SystemTime::now();

        let body = to_request_body(&farewell, unix_now() - 3600.0);
        let reply = handler
            .handle(AdmittedRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: identity_b,
                destination_hash: AddressHash::new_from_hex_string(&to_b).unwrap(),
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(MESSAGE_PATH),
                body_bytes: crate::mesh::test_support::packed(&body),
                body,
            })
            .await;

        assert!(
            matches!(reply, Reply::Value(_)),
            "a farewell over a link is acknowledged"
        );
        let left_at = pair
            .left_at_on_a()
            .expect("a farewell arriving after B's request marks B left");
        assert!(
            left_at >= before,
            "the mark carries the arrival, not the stamp"
        );

        assert!(pair.slot_a.stop().await.unwrap());
        assert!(pair.slot_b.stop().await.unwrap());
        pair.relay.stop().await;
    }

    /// A trusted peer whose node went away without a word keeps its path on A for a
    /// while: A's farewell to it fails at the link and is handed once to the
    /// propagation node A has on file, all inside the budget. A link-only bulletin
    /// is still not stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_that_no_link_carries_is_handed_to_the_propagation_node_within_its_budget() {
        crate::testing::install_log_collector();
        let pair = Pair::start("node-farewell-silent").await;
        let to_b = pair.to_b();
        let desc = pair
            .a
            .runtime
            .resolve_destination_cached(&to_b)
            .await
            .expect("A holds B's description");
        pair.a.runtime.propagation_nodes().observe(
            crate::mesh::propagation::PropagationNode {
                destination: desc,
                stamp_cost: 0,
                per_transfer_limit_kb: crate::mesh::propagation_fetch::FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        assert!(
            pair.a
                .runtime
                .propagation_nodes()
                .select_for_posting()
                .is_ok()
        );
        pair.b.runtime.shutdown().await.unwrap();
        assert_eq!(
            pair.left_at_on_a(),
            None,
            "a node that goes away without stopping through its slot says nothing"
        );

        let started = Instant::now();
        let outcome = pair.a.runtime.send_farewell().await;

        let took = started.elapsed();
        // The node on file here is B's own destination, gone with B, so whether the
        // post reads as held or skipped depends on whether A's old link to it has
        // closed yet. The held count against a live node is pinned with `PostingNode`.
        assert_eq!((outcome.audience, outcome.delivered), (1, 0), "{outcome:?}");
        assert_eq!(outcome.held + outcome.skipped, 1, "{outcome:?}");
        assert!(
            took < FAREWELL_BUDGET + Duration::from_millis(500),
            "the fan-out is cut off at its budget: {took:?}"
        );
        let dest8 = short(&to_b).to_string();
        let logs = crate::testing::debug_snapshot();
        assert!(
            logs.iter().any(|line| line.contains("Mesh bulletin ")
                && line.contains(&dest8)
                && line.contains("storing it with propagation node")),
            "the farewell is handed to the propagation node: {logs:#?}"
        );
        // The same link-only send with a link timeout well inside the budget, so the
        // failed link is seen and the propagation node on file is still not used.
        let bulletin = OutboundPeer::new(PeerKind::Bulletin, "bye", None, None, None).unwrap();
        let link_only = crate::mesh::message::PeerSendOptions {
            request: RequestOptions {
                request_timeout: Duration::from_millis(500),
                link_timeout: Duration::from_millis(500),
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: crate::mesh::propagation::PropagationOptions::default(),
            store_and_forward: false,
        };
        let sent = pair
            .a
            .runtime
            .send_peer_with(&to_b, &bulletin, link_only)
            .await;
        assert!(matches!(sent, Err(SendError::Direct(_))), "{sent:?}");
        let logs = crate::testing::debug_snapshot();
        assert!(
            logs.iter().any(|line| line.contains(&bulletin.id)
                && line.contains(&dest8)
                && line.contains("it goes over a link or not at all, so it is not stored")),
            "{logs:#?}"
        );
        assert!(
            !logs
                .iter()
                .any(|line| line.contains("storing it with propagation node")
                    && line.contains(&bulletin.id)),
            "{logs:#?}"
        );
        assert!(pair.slot_a.stop().await.unwrap());
        pair.relay.stop().await;
    }
}

/// The announces of `hash8` handed to the transport since `before`, read from the
/// debug lines: one sent and one coalesced into the announce already pending both
/// count, since which of the two the transport's same-second throttle makes of a
/// burst depends on the clock. The debug buffer is shared by every node in the suite,
/// so the count is scoped to one node.
#[cfg(unix)]
fn announces_since(before: usize, hash8: &str) -> usize {
    let sent = format!("Sent mesh announce for destination {hash8}");
    let coalesced = coalesced_line(hash8);
    crate::testing::debug_snapshot()
        .into_iter()
        .skip(before)
        .filter(|line| *line == sent || *line == coalesced)
        .count()
}

#[cfg(unix)]
fn coalesced_line(hash8: &str) -> String {
    format!("Mesh announce for destination {hash8} coalesced into the one already pending")
}

/// Sleeps into the next whole wall-clock second, past the transport's same-second
/// throttle, so the next announce goes out at once rather than being deferred.
#[cfg(unix)]
async fn sleep_into_the_next_second() {
    let into = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    sleep(Duration::from_nanos(u64::from(1_000_000_000 - into))).await;
}

/// A propagation fetch names the automatic sync's interval from the node's own config,
/// and none while the automatic sync is off.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fetch_names_the_configured_sync_interval_only_while_the_sync_runs() {
    for (tag, interval_secs, announce, expected) in [
        ("node-sync-every", 45, true, Some(Duration::from_secs(45))),
        ("node-sync-every-manual", 0, true, None),
        ("node-sync-every-silent", 45, false, None),
    ] {
        let started = started_runtime_with(tag, |config| {
            config.propagation_sync_interval_secs = interval_secs;
            config.announce = announce;
        })
        .await;
        assert_eq!(started.runtime.sync_every, expected, "{tag}");
        started.runtime.shutdown().await.unwrap();
        started.relay_handle.abort();
    }
}

/// `last_announce_at` is the moment of the node's last announce of any kind: set by
/// the start announce, unset for a node that never announces, moved by the connect
/// announce even though the floor `DestinationState` keeps stays put, and moved by
/// the heartbeat's announce once the floor has aged out.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_announce_at_counts_every_announce_including_the_connect_one() {
    let silent = started_runtime_with("node-last-announce-at-silent", |config| {
        config.announce = false;
    })
    .await;
    assert_eq!(silent.runtime.last_announce_at(), None);
    assert!(!silent.runtime.announces());
    silent.runtime.announce_on_connect().await.unwrap();
    assert_eq!(
        silent.runtime.last_announce_at(),
        None,
        "a node that does not announce sends nothing on a connect either"
    );
    silent.runtime.shutdown().await.unwrap();
    silent.relay_handle.abort();

    let started = started_runtime("node-last-announce-at").await;
    let runtime = &started.runtime;
    assert!(runtime.announces());
    let at_start = runtime
        .last_announce_at()
        .expect("the start announce is recorded");
    let floor = runtime.destination.lock().await.last_announce;
    assert!(floor.is_some());
    sleep_into_the_next_second().await;

    runtime.announce_on_connect().await.unwrap();

    let after_connect = runtime.last_announce_at().unwrap();
    assert!(
        after_connect > at_start,
        "the connect announce moves the mirror: {at_start:?} then {after_connect:?}"
    );
    assert_eq!(
        runtime.destination.lock().await.last_announce,
        floor,
        "the connect announce leaves the floor alone"
    );

    // The heartbeat finds the floor aged out and announces through `announce_now`.
    runtime.destination.lock().await.last_announce =
        Some(Instant::now() - Duration::from_secs(REANNOUNCE_FLOOR_SECS + 1));
    sleep_into_the_next_second().await;
    assert!(runtime.announce_now().await.unwrap());
    let after_heartbeat = runtime.last_announce_at().unwrap();
    assert!(
        after_heartbeat > after_connect,
        "the heartbeat announce moves the mirror: {after_connect:?} then {after_heartbeat:?}"
    );

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// Within one second the transport sends the first announce, defers the second and
/// throttles the third. The third is not an error: it is coalesced into the deferred
/// one, says so in a debug line, and leaves `last_announce_at` at the deferred one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttled_announce_is_coalesced_and_leaves_last_announce_at_alone() {
    install_log_collector();
    let started = started_runtime("node-announce-coalesced").await;
    let runtime = &started.runtime;
    let hash8 = short(&runtime.current_destination_hash()).to_string();
    sleep_into_the_next_second().await;
    runtime.announce_on_connect().await.unwrap();
    runtime.announce_on_connect().await.unwrap();
    let deferred_at = runtime.last_announce_at().unwrap();
    let before = crate::testing::debug_snapshot().len();
    sleep(Duration::from_millis(20)).await;

    runtime.announce_on_connect().await.unwrap();

    assert_eq!(runtime.last_announce_at(), Some(deferred_at));
    let coalesced = coalesced_line(&hash8);
    assert_eq!(
        crate::testing::debug_snapshot()
            .into_iter()
            .skip(before)
            .filter(|line| *line == coalesced)
            .count(),
        1
    );
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

#[cfg(unix)]
mod agent_label {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_announces_the_agent_from_the_options_after_the_name() {
        let named = |config: &mut MeshConfig| config.display_name = Some("alice".to_string());
        let options = NodeOptions {
            agent: Some("pr-reviewer".to_string()),
            ..NodeOptions::default()
        };
        let agent = started_runtime_with_options("node-agent-label", options, named).await;
        assert_eq!(
            agent.runtime.announced_name().as_deref(),
            Some("alice . pr-reviewer")
        );
        agent.runtime.shutdown().await.unwrap();
        agent.relay_handle.abort();

        let plain = started_runtime_with("node-agent-label-plain", named).await;
        assert_eq!(plain.runtime.announced_name().as_deref(), Some("alice"));
        plain.runtime.shutdown().await.unwrap();
        plain.relay_handle.abort();
    }
}

/// The heartbeat goes through `announce_now`; once the floor lets one through it
/// moves the mirror like any other announce, a refused one
/// (the floor still holding) moves nothing, and a re-key neither clears the mirror
/// nor restarts the join clock: the fork's announce is just the newest announce.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announce_now_moves_the_mirror_and_a_rekey_keeps_it_and_the_join_clock() {
    let started = started_runtime("node-mirror-announce-now-rekey").await;
    let runtime = &started.runtime;
    let joined_at = runtime.joined_at();
    let at_start = runtime
        .last_announce_at()
        .expect("the start announce is recorded");
    assert!(
        at_start <= joined_at,
        "the start announce is sent before the join completes: {at_start:?} vs {joined_at:?}"
    );

    // Within the floor nothing is sent and the mirror stays put.
    assert!(!runtime.announce_now().await.unwrap());
    assert_eq!(runtime.last_announce_at(), Some(at_start));

    // Floor lifted (as the heartbeat finds it a period later): the announce moves it.
    runtime.destination.lock().await.last_announce = None;
    sleep(Duration::from_millis(20)).await;
    assert!(runtime.announce_now().await.unwrap());
    let after_heartbeat = runtime.last_announce_at().unwrap();
    assert!(
        after_heartbeat > at_start,
        "{at_start:?} then {after_heartbeat:?}"
    );
    assert_eq!(
        runtime.joined_at(),
        joined_at,
        "an announce never moves the join"
    );

    // A re-key announces the fork at once; the mirror advances and the join holds.
    sleep(Duration::from_millis(20)).await;
    runtime
        .rekey(ForkRekey {
            original_instance_id: Some(runtime.instance_id().await),
            fork_instance_id: fresh_instance_id(),
        })
        .await
        .unwrap();
    let after_rekey = runtime
        .last_announce_at()
        .expect("a re-key never clears the mirror");
    assert!(
        after_rekey > after_heartbeat,
        "{after_heartbeat:?} then {after_rekey:?}"
    );
    assert_eq!(
        runtime.joined_at(),
        joined_at,
        "a re-key never restarts the join clock"
    );
    assert!(runtime.announces());

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();

    // A silent node re-keys without announcing: the mirror stays empty afterwards too.
    let silent = started_runtime_with("node-mirror-silent-rekey", |config| {
        config.announce = false;
    })
    .await;
    let joined_at = silent.runtime.joined_at();
    assert_eq!(silent.runtime.last_announce_at(), None);
    silent
        .runtime
        .rekey(ForkRekey {
            original_instance_id: Some(silent.runtime.instance_id().await),
            fork_instance_id: fresh_instance_id(),
        })
        .await
        .unwrap();
    assert_eq!(silent.runtime.last_announce_at(), None);
    assert_eq!(silent.runtime.joined_at(), joined_at);
    silent.runtime.shutdown().await.unwrap();
    silent.relay_handle.abort();
}

/// The floor holds an announce sent five seconds short of `REANNOUNCE_FLOOR_SECS` ago
/// back, sending nothing, and lets one sent a second past it through.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announce_now_holds_inside_the_reannounce_floor_and_sends_once_past_it() {
    install_log_collector();
    let started = started_runtime("node-reannounce-floor-edge").await;
    let runtime = &started.runtime;
    let hash8 = short(&runtime.current_destination_hash()).to_string();

    runtime.destination.lock().await.last_announce =
        Some(Instant::now() - Duration::from_secs(REANNOUNCE_FLOOR_SECS - 5));
    let before = debug_snapshot().len();
    assert!(!runtime.announce_now().await.unwrap(), "inside the floor");
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        announces_since(before, &hash8),
        0,
        "nothing sent inside the floor"
    );

    runtime.destination.lock().await.last_announce =
        Some(Instant::now() - Duration::from_secs(REANNOUNCE_FLOOR_SECS + 1));
    let before = debug_snapshot().len();
    assert!(runtime.announce_now().await.unwrap(), "past the floor");
    wait_until("the announce past the floor", || {
        announces_since(before, &hash8) == 1
    })
    .await;

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// A node on a `TransportRelay`, installed in its own slot with a recording notifier.
#[cfg(unix)]
struct RelayNode {
    runtime: Arc<MeshRuntime>,
    slot: Arc<MeshSlot>,
    notifier: Arc<RecordingSink>,
    hash: String,
    _tmp: TempDir,
}

#[cfg(unix)]
impl RelayNode {
    async fn start(tag: &str, port: u16) -> Self {
        Self::start_with(tag, port, NodeOptions::default()).await
    }

    async fn start_with(tag: &str, port: u16, options: NodeOptions) -> Self {
        Self::start_watched(tag, rnsd_config(port), options, true).await
    }

    /// A node on `config`, installed in a slot (which runs its interface watcher) when
    /// `watched`; an unwatched node greets no relay it connects to after it started.
    async fn start_watched(
        tag: &str,
        config: MeshConfig,
        options: NodeOptions,
        watched: bool,
    ) -> Self {
        let TestNodeAttempt {
            tmp,
            session: _session,
            result,
        } = TestNode::new(tag)
            .config(config)
            .options(options)
            .try_start()
            .await;
        let runtime = result.unwrap();
        let hash = runtime.destination_hash().await;
        let (slot, notifier) = notified_slot();
        if watched {
            slot.install(runtime.clone()).unwrap();
        }
        Self {
            runtime,
            slot,
            notifier,
            hash,
            _tmp: tmp,
        }
    }

    /// The moment the floor counts from: the last announce that set it.
    async fn floor_reference(&self) -> Instant {
        self.runtime
            .destination
            .lock()
            .await
            .last_announce
            .expect("the start announce sets the floor")
    }
}

/// How long the shared-instance client waits, past its reconnect wait, before it
/// re-announces every destination over a restored connection. Private to
/// `src/transport/links_parts/transport_sections/shared_instance_reconnect.rs` in
/// coyote-rns-transport 0.19.3.
#[cfg(unix)]
const REAPPEARED_ANNOUNCE_GRACE: Duration = Duration::from_secs(2);

/// How soon after a restarted rnsd listens again two nodes attached to it must reach
/// each other: two reconnect waits of each node's shared-instance client (the redial
/// refused while rnsd was down, then the one that connects), the client's re-announce
/// after it reconnects (one more reconnect wait plus its grace), and one link timeout
/// for the background card fetch that trusting the peer starts. rnsd hands each
/// re-announce on to its other clients at once, so it adds no wait of its own.
/// 2 + 2 + 2 + 2 + 10 = 18 s. Once the card fetch has settled, the resolves and
/// status requests run over a fresh link and take well under a second each, so they
/// sit inside the budget's slack.
#[cfg(unix)]
const RNSD_RESTART_REACH: Duration = LOCAL_RECONNECT_WAIT
    .saturating_mul(3)
    .saturating_add(REAPPEARED_ANNOUNCE_GRACE)
    .saturating_add(DEFAULT_LINK_TIMEOUT);

// Waits that start inside the timed block keep their own asserts only when those
// cannot fire before `RNSD_RESTART_REACH` ends the block with its report.
#[cfg(unix)]
const _: () = assert!(
    crate::mesh::test_support::PEER_FILING_TIMEOUT.as_millis() > RNSD_RESTART_REACH.as_millis()
);

/// Two nodes that trust each other on one rnsd, which restarts seconds after they
/// joined, inside the floor of their start announces. Each node's shared-instance
/// client redials the restarted rnsd and re-announces over the new connection, which
/// the node's floor does not gate: rnsd hears both destinations, each node hears the
/// other's greeting, and a status request each way goes through within seconds. A
/// greeting counts whether it lands as a sighting or as presence from a path
/// response: the test asserts reachability within seconds, not a sighting.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rnsd_restart_inside_the_floor_leaves_both_nodes_reachable_within_seconds() {
    use crate::mesh::test_support::wait_for_peer;

    install_log_collector();
    let rnsd = TransportRelay::start().await;
    rnsd.serve_as_shared_instance().await;
    let port = rnsd.port;
    let back_line = format!(
        "[mesh:relay] Back on the mesh service ({});",
        local_endpoint(port)
    );
    let mut announces = rnsd.announces().await;
    let a = RelayNode::start_with("node-rnsd-restart-reach-a", port, short_connect()).await;
    let b = RelayNode::start_with("node-rnsd-restart-reach-b", port, short_connect()).await;
    TransportRelay::heard_from_each(&mut announces, &[&a.hash, &b.hash]).await;
    wait_for_peer(&a.runtime, &b.hash).await;
    wait_for_peer(&b.runtime, &a.hash).await;
    for (truster, trusted) in [(&a, &b), (&b, &a)] {
        truster
            .runtime
            .trust()
            .trust_destination(
                truster.slot.as_ref(),
                &trusted.hash,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect("each node trusts the other");
    }
    // Stay connected past the client's stability window, so the stop counts as a drop
    // of a working connection rather than as a failed connect attempt.
    sleep(Duration::from_secs(2)).await;
    let floor_a = a.floor_reference().await;
    let floor_b = b.floor_reference().await;
    assert!(
        floor_a.elapsed() < Duration::from_secs(REANNOUNCE_FLOOR_SECS)
            && floor_b.elapsed() < Duration::from_secs(REANNOUNCE_FLOOR_SECS),
        "rnsd restarts inside the floor the start announces set"
    );

    rnsd.stop().await;
    let restarted_at = SystemTime::now();
    let (rnsd, mut announces) = TransportRelay::start_on_subscribed(port).await;
    rnsd.serve_as_shared_instance().await;
    let listening_at = Instant::now();
    let mut stages: Vec<(&'static str, Duration)> = Vec::new();
    let reached = timeout(RNSD_RESTART_REACH, async {
        let mut finished = |stage| stages.push((stage, listening_at.elapsed()));
        let back = |node: &RelayNode| {
            node.notifier
                .received()
                .iter()
                .flat_map(|rendered| rendered.lines())
                .any(|line| line.starts_with(&back_line))
        };
        poll_until(|| back(&a)).await;
        finished("a back on rnsd");
        poll_until(|| back(&b)).await;
        finished("b back on rnsd");
        let mut unheard = [&a.hash, &b.hash]
            .map(|hash| AddressHash::new_from_hex_string(hash).unwrap())
            .to_vec();
        while !unheard.is_empty() {
            match announces.recv().await {
                Ok(event) => {
                    let heard = event.destination.lock().await.desc.address_hash;
                    unheard.retain(|hash| *hash != heard);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
        finished("rnsd heard both");
        for (hearer, heard, stages_by_evidence) in [
            (
                &a,
                &b,
                [
                    "a heard b's greeting (sighting)",
                    "a heard b's greeting (presence)",
                ],
            ),
            (
                &b,
                &a,
                [
                    "b heard a's greeting (sighting)",
                    "b heard a's greeting (presence)",
                ],
            ),
        ] {
            let mut evidence = None;
            poll_until(|| {
                let peers = hearer.runtime.peers();
                evidence = [
                    peers.get(&heard.hash).map(|peer| peer.last_seen),
                    peers.presence_at(&heard.hash),
                ]
                .iter()
                .position(|at| at.is_some_and(|at| at >= restarted_at));
                evidence.is_some()
            })
            .await;
            finished(
                stages_by_evidence[evidence.expect("poll_until returns once evidence is found")],
            );
        }
        // A request made while the card fetch runs would ride that fetch's pending
        // link, so each direction waits for its fetch to settle first.
        for (asker, answerer, pair, settled, resolved, answered) in [
            (
                &a,
                &b,
                "a->b",
                "card fetch settled a->b",
                "resolved a->b",
                "request_status a->b",
            ),
            (
                &b,
                &a,
                "b->a",
                "card fetch settled b->a",
                "resolved b->a",
                "request_status b->a",
            ),
        ] {
            wait_for_peer(&asker.runtime, &answerer.hash).await;
            finished(settled);
            let Some(desc) = asker.runtime.resolve_destination(&answerer.hash).await else {
                return Err(format!("resolve {pair} failed: no destination known"));
            };
            finished(resolved);
            if let Err(err) = asker.runtime.request_status(Route::unasked(desc)).await {
                return Err(format!("request_status {pair} failed: {err:?}"));
            }
            finished(answered);
        }
        Ok(())
    })
    .await;
    let cause = match reached {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(err),
        Err(_) => Some(format!("timed out after {RNSD_RESTART_REACH:?}")),
    };
    if let Some(cause) = cause {
        let last = stages.last().map_or("none", |(stage, _)| *stage);
        let logs = debug_snapshot();
        let tail = logs[logs.len().saturating_sub(40)..].join("\n");
        let mut pairs = Vec::new();
        for (hearer, heard, pair) in [(&a, &b, "a->b"), (&b, &a, "b->a")] {
            let peers = hearer.runtime.peers();
            let last_seen = peers.get(&heard.hash).map(|peer| peer.last_seen);
            let presence = peers.presence_at(&heard.hash);
            let hash = AddressHash::new_from_hex_string(&heard.hash).unwrap();
            let has_path = match hearer.runtime.transport_handle().await {
                Some(transport) => Some(transport.has_path(&hash).await),
                None => None,
            };
            pairs.push(format!(
                "{pair}: last_seen {last_seen:?} vs restarted_at {restarted_at:?}, \
                 presence {presence:?}, has_path {has_path:?}, path marked suspect {}",
                hearer.runtime.route_book().is_marked(&heard.hash)
            ));
        }
        panic!(
            "the nodes did not reach each other after the restarted rnsd listened\n\
             cause: {cause}\nlast stage reached: {last}\nstages: {stages:?}\n\
             a's interfaces: {:?}\nb's interfaces: {:?}\n\
             card fetch running a->b: {}, b->a: {}\n{}\nlast debug lines:\n{tail}",
            states_of(&a.runtime),
            states_of(&b.runtime),
            a.runtime.card_cadence().fetch_running(&b.hash),
            b.runtime.card_cadence().fetch_running(&a.hash),
            pairs.join("\n"),
        );
    }
    assert_eq!(a.floor_reference().await, floor_a);
    assert_eq!(b.floor_reference().await, floor_b);

    assert!(a.slot.stop().await.unwrap());
    assert!(b.slot.stop().await.unwrap());
    rnsd.stop().await;
}

/// The host changes network and no interface reconnects: every path A holds may rest
/// on the old network, so the path it held to B is marked suspect too.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_change_alone_marks_every_held_path_suspect() {
    use crate::mesh::test_support::wait_for_peer;

    install_log_collector();
    let relay = TransportRelay::start().await;
    let a = RelayNode::start("node-moved-a", relay.port).await;
    let b = RelayNode::start("node-moved-b", relay.port).await;
    wait_for_peer(&a.runtime, &b.hash).await;
    let transport = a.runtime.transport_handle().await.unwrap();
    let b_hash = AddressHash::new_from_hex_string(&b.hash).unwrap();
    assert!(transport.path_interface(&b_hash).await.is_some());
    assert!(!a.runtime.route_book().is_marked(&b.hash));

    let change = UpstreamChange {
        reconnected: Vec::new(),
        network_changed: vec!["en0".to_string()],
    };
    a.runtime.after_upstream_change(&change);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !a.runtime.route_book().is_marked(&b.hash) {
        assert!(
            Instant::now() < deadline,
            "a network change with no reconnect never marked the path to B suspect"
        );
        sleep(Duration::from_millis(100)).await;
    }

    assert!(a.slot.stop().await.unwrap());
    b.runtime.shutdown().await.unwrap();
    relay.stop().await;
}

/// The transport alone decides which route a destination takes, rnsd for a node
/// attached to it: a node asks for no route of its own when one of rnsd's upstreams
/// goes offline and comes back, or when an announce arrives while one is offline, and
/// its own interfaces' disconnects leave the paths over them reading as they were.
#[cfg(unix)]
mod rnsd_route_choice_tests {
    use super::*;
    use crate::mesh::routes::RouteFacts;
    use crate::mesh::test_support::{FakeRnsd, PeerStub, map, rnsd_stat, routes_over, wait_until};
    use crate::mesh::upstream::TransitionKind;
    use rns_transport::transport::InterfaceEventKind;

    const TEAM_RELAY: &str = "TCPInterface[Team Relay/192.168.0.84:4244]";
    const PUBLIC_HUB: &str = "TCPInterface[Public Hub/reticulum.nepamesh.com:4242]";

    /// What the stand-in rnsd reports: whether Team Relay is online (the Public Hub
    /// always is), and its one path row's interface and hops.
    #[derive(Clone, Copy)]
    struct RnsdView {
        relay_online: bool,
        row_over: &'static str,
        hops: u8,
    }

    /// A stand-in rnsd holding one row to `destination` as `view` says at each request.
    async fn rnsd_routing(
        destination: AddressHash,
        view: Arc<parking_lot::Mutex<RnsdView>>,
    ) -> FakeRnsd {
        let learned = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        FakeRnsd::start(move |(verb, what)| {
            let view = *view.lock();
            match (verb.as_str(), what.as_str()) {
                ("get", "path_table") => rmpv::Value::Array(vec![map(vec![
                    ("hash", rmpv::Value::Binary(destination.as_slice().to_vec())),
                    ("timestamp", rmpv::Value::F64(learned)),
                    ("via", rmpv::Value::Binary(vec![0x11; 16])),
                    ("hops", rmpv::Value::from(view.hops)),
                    ("expires", rmpv::Value::F64(learned + 604_800.0)),
                    ("interface", rmpv::Value::from(view.row_over)),
                ])]),
                ("get", "interface_stats") => map(vec![(
                    "interfaces",
                    rmpv::Value::Array(vec![
                        rnsd_stat(TEAM_RELAY, view.relay_online),
                        rnsd_stat(PUBLIC_HUB, true),
                    ]),
                )]),
                ("drop", "path") => rmpv::Value::from(true),
                ("get", "next_hop_if_name") => rmpv::Value::from("None"),
                ("get", "first_hop_timeout") => rmpv::Value::F64(6.05),
                _ => rmpv::Value::Nil,
            }
        })
        .await
    }

    /// A node whose shared instance is `stub` and whose local rnsd reads as `rnsd`,
    /// installed in a slot so its interface watcher runs, that has filed `stub` and
    /// trusts it.
    async fn trusting_the_stub(
        tag: &str,
        rnsd: &FakeRnsd,
        rnsd_dir: &TempDir,
        stub: &PeerStub,
    ) -> (TestNodeHandle, Arc<MeshSlot>) {
        let node = TestNode::new(tag)
            .config(rnsd_config(stub.port()))
            .options(NodeOptions {
                rnsd: rnsd.locator(rnsd_dir),
                ..NodeOptions::default()
            })
            .start()
            .await;
        let runtime = node.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
        stub.announce(Some("Stub")).await;
        let to = stub.destination_hex();
        stub.wait_to_be_filed(&runtime.peers(), &to).await;
        runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &to,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        stub.wait_until_reachable(&runtime).await;
        (node, slot)
    }

    fn transitions_of(runtime: &MeshRuntime, kind: TransitionKind) -> usize {
        runtime
            .interface_transitions()
            .snapshot()
            .iter()
            .filter(|transition| transition.interface == TEAM_RELAY && transition.kind == kind)
            .count()
    }

    /// Asserts for a while that rnsd is told to drop no path.
    async fn assert_no_drop_for_a_while(rnsd: &FakeRnsd, after: &str) {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            assert_eq!(
                rnsd.drops(),
                0,
                "{after}, Coyote asked rnsd to drop a path: {:?}",
                rnsd.asked()
            );
            sleep(POLL).await;
        }
    }

    /// A trusted session reached in 1 hop over Team Relay; Team Relay goes offline,
    /// rnsd finds the session 3 hops over the Public Hub, and Team Relay comes back
    /// online. The route rnsd holds stays as it is: nothing is dropped or asked for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upstream_that_comes_back_leaves_rnsds_route_alone() {
        let stub = PeerStub::listen("node-upstream-back-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
        let destination = AddressHash::new_from_hex_string(&stub.destination_hex()).unwrap();
        let view = Arc::new(parking_lot::Mutex::new(RnsdView {
            relay_online: true,
            row_over: TEAM_RELAY,
            hops: 1,
        }));
        let rnsd = rnsd_routing(destination, view.clone()).await;
        let rnsd_dir = TempDir::new("node-upstream-back-rnsd");
        let (node, slot) = trusting_the_stub("node-upstream-back", &rnsd, &rnsd_dir, &stub).await;
        let runtime = node.runtime.clone();

        view.lock().relay_online = false;
        wait_until("the watcher to see Team Relay go offline", || {
            transitions_of(&runtime, TransitionKind::Down) == 1
        })
        .await;
        sleep(WATCH_SETTLE).await;
        *view.lock() = RnsdView {
            relay_online: true,
            row_over: PUBLIC_HUB,
            hops: 3,
        };
        wait_until("the watcher to see Team Relay come back", || {
            transitions_of(&runtime, TransitionKind::Up) == 1
        })
        .await;
        assert_no_drop_for_a_while(&rnsd, "after Team Relay came back").await;

        assert!(slot.stop().await.unwrap());
    }

    /// rnsd holds a trusted session's route over Team Relay, which is offline, and an
    /// announce for the session arrives. The route rnsd holds stays as it is: nothing
    /// is dropped or asked for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_announce_while_an_upstream_is_offline_leaves_rnsds_route_alone() {
        let stub =
            PeerStub::listen("node-announce-offline-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
        let destination = AddressHash::new_from_hex_string(&stub.destination_hex()).unwrap();
        let view = Arc::new(parking_lot::Mutex::new(RnsdView {
            relay_online: true,
            row_over: TEAM_RELAY,
            hops: 1,
        }));
        let rnsd = rnsd_routing(destination, view.clone()).await;
        let rnsd_dir = TempDir::new("node-announce-offline-rnsd");
        let (node, slot) =
            trusting_the_stub("node-announce-offline", &rnsd, &rnsd_dir, &stub).await;
        let runtime = node.runtime.clone();

        view.lock().relay_online = false;
        let seen = runtime
            .rnsd_reader()
            .unwrap()
            .read_tcp_interfaces()
            .await
            .expect("the stand-in rnsd answers");
        assert!(
            seen.iter()
                .any(|interface| interface.name == TEAM_RELAY && !interface.online)
        );
        let mut announces = runtime
            .transport_handle()
            .await
            .unwrap()
            .recv_announces()
            .await;
        // An announce stamped in the same second as the last one the node took is no
        // newer, so the stub announces again each second until one is taken.
        let deadline = Instant::now() + INTEROP_TIMEOUT;
        'heard: loop {
            assert!(
                Instant::now() < deadline,
                "the node never took the session's announce"
            );
            stub.announce(Some("Stub")).await;
            let next = tokio::time::Instant::now() + Duration::from_secs(1);
            while let Ok(event) = tokio::time::timeout_at(next, announces.recv()).await {
                if event.unwrap().destination.lock().await.desc.address_hash == destination {
                    break 'heard;
                }
            }
        }
        assert_no_drop_for_a_while(&rnsd, "after an announce with Team Relay offline").await;

        assert!(slot.stop().await.unwrap());
    }

    /// A node holds a path over its own interface, which disconnects and connects
    /// again. Read without rnsd, the path still reads as up and unchanged, and the
    /// reconnect leaves a mark on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_own_path_over_a_reconnected_interface_reads_up_and_is_marked() {
        let stub = PeerStub::listen("node-own-path-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
        let node = TestNode::new("node-own-path")
            .config(rnsd_config(stub.port()))
            .start()
            .await;
        let runtime = node.runtime.clone();
        stub.announce(Some("Stub")).await;
        let to = stub.destination_hex();
        stub.wait_to_be_filed(&runtime.peers(), &to).await;
        let destination = AddressHash::new_from_hex_string(&to).unwrap();
        let transport = runtime.transport_handle().await.unwrap();
        let deadline = Instant::now() + INTEROP_TIMEOUT;
        let path = loop {
            if let Some(path) = transport.path_interface(&destination).await {
                break path;
            }
            assert!(Instant::now() < deadline, "the node never held the path");
            sleep(POLL).await;
        };

        let book = runtime.route_book();
        assert!(!book.note_interface_event(
            path.iface,
            InterfaceEventKind::Disconnected {
                reason: DisconnectReason::PeerClosed,
            },
        ));
        assert!(book.note_interface_event(path.iface, InterfaceEventKind::Connected));
        let facts = routes_over(&transport, None, &runtime.interface_transitions, book)
            .facts(&destination)
            .await;
        assert!(
            matches!(
                facts,
                RouteFacts::Known {
                    online: Some(true),
                    changed_since: false,
                    ..
                }
            ),
            "{facts:?}"
        );
        runtime.after_interface_back(path.iface);
        wait_until("the reconnect to mark the path", || book.is_marked(&to)).await;

        runtime.shutdown().await.unwrap();
    }
}

/// The greeting for an upstream reconnect of the local rnsd or a change of this host's
/// network: once per transition, under the hourly cap, never moving the floor.
mod upstream_greeting_tests {
    use super::*;

    const RELAY: &str = "TCPInterface[Team Relay/192.168.0.84:4244]";

    fn reconnected() -> UpstreamChange {
        UpstreamChange {
            reconnected: vec![RELAY.to_string()],
            network_changed: Vec::new(),
        }
    }

    fn moved() -> UpstreamChange {
        UpstreamChange {
            reconnected: vec![RELAY.to_string()],
            network_changed: vec!["en0".to_string()],
        }
    }

    /// The lines read as the reconnect lines do, with a network change naming itself
    /// when it came with an upstream reconnect, in the user's words only; a node that
    /// does not announce gets none.
    #[test]
    fn the_upstream_and_network_lines_read_in_full() {
        assert_eq!(
            upstream_line(&reconnected(), &ReconnectGreeting::Announced).unwrap(),
            "TCPInterface[Team Relay/192.168.0.84:4244] reconnected upstream; this session showed itself online again so other sessions can find it"
        );
        assert_eq!(
            upstream_line(&moved(), &ReconnectGreeting::Announced).unwrap(),
            "This host's network changed; this session showed itself online again so other sessions can find it"
        );
        assert_eq!(
            upstream_line(&moved(), &ReconnectGreeting::PastCap).unwrap(),
            "This host's network changed; this session already sent its 8 greetings for this hour, so it waits for its next heartbeat, within about an hour, to show itself online; .mesh off then .mesh on does it now"
        );
        let failed = upstream_line(
            &reconnected(),
            &ReconnectGreeting::Failed(anyhow!("the transport said no")),
        )
        .unwrap();
        assert_eq!(
            failed,
            "TCPInterface[Team Relay/192.168.0.84:4244] reconnected upstream, but showing this session online failed; the next heartbeat will try again (details in the log)."
        );
        assert!(upstream_line(&moved(), &ReconnectGreeting::NodeDoesNotAnnounce).is_none());
        for change in [reconnected(), moved()] {
            for greeting in [
                ReconnectGreeting::Announced,
                ReconnectGreeting::PastCap,
                ReconnectGreeting::Failed(anyhow!("x")),
            ] {
                let line = upstream_line(&change, &greeting).unwrap();
                assert!(line.is_ascii(), "{line}");
                for word in ["peer", "node", "owner", "person"] {
                    assert!(!line.to_lowercase().contains(word), "{word} in {line}");
                }
            }
        }
    }

    /// Five transitions in an hour: the first four are greeted with an announce each
    /// and the fifth is past the cap; none moves the floor's reference, which the
    /// heartbeat honours too, so its clock is untouched.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn five_transitions_an_hour_greet_four_times_and_leave_the_floor_alone() {
        install_log_collector();
        let started = started_runtime("node-upstream-greet").await;
        let runtime = &started.runtime;
        let floor = runtime.destination.lock().await.last_announce;
        assert!(floor.is_some(), "the start announce sets the floor");
        let hash8 = short(&runtime.current_destination_hash()).to_string();
        let before = debug_snapshot().len();
        let mut budget = GreetingBudget::default();
        let now = Instant::now();
        let mut greetings = Vec::new();
        for minute in 0..5 {
            let greeting =
                greet(runtime, &mut budget, now + Duration::from_secs(60 * minute)).await;
            greetings.push(matches!(greeting, ReconnectGreeting::Announced));
            if minute == 4 {
                assert!(
                    matches!(greeting, ReconnectGreeting::PastCap),
                    "{greeting:?}"
                );
            }
        }
        assert_eq!(greetings, [true, true, true, true, false]);
        assert_eq!(
            announces_since(before, &hash8),
            RECONNECT_GREETINGS_PER_HOUR
        );
        assert_eq!(
            runtime.destination.lock().await.last_announce,
            floor,
            "the floor"
        );
        runtime.shutdown().await.unwrap();
    }

    /// One poll that found an upstream reconnect and a network change greets once
    /// and tells it on one `[mesh:relay]` line; the network change names it. A node
    /// that does not announce sends nothing and tells nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_poll_with_several_transitions_greets_once_on_one_line() {
        install_log_collector();
        for (announce, tag) in [
            (true, "node-upstream-burst"),
            (false, "node-upstream-burst-silent"),
        ] {
            let started = started_runtime_with(tag, |config| config.announce = announce).await;
            let runtime = started.runtime.clone();
            let (slot, notifier) = notified_slot();
            slot.install(runtime.clone()).unwrap();
            let hash8 = short(&runtime.current_destination_hash()).to_string();
            let before = debug_snapshot().len();
            let mut budget = GreetingBudget::default();
            let change = UpstreamChange {
                reconnected: vec![RELAY.to_string(), "TCPInterface[Backup]".to_string()],
                network_changed: vec!["en0".to_string(), "utun3".to_string()],
            };

            greet_upstream_change(
                &runtime,
                &slot,
                &mut budget,
                &mut GreetingBudget::moves(),
                &change,
            )
            .await;

            let line = "This host's network changed; this session showed itself online again so other sessions can find it";
            if announce {
                wait_until("the one greeting line", || {
                    notifier.lines().iter().any(|text| text.ends_with(line))
                })
                .await;
            }
            sleep(Duration::from_millis(300)).await;
            let told: Vec<String> = notifier
                .lines()
                .into_iter()
                .filter(|text| text.contains("[mesh:relay]"))
                .collect();
            assert_eq!(told.len(), usize::from(announce), "{told:?}");
            assert_eq!(announces_since(before, &hash8), usize::from(announce));
            assert!(slot.stop().await.unwrap());
        }
    }

    /// Moves and reconnects draw on budgets of their own. A move leaves the reconnect
    /// budget whole: after one, four reconnects still announce. With the reconnect
    /// budget spent, five roams in an hour each announce and say so, with no `already
    /// sent` line; moves stop only past `MOVE_GREETINGS_PER_HOUR`, which the line names.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_move_greets_on_its_own_budget_past_the_reconnect_cap() {
        install_log_collector();
        let started = started_runtime("node-upstream-move-budget").await;
        let runtime = started.runtime.clone();
        let (slot, notifier) = notified_slot();
        slot.install(runtime.clone()).unwrap();
        let hash8 = short(&runtime.current_destination_hash()).to_string();
        let mut reconnects = GreetingBudget::default();
        let mut moves = GreetingBudget::moves();

        let before = debug_snapshot().len();
        greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &moved()).await;
        for _ in 0..RECONNECT_GREETINGS_PER_HOUR {
            greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &reconnected())
                .await;
        }
        assert_eq!(
            announces_since(before, &hash8),
            1 + RECONNECT_GREETINGS_PER_HOUR,
            "the move took nothing from the reconnect budget"
        );

        let before = debug_snapshot().len();
        for _ in 0..5 {
            greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &moved()).await;
        }
        assert_eq!(announces_since(before, &hash8), 5, "every roam announced");
        greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &reconnected()).await;
        for _ in 7..=MOVE_GREETINGS_PER_HOUR {
            greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &moved()).await;
        }
        let past = debug_snapshot().len();
        greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &moved()).await;
        assert_eq!(announces_since(past, &hash8), 0, "past the move budget");

        let moved_line = "This host's network changed; this session showed itself online again so other sessions can find it";
        wait_until("every move line", || {
            notifier
                .lines()
                .iter()
                .filter(|text| text.ends_with(moved_line))
                .count()
                == MOVE_GREETINGS_PER_HOUR
        })
        .await;
        wait_until("the two lines past each cap", || {
            let lines = notifier.lines();
            lines.iter().any(|text| {
                text.contains("reconnected upstream; this session already sent its 4 greetings")
            }) && lines.iter().any(|text| {
                text.contains(
                    "This host's network changed; this session already sent its 8 greetings",
                )
            })
        })
        .await;
        assert_eq!(
            notifier
                .lines()
                .iter()
                .filter(|text| text.contains("already sent"))
                .count(),
            2,
            "{:?}",
            notifier.lines()
        );
        assert!(slot.stop().await.unwrap());
    }

    /// A node that does not announce sends nothing and keeps its budget whole.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_that_does_not_announce_is_not_greeted() {
        install_log_collector();
        let started =
            started_runtime_with("node-upstream-silent", |config| config.announce = false).await;
        let runtime = &started.runtime;
        let hash8 = short(&runtime.current_destination_hash()).to_string();
        let before = debug_snapshot().len();
        let mut budget = GreetingBudget::default();
        for _ in 0..5 {
            assert!(matches!(
                greet(runtime, &mut budget, Instant::now()).await,
                ReconnectGreeting::NodeDoesNotAnnounce
            ));
        }
        assert_eq!(announces_since(before, &hash8), 0);
        for _ in 0..RECONNECT_GREETINGS_PER_HOUR {
            assert!(budget.take(Instant::now()), "nothing was taken");
        }
        runtime.shutdown().await.unwrap();
    }

    /// Each budget grants its cap within an hour and refuses the next take; an hour
    /// after the first take that one stops counting and frees a slot.
    #[test]
    fn each_greeting_budget_grants_its_cap_an_hour_and_frees_a_slot_an_hour_on() {
        assert_eq!(RECONNECT_GREETINGS_PER_HOUR, 4);
        assert_eq!(MOVE_GREETINGS_PER_HOUR, 8);
        let start = Instant::now();
        for (mut budget, cap) in [
            (GreetingBudget::default(), RECONNECT_GREETINGS_PER_HOUR),
            (GreetingBudget::moves(), MOVE_GREETINGS_PER_HOUR),
        ] {
            let minute = |n: u64| start + Duration::from_secs(60 * n);
            for n in 0..cap as u64 {
                assert!(budget.take(minute(n)), "take {n} of {cap}");
            }
            assert!(!budget.take(minute(cap as u64)), "past the cap of {cap}");
            assert!(
                !budget.take(start + Duration::from_secs(3599)),
                "the first take still counts a second short of the hour"
            );
            assert!(
                budget.take(start + Duration::from_secs(3600)),
                "an hour after the first take its slot is free"
            );
            assert!(
                !budget.take(start + Duration::from_secs(3600)),
                "and only that one"
            );
        }
    }

    /// A change naming a network move greets once and draws on the moves budget,
    /// leaving the reconnect budget whole; a change with no move draws on the
    /// reconnect budget instead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_greeting_draws_on_the_budget_its_change_names() {
        install_log_collector();
        let started = started_runtime("node-upstream-budget-draw").await;
        let runtime = started.runtime.clone();
        let (slot, _notifier) = notified_slot();
        slot.install(runtime.clone()).unwrap();
        let hash8 = short(&runtime.current_destination_hash()).to_string();
        for (change, drawn) in [(moved(), (1, 0)), (reconnected(), (0, 1))] {
            let mut reconnects = GreetingBudget::default();
            let mut moves = GreetingBudget::moves();
            let before = debug_snapshot().len();
            greet_upstream_change(&runtime, &slot, &mut reconnects, &mut moves, &change).await;
            sleep(Duration::from_millis(300)).await;
            assert_eq!(announces_since(before, &hash8), 1, "{change:?}");
            assert_eq!(
                (moves.greeted_at.len(), reconnects.greeted_at.len()),
                drawn,
                "(moves, reconnects) drawn by {change:?}"
            );
        }
        assert!(slot.stop().await.unwrap());
        runtime.shutdown().await.unwrap();
    }

    /// The interface watcher is what greets a network change. Its host-address read
    /// (`if_addrs`) cannot be faked, so no test drives it through a real move; this
    /// holds only that the watcher still calls `greet_upstream_change`, whose
    /// behaviour the tests above pin.
    #[test]
    fn the_watcher_greets_through_greet_upstream_change() {
        use crate::mesh::test_support::read_source;
        let node = read_source(Path::new("src/mesh/node/watcher.rs"));
        let watcher = node
            .split_once("async fn watch_interfaces(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .expect("node/watcher.rs defines watch_interfaces")
            .0;
        assert!(
            watcher.contains("greet_upstream_change("),
            "the watcher greets an upstream change"
        );
    }

    /// The installed slot runs the interface watcher only for a node with interfaces
    /// to watch, and the watcher is what greets a network change: a node joined the
    /// usual way has them.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_runtime_has_interfaces_for_the_watcher() {
        let started = started_runtime("node-watched-interfaces").await;
        assert!(!started.runtime.watched_interfaces().is_empty());
        started.runtime.shutdown().await.unwrap();
    }
}

mod greeting_line_tests {
    use super::*;
    use crate::mesh::card::StatusError;
    use crate::mesh::file_share::FileShareError;

    /// The sentences this node prints for a silent peer and a link that never came up
    /// are plain ASCII.
    #[test]
    fn the_no_answer_and_unlinked_sentences_are_ascii() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let no_answer = PeerDecline::silent(&peer, own);
        let never_linked = RequestError::LinkActivationTimeout {
            path: STATUS_PATH.to_string(),
            after: Duration::from_secs(10),
            recently_seen: false,
            retried_to: None,
        };
        let sentences = [
            no_answer.to_string(),
            no_answer.next_action(),
            SendError::Declined(no_answer.clone()).to_string(),
            StatusError::Declined(no_answer.clone()).to_string(),
            StatusError::Transport(never_linked.clone()).to_string(),
            FileShareError::Transport(never_linked.clone()).to_string(),
            SendError::Propagation(PropagationError::Link(never_linked)).to_string(),
        ];
        for sentence in sentences {
            assert!(sentence.is_ascii(), "{sentence}");
            assert!(!sentence.contains(STATUS_PATH), "{sentence}");
        }
    }

    /// A client's first four reconnects within an hour are greeted and the fifth is
    /// not; a refused reconnect takes nothing, so an hour after the first greeting one
    /// more is greeted, and the next one an hour after the second.
    #[test]
    fn a_greeting_budget_greets_four_reconnects_an_hour() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut budget = GreetingBudget::default();
        for (reconnect, secs) in [0, 60, 120, 180].into_iter().enumerate() {
            assert!(budget.take(at(secs)), "reconnect {}", reconnect + 1);
        }
        assert!(!budget.take(at(600)), "the fifth reconnect within the hour");
        assert!(!budget.take(at(3599)), "one second short of the hour");
        assert!(budget.take(at(3600)), "an hour after the first greeting");
        assert!(
            !budget.take(at(3601)),
            "the hour holds the second, third and fourth greetings and the one just taken"
        );
        assert!(budget.take(at(3660)), "an hour after the second greeting");
    }
}

mod lan_silent_note_tests {
    use super::*;

    /// The note goes under an empty result only on a node that knows no peer, sits
    /// on no relay and has a LAN: a peer or a relay already reaches the mesh, and a
    /// node on relays alone has no multicast for a router to block.
    #[test]
    fn the_note_needs_no_known_peer_no_relay_and_a_lan() {
        assert_eq!(lan_silent_note(false, false, true), Some(LAN_SILENT_NOTE));
        assert_eq!(lan_silent_note(false, false, false), None, "no LAN");
        for (knows_peers, relay_online) in [(false, true), (true, false), (true, true)] {
            assert_eq!(
                lan_silent_note(knows_peers, relay_online, true),
                None,
                "peers {knows_peers}, relay {relay_online}"
            );
        }
    }

    /// The Windows VM of #105: the node joins its local rnsd, which runs the
    /// `[[Coyote Local]]` AutoInterface with no host, the `[[Coyote Sessions]]`
    /// loopback server, and a `[[Team Relay]]` set `enabled = No`, which RNS never
    /// builds. Nobody is heard. Whether no read has reached rnsd yet (the join read
    /// raced its restart and the quick read missed it) or one has, the empty list gets
    /// the note; a relay rnsd reads online, or a peer on disk, still takes it away.
    #[test]
    fn the_windows_vm_shape_gets_the_note_read_or_not_yet_read() {
        let note = |reading: Option<RnsdReading>, knows: bool| {
            let (relay, lan) = rnsd_note_inputs(reading);
            lan_silent_note(knows, relay, lan)
        };
        let vm = RnsdReading {
            lan: Some(crate::mesh::lan_count::LanReading::Count(0)),
            relay_online: false,
        };
        assert_eq!(
            note(None, false),
            Some(LAN_SILENT_NOTE),
            "no read reached rnsd yet"
        );
        assert_eq!(note(Some(vm), false), Some(LAN_SILENT_NOTE), "a read did");
        assert_eq!(
            note(
                Some(RnsdReading {
                    relay_online: true,
                    ..vm
                }),
                false
            ),
            None,
            "a relay rnsd reads online"
        );
        assert_eq!(note(None, true), None, "a peer on disk");
        assert_eq!(
            note(Some(RnsdReading { lan: None, ..vm }), false),
            None,
            "an rnsd read with no AutoInterface has no LAN"
        );
    }

    /// What the LAN reads never brings the note: an unknown count or no LAN reading at
    /// all, with a session heard, keeps it away, and with no rnsd AutoInterface known
    /// there is no LAN to be silent.
    #[test]
    fn an_unknown_or_empty_lan_reading_never_tells_the_note_over_a_heard_session() {
        for has_lan in [true, false] {
            assert_eq!(
                lan_silent_note(true, false, has_lan),
                None,
                "heard, lan {has_lan}"
            );
        }
        assert_eq!(lan_silent_note(false, false, false), None, "no LAN read");
    }

    /// No interval or idle line prints it: the interface watcher and the idle driver
    /// never name it, only the empty results the user asked for do.
    #[test]
    fn the_note_is_never_printed_unasked() {
        use crate::mesh::test_support::read_source;
        let node = read_source(Path::new("src/mesh/node/watcher.rs"));
        let watcher = node
            .split_once("async fn watch_interfaces(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .expect("node/watcher.rs defines watch_interfaces")
            .0;
        assert!(
            !watcher.contains("LAN_SILENT"),
            "the watcher prints no LAN note"
        );
        assert!(!read_source(Path::new("src/repl/idle.rs")).contains("LAN_SILENT"));
    }

    /// Every row the peer table holds counts while it is within `PEER_TTL` of now,
    /// one loaded from disk as much as one heard in this run; an older one does not.
    #[test]
    fn a_peer_row_within_the_ttl_counts_as_known_and_an_older_one_does_not() {
        let now = SystemTime::now();
        assert!(!knows_peers([], now));
        assert!(knows_peers([now - PEER_TTL / 2], now));
        assert!(knows_peers([now - PEER_TTL], now));
        assert!(!knows_peers([now - PEER_TTL - Duration::from_secs(1)], now));
        assert!(knows_peers(
            [now - PEER_TTL * 2, now - Duration::from_secs(5)],
            now
        ));
        assert!(
            knows_peers([now + Duration::from_secs(5)], now),
            "a row stamped ahead of this clock is fresh"
        );
    }

    /// A node no read of rnsd has reached yet knows no relay and reads as having a LAN,
    /// so an empty answer gets the note; a peer row within `PEER_TTL`, one loaded from
    /// disk as much as one heard, takes it away.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unread_rnsd_gives_the_note_and_a_peer_on_disk_takes_it() {
        use crate::mesh::test_support::started_runtime;

        let alone = started_runtime("lan-note-alone").await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(alone.runtime.clone()).unwrap();
        let now = SystemTime::now();
        assert_eq!(alone.runtime.silent_lan_note(now), Some(LAN_SILENT_NOTE));
        assert_eq!(
            alone.runtime.silent_lan_note_now(now).await,
            Some(LAN_SILENT_NOTE)
        );
        let sighting = alone.runtime.own_session_sighting("lan-note-peer", "peer");
        alone.runtime.peers().observe(sighting, now - PEER_TTL / 2);
        assert_eq!(alone.runtime.silent_lan_note(now), None, "a peer on disk");
        assert_eq!(alone.runtime.silent_lan_note_now(now).await, None);
        assert!(slot.stop().await.unwrap());
    }

    #[test]
    fn the_note_points_at_the_troubleshooting_page_section() {
        assert_eq!(
            LAN_SILENT_NOTE,
            "No one seen yet. If another host on your network should be here, many Wi-Fi routers block the multicast Coyote uses to find them; a relay works instead - see https://github.com/Dark-Alex-17/coyote/wiki/Mesh-Troubleshooting#when-the-lan-is-silent."
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_joins_only_the_configured_relay() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeHandle {
        tmp: _tmp,
        session,
        runtime,
        ..
    } = TestNode::new("node-join")
        .rnsd_port(addr.port())
        .start()
        .await;

    assert_eq!(
        runtime.interfaces(),
        vec![format!("mesh service at 127.0.0.1:{}", addr.port())]
    );
    let instance_id = runtime.instance_id().await;
    assert_eq!(session.mesh_instance_id(), Some(instance_id.as_str()));
    assert!(
        runtime
            .has_destination(&runtime.destination_hash().await)
            .await
    );
    assert_eq!(runtime.fingerprint().len(), 32);

    runtime.shutdown().await.unwrap();
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_persists_peer_table_under_cache_dir_mesh() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeHandle {
        tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-persist-peers")
        .rnsd_port(addr.port())
        .start()
        .await;
    let peers_path = mesh_cache_dir(&mesh_paths(&tmp).cache_dir).join("peers.json");
    runtime.peers().observe(
        PeerSighting {
            destination_hash: "persisted-on-stop".to_string(),
            identity_hash: "identity".to_string(),
            name_hash: "name".to_string(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
        },
        SystemTime::now(),
    );
    assert!(
        !peers_path.exists(),
        "a change must not be written before the persist interval or stop"
    );
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime).unwrap();

    assert!(slot.stop().await.unwrap());

    let bytes = std::fs::read(&peers_path)
        .unwrap_or_else(|err| panic!("{} must exist after stop: {err}", peers_path.display()));
    let file: PeerTableFile = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(file.version, PEER_TABLE_VERSION);
    assert_eq!(file.peers.len(), 1);
    assert_eq!(file.peers[0].destination_hash, "persisted-on-stop");
    relay_handle.abort();
}

/// With another process holding the peer table's file lock, the stop's write waits
/// for it off the async workers: on a runtime with one worker another task keeps
/// running for the whole stop.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_waits_on_the_peer_table_lock_without_blocking_a_worker() {
    use crate::mesh::lock::acquire_mesh_lock;

    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeHandle {
        tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-persist-peers-off-worker")
        .rnsd_port(addr.port())
        .start()
        .await;
    let peers_path = mesh_cache_dir(&mesh_paths(&tmp).cache_dir).join("peers.json");
    runtime.peers().observe(
        PeerSighting {
            destination_hash: "persisted-on-stop".to_string(),
            identity_hash: "identity".to_string(),
            name_hash: "name".to_string(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
        },
        SystemTime::now(),
    );
    let held = acquire_mesh_lock(
        &peers_path.with_added_extension("lock"),
        "mesh table of seen sessions",
        Duration::ZERO,
    )
    .unwrap();
    let longest_gap = Arc::new(parking_lot::Mutex::new(Duration::ZERO));
    let ticker = tokio::spawn({
        let longest_gap = Arc::clone(&longest_gap);
        async move {
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let gap = last.elapsed();
                let mut longest = longest_gap.lock();
                *longest = (*longest).max(gap);
                last = std::time::Instant::now();
            }
        }
    });

    let stopped = tokio::spawn(async move { runtime.shutdown().await });
    stopped.await.unwrap().unwrap();
    ticker.abort();
    drop(held);

    let longest = *longest_gap.lock();
    assert!(
        longest < Duration::from_secs(1),
        "the one worker stalled for {longest:?} while the stop waited on the lock"
    );
    relay_handle.abort();
}

#[cfg(unix)]
mod persisted_propagation_node_tests {
    use super::*;
    use crate::mesh::propagation::test_support::FakeNode as PostingNode;
    use crate::mesh::propagation_fetch::FETCH_TRANSFER_LIMIT_KB;
    use crate::mesh::test_support::FakeNode;

    const FETCH_DEADLINE: Duration = Duration::from_secs(30);

    async fn start_on(tmp: &TempDir, port: u16) -> Arc<MeshRuntime> {
        let mut session = Session::default();
        TestNode::untagged()
            .rnsd_port(port)
            .start_in(tmp, &mut session)
            .await
            .unwrap()
    }

    async fn stop(runtime: &Arc<MeshRuntime>) {
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_heard_before_stop_is_fetched_from_after_a_restart_without_an_announce() {
        // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the fake matches it.
        let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-persist-propagation-nodes");
        let table_path = mesh_cache_dir(&tmp.path.join("cache")).join(PROPAGATION_NODE_TABLE_FILE);

        let first = start_on(&tmp, fake.listener.port).await;
        fake.announce().await;
        wait_until("the runtime to file the propagation node", || {
            first.propagation_nodes().select().is_ok()
        })
        .await;
        stop(&first).await;
        assert!(
            table_path.exists(),
            "{} must exist after stop",
            table_path.display()
        );

        let second = start_on(&tmp, fake.listener.port).await;
        let selected = second.propagation_nodes().select().unwrap();
        assert_eq!(
            selected.destination.address_hash.to_hex_string(),
            fake.hex()
        );
        let sink = CountingSink::default();
        fake.script.reply_with([rmpv::Value::Array(vec![])]);
        let report = tokio::time::timeout(FETCH_DEADLINE, second.fetch_propagated(&sink))
            .await
            .expect("the fetch must finish within FETCH_DEADLINE")
            .unwrap();
        assert_eq!(report.node, fake.hex());
        assert_eq!(report.listed, 0);

        stop(&second).await;
        fake.stop().await;
    }

    /// The node never announces, so the only way the runtime learns a path to it is the
    /// request the post makes before opening its link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_post_to_a_persisted_node_with_no_path_asks_for_one_and_succeeds() {
        let mut node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-post-persisted-node");
        let table_path = mesh_cache_dir(&tmp.path.join("cache")).join(PROPAGATION_NODE_TABLE_FILE);
        let persisted = PropagationNodeTable::load(table_path, SystemTime::now()).unwrap();
        persisted.observe(
            PropagationNode {
                destination: node.desc,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        persisted.persist_if_dirty().unwrap();

        let runtime = start_on(&tmp, node.port).await;
        let selected = runtime.propagation_nodes().select().unwrap();
        let transport = runtime.transport_handle().await.unwrap();
        assert!(
            !transport.has_path(&node.desc.address_hash).await,
            "a node that never announced has no path yet"
        );

        let recipient = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let options = PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..PropagationOptions::default()
        };
        runtime
            .post_to_node(
                &recipient,
                &selected,
                |_| OutboundMessage {
                    title: None,
                    content: b"posted after a path request".to_vec(),
                    fields: None,
                },
                &options,
            )
            .await
            .unwrap();
        assert!(transport.has_path(&node.desc.address_hash).await);
        node.next_received().await;

        stop(&runtime).await;
        node.stop().await;
    }

    /// The persisted node is gone: nothing answers the one path request the post makes
    /// before opening its link, so the post fails as a link with no known path after
    /// that one `PATH_REQUEST_TIMEOUT`, and the link does not ask a second time. A
    /// post caught in that wait still ends promptly with `Cancelled` when the node is
    /// stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_post_to_a_persisted_node_that_does_not_answer_waits_one_path_request_and_a_stop_ends_it()
     {
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-post-persisted-node-gone");
        let table_path = mesh_cache_dir(&tmp.path.join("cache")).join(PROPAGATION_NODE_TABLE_FILE);
        let gone = crate::mesh::propagation::propagation_node_destination(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
        );
        let persisted = PropagationNodeTable::load(table_path, SystemTime::now()).unwrap();
        persisted.observe(
            PropagationNode {
                destination: gone,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        persisted.persist_if_dirty().unwrap();

        let runtime = start_on(&tmp, relay.port).await;
        let selected = runtime.propagation_nodes().select().unwrap();
        let recipient = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let options = PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..PropagationOptions::default()
        };
        let build = |_: &OriginName| OutboundMessage {
            title: None,
            content: b"posted to a node that is gone".to_vec(),
            fields: None,
        };

        let asked = Instant::now();
        let err = runtime
            .post_to_node(&recipient, &selected, build, &options)
            .await
            .unwrap_err();
        let waited = asked.elapsed();

        assert!(
            matches!(&err, PropagationError::Link(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
            "{err:?}"
        );
        assert!(
            waited >= PATH_REQUEST_TIMEOUT
                && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
            "the post waited {waited:?} for the path request"
        );

        let waiting = tokio::spawn({
            let runtime = runtime.clone();
            let selected = selected.clone();
            async move {
                runtime
                    .post_to_node(&recipient, &selected, build, &options)
                    .await
            }
        });
        sleep(Duration::from_secs(1)).await;
        let stopping = Instant::now();
        stop(&runtime).await;
        let outcome = tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("stopping the node must end the post's path-request wait")
            .unwrap();
        assert!(
            matches!(outcome, Err(PropagationError::Cancelled)),
            "{outcome:?}"
        );
        assert!(
            stopping.elapsed() < Duration::from_secs(3),
            "{:?}",
            stopping.elapsed()
        );
        relay.stop().await;
    }

    /// The fetch side of the same gone node: the one path request the fetch makes
    /// before its link goes unanswered, so the fetch fails as a link with no known path
    /// after that one `PATH_REQUEST_TIMEOUT` without the link asking again, and a fetch
    /// caught in that wait ends promptly with `Cancelled` when the node is stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_from_a_persisted_node_that_does_not_answer_waits_one_path_request_and_a_stop_ends_it()
     {
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-fetch-persisted-node-gone");
        let table_path = mesh_cache_dir(&tmp.path.join("cache")).join(PROPAGATION_NODE_TABLE_FILE);
        let gone = crate::mesh::propagation::propagation_node_destination(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
        );
        let persisted = PropagationNodeTable::load(table_path, SystemTime::now()).unwrap();
        persisted.observe(
            PropagationNode {
                destination: gone,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        persisted.persist_if_dirty().unwrap();
        let runtime = start_on(&tmp, relay.port).await;
        let sink = Arc::new(CountingSink::default());

        let asked = Instant::now();
        let err = runtime.fetch_propagated(&*sink).await.unwrap_err();
        let waited = asked.elapsed();

        assert!(
            matches!(&err, SyncError::Link(RequestError::LinkNotOpened(reason)) if reason.contains("is not reachable")),
            "{err:?}"
        );
        assert!(
            waited >= PATH_REQUEST_TIMEOUT
                && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
            "the fetch waited {waited:?} for the path request"
        );

        let waiting = tokio::spawn({
            let runtime = runtime.clone();
            let sink = sink.clone();
            async move { runtime.fetch_propagated(&*sink).await }
        });
        sleep(Duration::from_secs(1)).await;
        let stopping = Instant::now();
        stop(&runtime).await;
        let outcome = tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("stopping the node must end the fetch's path-request wait")
            .unwrap();
        assert!(matches!(outcome, Err(SyncError::Cancelled)), "{outcome:?}");
        assert!(
            stopping.elapsed() < Duration::from_secs(3),
            "{:?}",
            stopping.elapsed()
        );
        relay.stop().await;
    }

    /// A restarted runtime knows an offline peer only from its kept row and key: the
    /// transport holds no description for it and nothing answers its path request. The
    /// stored key is still enough to hold the message on the persisted propagation node,
    /// and the send pays the resolve's one path-request wait: the link that follows
    /// fails without asking again, so the fallback comes after one
    /// `PATH_REQUEST_TIMEOUT` plus the post, not two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_to_an_offline_peer_known_by_its_stored_key_is_held_on_a_propagation_node() {
        use crate::mesh::trust::TrustOptions;

        let mut node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-send-offline-stored-key");
        let cache = mesh_cache_dir(&tmp.path.join("cache"));
        let nodes =
            PropagationNodeTable::load(cache.join(PROPAGATION_NODE_TABLE_FILE), SystemTime::now())
                .unwrap();
        nodes.observe(
            PropagationNode {
                destination: node.desc,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        nodes.persist_if_dirty().unwrap();
        let peer = TransportIdentity::new_from_rand(OsRng);
        let desc = SingleInputDestination::new(peer, session_destination_name("offline")).desc;
        let destination = desc.address_hash.to_hex_string();
        let peers = PeerTable::load(cache.join("peers.json"), SystemTime::now()).unwrap();
        peers.observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: desc.identity.address_hash.to_hex_string(),
                name_hash: hex_lower(desc.name.as_name_hash_slice()),
                public_key: Some(desc.identity.to_hex_string()),
                display_name: Some("Off".to_string()),
                protocol_version: 1,
            },
            SystemTime::now(),
        );
        peers.persist_if_dirty().unwrap();

        let runtime = start_on(&tmp, node.port).await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &destination,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let transport = runtime.transport_handle().await.unwrap();
        assert!(
            transport
                .destination_desc(&desc.address_hash)
                .await
                .is_none()
        );
        assert!(!transport.has_path(&desc.address_hash).await);

        let message =
            OutboundPeer::new(PeerKind::Message, "held for later", None, None, None).unwrap();
        let asked = Instant::now();
        let outcome = runtime.send_peer(&destination, &message).await.unwrap();
        let waited = asked.elapsed();

        assert_eq!(outcome.via, PeerVia::StoreAndForward);
        assert!(
            waited >= PATH_REQUEST_TIMEOUT
                && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
            "the send waited {waited:?} before falling back"
        );
        node.next_received().await;

        assert!(slot.stop().await.unwrap());
        node.stop().await;
    }

    /// A trusted peer known only by its stored key, with no path, gets the farewell
    /// through the propagation node on file: no link is tried and no path request
    /// is waited on, so the whole leave stays inside its budget.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_to_a_trusted_peer_without_a_path_is_held_on_a_propagation_node() {
        use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
        use crate::mesh::trust::TrustOptions;

        let mut node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-farewell-no-path");
        let cache = mesh_cache_dir(&tmp.path.join("cache"));
        let nodes =
            PropagationNodeTable::load(cache.join(PROPAGATION_NODE_TABLE_FILE), SystemTime::now())
                .unwrap();
        nodes.observe(
            PropagationNode {
                destination: node.desc,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        nodes.persist_if_dirty().unwrap();
        let peer = TransportIdentity::new_from_rand(OsRng);
        let desc = SingleInputDestination::new(peer, session_destination_name("away")).desc;
        let destination = desc.address_hash.to_hex_string();
        let peers = PeerTable::load(cache.join("peers.json"), SystemTime::now()).unwrap();
        peers.observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: desc.identity.address_hash.to_hex_string(),
                name_hash: hex_lower(desc.name.as_name_hash_slice()),
                public_key: Some(desc.identity.to_hex_string()),
                display_name: Some("Away".to_string()),
                protocol_version: 1,
            },
            SystemTime::now(),
        );
        peers.persist_if_dirty().unwrap();

        let runtime = start_on(&tmp, node.port).await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &destination,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let transport = runtime.transport_handle().await.unwrap();
        assert!(!transport.has_path(&desc.address_hash).await);

        let started = Instant::now();
        let outcome = runtime.send_farewell().await;
        let took = started.elapsed();

        assert_eq!(
            outcome,
            FarewellOutcome {
                audience: 1,
                delivered: 0,
                held: 1,
                skipped: 0,
                skip_reasons: Default::default(),
            }
        );
        assert!(
            took < FAREWELL_BUDGET + Duration::from_millis(500),
            "the farewell waited {took:?}"
        );
        tokio::time::timeout(Duration::from_secs(10), node.next_received())
            .await
            .expect("the propagation node receives the held farewell");
        assert!(
            !runtime
                .requests_made()
                .iter()
                .any(|(path, _)| path == MESSAGE_PATH),
            "no link was tried to the peer"
        );

        assert!(slot.stop().await.unwrap());
        node.stop().await;
    }

    /// The same pathless trusted peer with no propagation node on file: the leg is
    /// skipped, its debug line says why, and the summary names the reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_with_no_propagation_node_on_file_logs_why_its_leg_was_skipped() {
        use crate::mesh::message::{FarewellOutcome, FarewellSkips};
        use crate::mesh::trust::TrustOptions;

        crate::testing::install_log_collector();
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let tmp = TempDir::new("node-farewell-no-node");
        let runtime = start_on(&tmp, relay.port).await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let peer = TransportIdentity::new_from_rand(OsRng);
        let desc = SingleInputDestination::new(peer, session_destination_name("away")).desc;
        let destination = desc.address_hash.to_hex_string();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: desc.identity.address_hash.to_hex_string(),
                name_hash: hex_lower(desc.name.as_name_hash_slice()),
                public_key: Some(desc.identity.to_hex_string()),
                display_name: None,
                protocol_version: 1,
            },
            SystemTime::now(),
        );
        runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &destination,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();

        let outcome = runtime.send_farewell().await;

        assert_eq!(
            outcome,
            FarewellOutcome {
                audience: 1,
                delivered: 0,
                held: 0,
                skipped: 1,
                skip_reasons: FarewellSkips {
                    no_propagation_node: 1,
                    ..FarewellSkips::default()
                },
            }
        );
        let logs = crate::testing::debug_snapshot();
        let reason = format!(
            "Mesh farewell for {} not held: no propagation node is filed",
            short(&destination)
        );
        assert!(
            logs.iter().any(|line| line.contains(&reason)),
            "the skipped leg says why: {logs:#?}"
        );
        assert!(
            logs.iter().any(|line| line.contains("Mesh farewell ")
                && line.contains(
                    "delivered to 0, held for 0, skipped 1 (no mailbox server) of 1 trusted peer(s)"
                )),
            "the summary names the reason: {logs:#?}"
        );

        assert!(slot.stop().await.unwrap());
        relay.stop().await;
    }

    /// Counts the sync requests a slot hands its idle driver.
    #[derive(Default)]
    struct SyncRequests(AtomicUsize);

    impl IdleSink for SyncRequests {
        fn push(&self, _note: IdleNotify) -> Result<(), IdleNotify> {
            Ok(())
        }

        fn request_sync(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn start_with_configured(
        tmp: &TempDir,
        port: u16,
        configured: &[String],
    ) -> Arc<MeshRuntime> {
        let mut config = rnsd_config(port);
        config.propagation_nodes = configured.to_vec();
        let mut session = Session::default();
        TestNode::untagged()
            .config(config)
            .start_in(tmp, &mut session)
            .await
            .unwrap()
    }

    /// The node never announces, as one whose hourly announce fell before the join:
    /// the configured hash, given in upper case, is asked for at join, the path
    /// response's announce files it, and the join-time sync is asked for again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_node_is_filed_from_its_path_response_at_join_and_the_sync_runs_again() {
        use crate::mesh::propagation::pn_announce_app_data;

        let node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        node.transport
            .set_destination_announce_app_data(&node.dest, Some(pn_announce_app_data(true, 0, 256)))
            .await;
        let hex = node.desc.address_hash.to_hex_string();
        let tmp = TempDir::new("node-configured-pn");
        let runtime = start_with_configured(&tmp, node.port, &[hex.to_uppercase()]).await;
        assert!(runtime.propagation_nodes().select().is_err());
        assert_eq!(
            runtime.configured_propagation_nodes().hashes(),
            std::slice::from_ref(&node.desc.address_hash)
        );

        let slot = Arc::new(MeshSlot::default());
        let syncs = Arc::new(SyncRequests::default());
        slot.set_idle(syncs.clone());
        slot.install(runtime.clone()).unwrap();

        wait_until("the configured node to be filed", || {
            runtime
                .propagation_nodes()
                .holds(&node.desc.address_hash, SystemTime::now())
        })
        .await;
        wait_until("the join-time sync to be asked again", || {
            syncs.0.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert_eq!(
            runtime
                .propagation_nodes()
                .select_for_posting()
                .unwrap()
                .destination
                .address_hash
                .to_hex_string(),
            hex
        );

        assert!(slot.stop().await.unwrap());
        node.stop().await;
    }

    /// A fetch that left more to come on a pinned node keeps the turn, so the drain
    /// asks that node again; one that finished, or failed, moves on; a typed sync's
    /// fetch from a named node never moves it.
    #[test]
    fn only_a_finished_or_failed_rotating_fetch_moves_the_pinned_turn() {
        use crate::mesh::propagation_fetch::MAX_WANTS_PER_FETCH;
        let report = |wanted, deferred| FetchReport {
            node: String::new(),
            listed: wanted,
            wanted,
            received: wanted,
            delivered: wanted,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred,
            deferred_after_ask: 0,
            acknowledged: wanted,
            left_for_session: 0,
        };
        assert!(moves_fetch_turn(true, &Ok(report(3, 0))));
        assert!(
            !moves_fetch_turn(true, &Ok(report(MAX_WANTS_PER_FETCH, 0))),
            "a full page"
        );
        assert!(
            !moves_fetch_turn(true, &Ok(report(3, 1))),
            "a deferred body"
        );
        assert!(moves_fetch_turn(
            true,
            &Err(SyncError::NoPropagationNode(
                NodeSelectionError::NoPropagationNode
            ))
        ));
        assert!(!moves_fetch_turn(false, &Ok(report(3, 0))), "a named node");
    }

    /// Two configured nodes are filed beside a nearer stranger: each fetch asks the
    /// configured node whose turn it is and moves the turn on, so two fetches ask both
    /// and the stranger is never asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetches_rotate_over_both_configured_nodes_and_never_ask_a_stranger() {
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let pn = |hops: u8| {
            let destination = crate::mesh::propagation::propagation_node_destination(
                *TransportIdentity::new_from_rand(OsRng).as_identity(),
            );
            (
                PropagationNode {
                    destination,
                    stamp_cost: 0,
                    per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                    propagation_enabled: true,
                },
                hops,
            )
        };
        let (first, second, stranger) = (pn(4), pn(5), pn(1));
        let hex_of = |node: &PropagationNode| node.destination.address_hash.to_hex_string();
        let tmp = TempDir::new("node-pinned-rotation");
        let runtime =
            start_with_configured(&tmp, relay.port, &[hex_of(&first.0), hex_of(&second.0)]).await;
        for (node, hops) in [&first, &second, &stranger] {
            runtime
                .propagation_nodes()
                .observe(node.clone(), *hops, SystemTime::now());
        }
        let sink = Arc::new(CountingSink::default());
        let mut asked = Vec::new();
        for _ in 0..3 {
            asked.push(hex_of(&runtime.propagation_nodes().select().unwrap()));
            let _ = runtime.fetch_propagated(&*sink).await;
        }
        assert_eq!(
            asked,
            [hex_of(&first.0), hex_of(&second.0), hex_of(&first.0)]
        );
        assert_eq!(runtime.propagation_nodes().fetch_rotation(), 2);

        stop(&runtime).await;
        relay.stop().await;
    }

    /// Picking a node to post to, as a send, an access request and a knock do, or to
    /// fetch from, as the idle sync does, with none filed: the error comes back at
    /// once and the configured node is asked for in the background and filed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn picking_a_node_with_none_filed_asks_for_the_configured_one() {
        use crate::mesh::propagation::pn_announce_app_data;

        for purpose in [NodePurpose::Posting, NodePurpose::Fetching] {
            let node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
            node.transport
                .set_destination_announce_app_data(
                    &node.dest,
                    Some(pn_announce_app_data(true, 0, 256)),
                )
                .await;
            let hex = node.desc.address_hash.to_hex_string();
            let tmp = TempDir::new("node-configured-pn-pick");
            let runtime = start_with_configured(&tmp, node.port, std::slice::from_ref(&hex)).await;

            let picked = runtime.propagation_node_for(purpose).await;
            assert!(
                matches!(picked, Err(NodeSelectionError::NoPropagationNode)),
                "{purpose:?}"
            );
            wait_until("the configured node to be filed", || {
                runtime
                    .propagation_nodes()
                    .holds(&node.desc.address_hash, SystemTime::now())
            })
            .await;
            let picked = runtime.propagation_node_for(purpose).await.unwrap();
            assert_eq!(picked.destination.address_hash.to_hex_string(), hex);

            stop(&runtime).await;
            node.stop().await;
        }
    }

    /// On a public hub strangers' nodes are filed while the configured one is not: a
    /// pick still asks for the configured node, which, once it answers, is filed and is
    /// then the only node posted to and fetched from (the sibling-start race, where the
    /// first path request went unanswered).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pick_with_only_strangers_filed_asks_for_the_configured_node() {
        use crate::mesh::propagation::{
            PropagationNode, pn_announce_app_data, propagation_node_destination,
        };

        let node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        node.transport
            .set_destination_announce_app_data(&node.dest, Some(pn_announce_app_data(true, 0, 256)))
            .await;
        let hex = node.desc.address_hash.to_hex_string();
        let tmp = TempDir::new("node-configured-pn-strangers");
        let runtime = start_with_configured(&tmp, node.port, std::slice::from_ref(&hex)).await;
        let stranger_desc =
            propagation_node_destination(*TransportIdentity::new_from_rand(OsRng).as_identity());
        let stranger =
            PropagationNode::from_announce(&stranger_desc, &pn_announce_app_data(true, 0, 256))
                .unwrap();
        runtime
            .propagation_nodes()
            .observe(stranger, 1, SystemTime::now());

        // Both picks are read before the round that may file the configured node.
        let table = runtime.propagation_nodes();
        for picked in [table.select_for_posting(), table.select()] {
            assert_eq!(
                picked.unwrap().destination.address_hash,
                stranger_desc.address_hash,
                "the configured node is not filed yet"
            );
        }
        let picked = runtime
            .propagation_node_for(NodePurpose::Posting)
            .await
            .unwrap();
        assert_eq!(
            picked.destination.address_hash, stranger_desc.address_hash,
            "this pick is made from the table as it stands"
        );
        wait_until("the configured node to be filed", || {
            runtime
                .propagation_nodes()
                .holds(&node.desc.address_hash, SystemTime::now())
        })
        .await;
        for purpose in [NodePurpose::Posting, NodePurpose::Fetching] {
            let picked = runtime.propagation_node_for(purpose).await.unwrap();
            assert_eq!(
                picked.destination.address_hash.to_hex_string(),
                hex,
                "once filed the configured node is the only target: {purpose:?}"
            );
        }

        stop(&runtime).await;
        node.stop().await;
    }

    /// A configured node whose path request went unanswered is asked for again by the
    /// node's own timer, with nothing typed and nothing posted, once the gap since the
    /// latest round has passed, and not before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_node_that_did_not_answer_is_asked_for_again() {
        install_log_collector();
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let silent = crate::mesh::propagation::propagation_node_destination(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
        )
        .address_hash
        .to_hex_string();
        let tmp = TempDir::new("node-configured-pn-asked-again");
        let runtime = start_with_configured(&tmp, relay.port, std::slice::from_ref(&silent)).await;
        let asked = format!(
            "Mesh asking for a path to configured propagation node {}",
            short(&silent)
        );
        let asks = || {
            debug_snapshot()
                .iter()
                .filter(|line| line.ends_with(&asked))
                .count()
        };
        let cancel = CancellationToken::new();
        let asking = tokio::spawn(ask_for_configured_nodes(
            Weak::new(),
            Arc::downgrade(&runtime),
            cancel.clone(),
            Duration::from_millis(200),
        ));
        wait_until("the first round to begin", || asks() == 1).await;
        wait_until("the first round to end", || {
            !runtime.configured_propagation_nodes.is_resolving()
        })
        .await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(asks(), 1, "not again within the gap");

        runtime.configured_propagation_nodes.forget_last_round();
        wait_until("the timer to ask again once the gap has passed", || {
            asks() == 2
        })
        .await;

        cancel.cancel();
        asking.await.unwrap();
        stop(&runtime).await;
        relay.stop().await;
    }

    /// Every post path and the idle sync pick their node through
    /// `propagation_node_for`, so each asks for the configured nodes while one is not
    /// filed; only the farewell, sent while the node leaves, picks without asking,
    /// beside the helper itself.
    #[test]
    fn every_post_path_and_the_idle_sync_pick_through_the_resolving_helper() {
        use crate::mesh::test_support::read_source;
        for (file, uses) in [
            ("src/mesh/message.rs", 1),
            ("src/mesh/access.rs", 1),
            ("src/mesh/node.rs", 2),
            ("src/repl/idle.rs", 1),
        ] {
            let code = if file == "src/mesh/message.rs" {
                source_scan::module_text(Path::new("src/mesh"), "message")
            } else if file == "src/mesh/node.rs" {
                source_scan::module_text(Path::new("src/mesh"), "node")
            } else {
                let source = read_source(Path::new(file));
                let code = source.split("\n#[cfg(test)]\nmod tests").next().unwrap();
                code.to_string()
            };
            assert_eq!(
                code.matches("propagation_node_for(").count()
                    - usize::from(file.ends_with("node.rs")),
                uses,
                "{file}"
            );
            let direct = code.matches(".select_for_posting()").count();
            let expected = usize::from(file.ends_with("message.rs") || file.ends_with("node.rs"));
            assert_eq!(
                direct, expected,
                "{file} picks a node to post to without asking"
            );
        }
    }

    /// A sync that finds no node filed asks the mesh for the configured one in the
    /// background: that sync still reports no node, and the node is filed after it.
    /// The node was never installed in a slot, so no round ran at join.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sync_with_no_node_filed_asks_for_the_configured_one_in_the_background() {
        use crate::mesh::propagation::pn_announce_app_data;

        let node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        node.transport
            .set_destination_announce_app_data(&node.dest, Some(pn_announce_app_data(true, 0, 256)))
            .await;
        let hex = node.desc.address_hash.to_hex_string();
        let tmp = TempDir::new("node-configured-pn-at-sync");
        let runtime = start_with_configured(&tmp, node.port, std::slice::from_ref(&hex)).await;
        let sink = Arc::new(CountingSink::default());

        let err = runtime.fetch_propagated(&*sink).await.unwrap_err();
        assert!(matches!(err, SyncError::NoPropagationNode(_)), "{err:?}");
        wait_until("the configured node to be filed after the sync", || {
            runtime
                .propagation_nodes()
                .holds(&node.desc.address_hash, SystemTime::now())
        })
        .await;

        stop(&runtime).await;
        node.stop().await;
    }

    /// A configured hash whose path response carries an announce it cannot use, and
    /// one nothing answers, are each told once however often they are asked for, and
    /// neither is filed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_hash_that_is_not_a_propagation_node_or_does_not_answer_is_told_once() {
        crate::testing::install_log_collector();
        let node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let not_a_node = node.desc.address_hash.to_hex_string();
        let silent = crate::mesh::propagation::propagation_node_destination(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
        )
        .address_hash
        .to_hex_string();
        let tmp = TempDir::new("node-configured-pn-unresolved");
        let runtime =
            start_with_configured(&tmp, node.port, &[not_a_node.clone(), silent.clone()]).await;

        assert!(!runtime.resolve_configured_propagation_nodes().await);
        assert!(!runtime.resolve_configured_propagation_nodes().await);

        let now = SystemTime::now();
        let address = |hex: &str| AddressHash::new_from_hex_string(hex).unwrap();
        assert!(
            !runtime
                .propagation_nodes()
                .holds(&address(&not_a_node), now)
        );
        assert!(!runtime.propagation_nodes().holds(&address(&silent), now));
        let logs = crate::testing::info_snapshot();
        let told = |needle: String| logs.iter().filter(|line| line.contains(&needle)).count();
        assert_eq!(
            told(format!(
                "Mesh configured propagation node {} answered its path request with an announce it could not use (",
                short(&not_a_node)
            )),
            1,
            "{logs:#?}"
        );
        assert_eq!(
            told(format!(
                "Mesh configured propagation node {} did not answer its path request within {} s; it is not filed",
                short(&silent),
                PATH_REQUEST_TIMEOUT.as_secs()
            )),
            1,
            "{logs:#?}"
        );

        stop(&runtime).await;
        node.stop().await;
    }

    /// A node named in `mesh.propagation_nodes` that never announces is filed from
    /// the answer to the path request made for it, and a sync fetches from it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_propagation_node_is_fetched_from() {
        use crate::mesh::propagation::pn_announce_app_data;

        // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the fake matches it.
        let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
        fake.listener
            .transport
            .set_destination_announce_app_data(
                &fake.listener.dest,
                Some(pn_announce_app_data(true, 0, 256)),
            )
            .await;
        let started =
            started_runtime_on_with("node-configured-pn-fetch", fake.listener.port, |config| {
                config.propagation_nodes = vec![fake.hex()];
            })
            .await;
        let runtime = started.runtime.clone();
        assert!(
            runtime.resolve_configured_propagation_nodes().await,
            "the configured node answers its path request"
        );

        let sink = CountingSink::default();
        fake.script.reply_with([rmpv::Value::Array(vec![])]);
        let report = tokio::time::timeout(FETCH_DEADLINE, runtime.fetch_propagated(&sink))
            .await
            .expect("the fetch must finish within FETCH_DEADLINE")
            .unwrap();
        assert_eq!(report.node, fake.hex());
        assert_eq!(report.listed, 0);

        stop(&runtime).await;
        fake.stop().await;
    }

    /// A message to a trusted peer nothing has a path to is held on the node named in
    /// `mesh.propagation_nodes`, which receives it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_to_a_pathless_peer_is_held_on_the_configured_propagation_node() {
        use crate::mesh::propagation::pn_announce_app_data;

        let mut node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        node.transport
            .set_destination_announce_app_data(&node.dest, Some(pn_announce_app_data(true, 0, 256)))
            .await;
        let hex = node.desc.address_hash.to_hex_string();
        let started = started_runtime_on_with("node-configured-pn-post", node.port, |config| {
            config.propagation_nodes = vec![hex.clone()];
        })
        .await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        wait_until("the configured node to be filed", || {
            runtime
                .propagation_nodes()
                .holds(&node.desc.address_hash, SystemTime::now())
        })
        .await;

        let peer = TransportIdentity::new_from_rand(OsRng);
        let desc = SingleInputDestination::new(peer, session_destination_name("away")).desc;
        let destination = desc.address_hash.to_hex_string();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: desc.identity.address_hash.to_hex_string(),
                name_hash: hex_lower(desc.name.as_name_hash_slice()),
                public_key: Some(desc.identity.to_hex_string()),
                display_name: Some("Away".to_string()),
                protocol_version: 1,
            },
            SystemTime::now(),
        );
        runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &destination,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();

        let message =
            OutboundPeer::new(PeerKind::Message, "held for later", None, None, None).unwrap();
        let outcome = runtime.send_peer(&destination, &message).await.unwrap();
        assert_eq!(outcome.via, PeerVia::StoreAndForward);
        node.next_received().await;

        assert!(slot.stop().await.unwrap());
        node.stop().await;
    }

    /// A row kept in `peers.json` from an earlier run, heard within `PEER_TTL`, is a
    /// known peer to the silent-LAN note of the node that loads it, which then has no
    /// note; one older than that is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_row_loaded_from_disk_within_the_ttl_keeps_the_silent_lan_note_away() {
        let relay = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        for (age, known) in [
            (PEER_TTL / 2, true),
            (PEER_TTL + Duration::from_secs(60), false),
        ] {
            let tmp = TempDir::new("node-silent-lan-persisted-peers");
            let now = SystemTime::now();
            let path = crate::mesh::mesh_cache_dir(&mesh_paths(&tmp).cache_dir).join("peers.json");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let earlier = PeerTable::load(path, now).unwrap();
            let peer = TransportIdentity::new_from_rand(OsRng);
            let desc = SingleInputDestination::new(peer, session_destination_name("kept")).desc;
            earlier.observe(
                PeerSighting {
                    destination_hash: desc.address_hash.to_hex_string(),
                    identity_hash: desc.identity.address_hash.to_hex_string(),
                    name_hash: hex_lower(desc.name.as_name_hash_slice()),
                    public_key: Some(desc.identity.to_hex_string()),
                    display_name: None,
                    protocol_version: 1,
                },
                now - age,
            );
            earlier.persist_if_dirty().unwrap();

            let runtime = start_on(&tmp, relay.port).await;
            let now = SystemTime::now();
            let peers_known = knows_peers(
                runtime.peers().snapshot().iter().map(|peer| peer.last_seen),
                now,
            );
            assert_eq!(peers_known, known, "a row {age:?} old");
            assert_eq!(
                lan_silent_note(peers_known, false, true),
                (!known).then_some(LAN_SILENT_NOTE),
                "a row {age:?} old"
            );
            stop(&runtime).await;
        }
        relay.stop().await;
    }

    /// A farewell to a reachable peer, one without a path and one that already left:
    /// the reachable one gets it over its link, the pathless one has it held on the
    /// propagation node, the one that left is not counted, and the whole leave stays
    /// inside its budget.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_reaches_the_live_peer_holds_for_the_pathless_one_and_leaves_out_the_one_that_left()
     {
        use crate::mesh::message::{FAREWELL_BUDGET, FarewellOutcome};
        use crate::mesh::propagation::pn_announce_app_data;
        use crate::mesh::trust::TrustOptions;

        let mut node = PostingNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let relay = TransportRelay::start().await;
        let mut relay_heard = relay.announces().await;
        relay.dial(node.port).await;
        node.announce(&pn_announce_app_data(true, 0, 256)).await;
        TransportRelay::heard_from(&mut relay_heard, &node.desc.address_hash.to_hex_string()).await;
        let a = started_runtime_on("node-farewell-mixed-a", relay.port).await;
        let b = started_runtime_on("node-farewell-mixed-b", relay.port).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        status_round_trip(&slot_a, &slot_b).await;
        a.runtime.propagation_nodes().observe(
            PropagationNode {
                destination: node.desc,
                stamp_cost: 0,
                per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                propagation_enabled: true,
            },
            1,
            SystemTime::now(),
        );
        let offline_row = |label: &str| {
            let peer = TransportIdentity::new_from_rand(OsRng);
            let desc = SingleInputDestination::new(peer, session_destination_name(label)).desc;
            let destination = desc.address_hash.to_hex_string();
            a.runtime.peers().observe(
                PeerSighting {
                    destination_hash: destination.clone(),
                    identity_hash: desc.identity.address_hash.to_hex_string(),
                    name_hash: hex_lower(desc.name.as_name_hash_slice()),
                    public_key: Some(desc.identity.to_hex_string()),
                    display_name: None,
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            a.runtime
                .trust()
                .trust_destination(
                    slot_a.as_ref(),
                    &destination,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
            destination
        };
        offline_row("away");
        let gone = offline_row("gone");
        assert_eq!(
            a.runtime.peers().mark_left(
                &gone,
                FarewellTime::Arrived(SystemTime::now() + Duration::from_millis(1))
            ),
            LeftMark::Marked
        );

        let started = Instant::now();
        let outcome = a.runtime.send_farewell().await;
        let took = started.elapsed();

        assert_eq!(
            outcome,
            FarewellOutcome {
                audience: 2,
                delivered: 1,
                held: 1,
                skipped: 0,
                skip_reasons: Default::default(),
            }
        );
        assert!(
            took < FAREWELL_BUDGET + Duration::from_millis(500),
            "the farewell waited {took:?}"
        );
        tokio::time::timeout(Duration::from_secs(10), node.next_received())
            .await
            .expect("the propagation node receives the held farewell");

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
        node.stop().await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_configures_the_slot_limits_from_the_node_config() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-install-limits")
        .rnsd_port(addr.port())
        .adjust(|config| config.peer_max_messages_per_hour = 3)
        .start()
        .await;
    assert_eq!(runtime.peer_limits().messages_per_hour, 3);
    let slot = Arc::new(MeshSlot::default());
    assert_eq!(slot.limits().config(), PeerLimitConfig::default());

    slot.install(runtime).unwrap();

    assert_eq!(slot.limits().config().messages_per_hour, 3);
    assert_eq!(
        slot.limits().config(),
        PeerLimitConfig {
            messages_per_hour: 3,
            ..PeerLimitConfig::default()
        }
    );
    assert!(slot.stop().await.unwrap());
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_tolerates_corrupt_peer_table_left_by_previous_run() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeAttempt {
        tmp,
        session: _session,
        result,
    } = TestNode::new("node-corrupt-peers")
        .rnsd_port(addr.port())
        .prepare(|paths| {
            let peers_dir = mesh_cache_dir(&paths.cache_dir);
            std::fs::create_dir_all(&peers_dir).unwrap();
            std::fs::write(peers_dir.join("peers.json"), b"").unwrap();
        })
        .try_start()
        .await;
    let peers_dir = mesh_cache_dir(&mesh_paths(&tmp).cache_dir);

    let runtime = result.expect("a corrupt peer table must not keep the node from starting");

    assert!(runtime.peers().snapshot().is_empty());
    assert!(peers_dir.join("peers.json.corrupt").exists());
    runtime.shutdown().await.unwrap();
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_tears_down_the_relay_socket_and_releases_the_lock() {
    let (addr, relay_handle, relay_closed) = loopback_relay().await;
    let metrics = tokio::runtime::Handle::current().metrics();
    let baseline = metrics.num_alive_tasks();
    let TestNodeHandle {
        tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-teardown")
        .rnsd_port(addr.port())
        .start()
        .await;
    let cache_dir = mesh_paths(&tmp).cache_dir;
    let instance_id = runtime.instance_id().await;
    assert!(
        InstanceLock::acquire(&cache_dir, &instance_id).is_err(),
        "the running node must hold its instance lock"
    );
    assert_eq!(relay_closed.load(Ordering::SeqCst), 0);
    assert!(metrics.num_alive_tasks() > baseline);
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime).unwrap();

    assert!(slot.stop().await.unwrap());

    let _reacquired = InstanceLock::acquire(&cache_dir, &instance_id)
        .expect("stop must release the instance lock");
    wait_until("the relay to see its stream closed", || {
        relay_closed.load(Ordering::SeqCst) == 1
    })
    .await;
    wait_until("the node's tasks to exit", || {
        metrics.num_alive_tasks() == baseline
    })
    .await;
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_node_holds_the_identity_lock_and_stop_releases_it() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let TestNodeHandle {
        tmp,
        session: _session,
        runtime,
        ..
    } = TestNode::new("node-identity-lock")
        .rnsd_port(addr.port())
        .start()
        .await;
    let identity_path = mesh_paths(&tmp).identity_path;
    let before = std::fs::read(&identity_path).unwrap();
    assert!(
        IdentityLock::exclusive(&identity_path).is_err(),
        "the running node must hold the identity lock"
    );
    let err =
        match identity::rotate_identity(&identity_path, &runtime.fingerprint, SystemTime::now()) {
            Ok(_) => panic!("rotating under a running node must fail"),
            Err(err) => err.to_string(),
        };
    assert!(err.contains(".mesh off"), "{err}");
    assert_eq!(std::fs::read(&identity_path).unwrap(), before);
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime).unwrap();

    assert!(slot.stop().await.unwrap());

    let _rotation =
        IdentityLock::exclusive(&identity_path).expect("stop must release the identity lock");
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_nodes_on_one_config_dir_both_start_and_rotation_is_refused_until_both_stop() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let tmp = TempDir::new("node-shared-identity-lock");
    let identity_path = mesh_paths(&tmp).identity_path;
    let mut first_session = Session::default();
    let mut second_session = Session::default();
    let first = TestNode::untagged()
        .rnsd_port(addr.port())
        .start_in(&tmp, &mut first_session)
        .await
        .unwrap();
    let second = TestNode::untagged()
        .rnsd_port(addr.port())
        .start_in(&tmp, &mut second_session)
        .await
        .expect("a second session on the same config dir must start alongside the first");
    assert_eq!(first.fingerprint, second.fingerprint);
    assert!(IdentityLock::exclusive(&identity_path).is_err());

    first.shutdown().await.unwrap();

    assert!(
        IdentityLock::exclusive(&identity_path).is_err(),
        "one node still running keeps rotation refused"
    );

    second.shutdown().await.unwrap();

    let _rotation = IdentityLock::exclusive(&identity_path)
        .expect("rotation is possible once every node has stopped");
    relay_handle.abort();
}

#[cfg(unix)]
mod self_trust_tests {
    use super::*;
    use crate::mesh::card::{StatusCard, StatusError};
    use crate::mesh::test_support::wait_for_peer;
    use crate::mesh::trust::{IdentityStanding, SELF_TRUST_LABEL};
    use std::fs;

    async fn start_under(tmp: &TempDir, port: u16) -> Arc<MeshRuntime> {
        TestNode::untagged()
            .rnsd_port(port)
            .start_in(tmp, &mut Session::default())
            .await
            .unwrap()
    }

    fn installed(runtime: &Arc<MeshRuntime>) -> Arc<MeshSlot> {
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        slot
    }

    async fn status_of(
        asker: &MeshRuntime,
        answerer: &MeshRuntime,
    ) -> Result<StatusCard, StatusError> {
        let desc = asker
            .resolve_destination(&answerer.current_destination_hash())
            .await
            .expect("the answerer's destination resolves from its announce");
        asker.request_status(Route::unasked(desc)).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_sessions_on_a_fresh_config_dir_answer_each_other_with_no_trust_command() {
        let relay = TransportRelay::start().await;
        let tmp = TempDir::new("node-self-trust-fresh");
        let a = start_under(&tmp, relay.port).await;
        let b = start_under(&tmp, relay.port).await;
        let (slot_a, slot_b) = (installed(&a), installed(&b));
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert!(!a.self_trust_seeded_on_upgrade());
        assert!(!b.self_trust_seeded_on_upgrade());
        wait_for_peer(&a, &b.current_destination_hash()).await;
        wait_for_peer(&b, &a.current_destination_hash()).await;

        status_of(&a, &b).await.expect("b answers a");
        status_of(&b, &a).await.expect("a answers b");

        let text = fs::read_to_string(a.trust().path()).unwrap();
        assert!(
            text.contains(&format!("label: {SELF_TRUST_LABEL}\n")),
            "{text}"
        );
        assert!(text.contains("\nself_trust_seeded: true\n"), "{text}");
        let own: Vec<_> = a
            .trust()
            .records()
            .into_iter()
            .filter(|record| record.hash == a.fingerprint())
            .collect();
        assert_eq!(own.len(), 1, "{own:?}");
        assert!(own[0].all_destinations);
        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_one_own_instance_refuses_it_while_the_other_is_served() {
        let relay = TransportRelay::start().await;
        let tmp = TempDir::new("node-self-trust-block");
        let a = start_under(&tmp, relay.port).await;
        let b = start_under(&tmp, relay.port).await;
        let (slot_a, slot_b) = (installed(&a), installed(&b));
        wait_for_peer(&a, &b.current_destination_hash()).await;
        wait_for_peer(&b, &a.current_destination_hash()).await;

        b.trust()
            .deny_destination(
                slot_b.as_ref(),
                &a.current_destination_hash(),
                None,
                SystemTime::now(),
                false,
            )
            .unwrap();

        let refused = status_of(&a, &b).await;
        assert!(
            matches!(&refused, Err(StatusError::Declined(d)) if d.kind() == DeclineKind::Refused),
            "{refused:?}"
        );
        status_of(&b, &a)
            .await
            .expect("the instance that is not blocked is still served");
        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_existing_key_is_seeded_on_the_first_start_only() {
        let (addr, relay_handle, _) = loopback_relay().await;
        let tmp = TempDir::new("node-self-trust-upgrade");
        let identity = identity::load_or_mint_identity(&mesh_paths(&tmp).identity_path)
            .map(|key| identity::fingerprint(&key))
            .unwrap();

        let first = start_under(&tmp, addr.port()).await;
        assert!(first.self_trust_seeded_on_upgrade());
        assert_eq!(
            first.trust().identity_standing(&identity),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
        first.shutdown().await.unwrap();

        let second = start_under(&tmp, addr.port()).await;
        assert!(!second.self_trust_seeded_on_upgrade());
        second.shutdown().await.unwrap();
        relay_handle.abort();
    }
}

#[cfg(unix)]
mod own_session_rows_tests {
    use super::*;

    async fn start_as(name: &str, tmp: &TempDir, port: u16) -> Arc<MeshRuntime> {
        let mut session = Session::default();
        session.set_name(name.to_string());
        TestNode::untagged()
            .rnsd_port(port)
            .options(NodeOptions {
                agent: Some("coder".to_string()),
                ..NodeOptions::default()
            })
            .start_in(tmp, &mut session)
            .await
            .unwrap()
    }

    /// Two sessions on one cache dir each file their row at start, each sees the
    /// other's session by its destination, a re-key moves the row to the fork's id
    /// and destination and keeps the original's as a tombstone, and a stop turns only
    /// the stopped node's row into one. A tombstone's name still resolves to it,
    /// unless a running session goes by the same name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_files_the_row_rekey_moves_it_and_stop_keeps_it_as_gone() {
        let (addr, relay_handle, _) = loopback_relay().await;
        let tmp = TempDir::new("node-own-session-rows");
        let a = start_as("a", &tmp, addr.port()).await;
        let temp = start_as("temp", &tmp, addr.port()).await;
        let temp_slot = Arc::new(MeshSlot::default());
        temp_slot.install(temp.clone()).unwrap();
        let (a_dest, temp_dest) = (
            a.current_destination_hash(),
            temp.current_destination_hash(),
        );
        let original_id = temp.current_instance_id();

        let rows = instances::live(&a.cache_dir);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[&temp_dest].session, "temp");
        assert_eq!(rows[&temp_dest].agent.as_deref(), Some("coder"));
        assert_eq!(
            rows[&temp_dest].process,
            crate::utils::process::ProcessStamp::current()
        );
        assert_eq!(
            a.own_sessions().get(&temp_dest).map(String::as_str),
            Some("temp")
        );
        assert_eq!(
            temp.own_sessions().get(&a_dest).map(String::as_str),
            Some("a")
        );

        temp_slot
            .rekey(ForkRekey {
                original_instance_id: Some(original_id.clone()),
                fork_instance_id: fresh_instance_id(),
            })
            .await
            .unwrap();
        let fork_dest = temp.current_destination_hash();
        assert_ne!(fork_dest, temp_dest);
        let rows = a.own_sessions();
        assert!(!rows.contains_key(&temp_dest), "{rows:?}");
        assert_eq!(rows.get(&fork_dest).map(String::as_str), Some("temp"));
        assert_eq!(
            a.registered_sessions().gone[&temp_dest].session,
            "temp",
            "the original instance is kept as gone"
        );
        assert_eq!(
            instances::sessions_by_instance(&a.cache_dir).get(&original_id),
            Some(&InstanceSession::Gone("temp".to_string()))
        );
        let session_names = |runtime: &MeshRuntime| -> Vec<String> {
            let mut names: Vec<String> = runtime
                .address_names()
                .into_iter()
                .filter(|name| matches!(name.target, NameTarget::Session { .. }))
                .map(|name| name.name)
                .collect();
            names.sort_unstable();
            names
        };
        assert_eq!(session_names(&a), ["a", "temp"]);
        assert!(
            a.address_names()
                .iter()
                .any(|name| name.name == "temp"
                    && name.target.destination() == Some(fork_dest.as_str())),
            "the running session wins the name its tombstone shares"
        );
        temp_slot.rename_session("temp-fork");
        assert_eq!(
            a.own_sessions().get(&fork_dest).map(String::as_str),
            Some("temp-fork")
        );
        assert_eq!(session_names(&a), ["a", "temp", "temp-fork"]);

        assert!(temp_slot.stop().await.unwrap());
        let rows = a.own_sessions();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows.get(&a_dest).map(String::as_str), Some("a"));
        let gone = a.registered_sessions().gone;
        assert_eq!(gone[&fork_dest].session, "temp-fork", "{gone:?}");
        assert_eq!(gone[&temp_dest].session, "temp", "{gone:?}");
        assert_eq!(
            session_names(&a),
            ["a", "temp", "temp-fork"],
            "a gone session the registry keeps is still a name"
        );

        let (peer, peer_dest) = ("ab".repeat(16), "cd".repeat(16));
        a.trust()
            .set_session_alias(&peer, &peer_dest, Some("Temp-Fork"), &["a"])
            .unwrap();
        let spelled: Vec<String> = a
            .address_names()
            .into_iter()
            .filter(|name| name.name.eq_ignore_ascii_case("temp-fork"))
            .filter_map(|name| name.target.destination().map(str::to_string))
            .collect();
        assert_eq!(
            spelled,
            [peer_dest],
            "a live name another session goes by outranks a tombstone's"
        );
        assert_eq!(session_names(&a), ["a", "temp"]);

        a.shutdown().await.unwrap();
        assert!(instances::live(&tmp.path.join("cache")).is_empty());
        relay_handle.abort();
    }

    /// The instance registry names sessions; it grants nothing. A row of an untrusted
    /// identity stays refused while the registry lists its destination as running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_registry_entry_does_not_make_an_untrusted_row_trusted() {
        let started = started_runtime("node-registry-is-not-trust").await;
        let runtime = &started.runtime;
        let sighting =
            crate::mesh::test_support::derived_sighting("node-registry-is-not-trust-peer", None);
        let (destination, identity) = (
            sighting.destination_hash.clone(),
            sighting.identity_hash.clone(),
        );
        runtime.peers().observe(sighting, SystemTime::now());
        instances::register(
            &runtime.cache_dir,
            &fresh_instance_id(),
            instances::InstanceRow::started_now(destination.clone(), "elsewhere".to_string(), None),
        );

        assert!(
            runtime
                .registered_sessions()
                .running
                .contains_key(&destination),
            "the registry lists the destination as running"
        );
        assert_ne!(
            runtime.trust().authorize(&identity, &destination).decision,
            Decision::Allow
        );
        let row = runtime.peers().get(&destination).expect("the row is filed");
        assert!(runtime.trusted_contact(&destination, &row).is_err());
        assert!(matches!(
            runtime.contact(&destination, AskPolicy::HumanTyped).await,
            Err(ContactRefusal::NotTrusted)
        ));
        runtime.shutdown().await.unwrap();
    }

    /// A model may ask the network for an unheard session of yours only while the
    /// registry lists it as running: a gone one's tombstone and an unlisted destination
    /// are refused as before, and a typed contact is decided as it always was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_model_asks_for_an_unheard_own_session_only_while_it_runs() {
        use crate::mesh::AskRefusal;

        let started = started_runtime("node-ask-own-running-session").await;
        let runtime = &started.runtime;
        let [running, gone, unlisted] = [0x41, 0x42, 0x43].map(|byte| hex_lower(&[byte; 16]));
        instances::register(
            &runtime.cache_dir,
            &fresh_instance_id(),
            instances::InstanceRow::started_now(running.clone(), "desk".to_string(), None),
        );
        instances::register(
            &runtime.cache_dir,
            &fresh_instance_id(),
            instances::InstanceRow {
                gone_at: Some(SystemTime::now()),
                ..instances::InstanceRow::started_now(gone.clone(), "old".to_string(), None)
            },
        );

        assert_eq!(runtime.ask_refusal(AskPolicy::ModelCalled, &running), None);
        for refused in [&gone, &unlisted] {
            assert_eq!(
                runtime.ask_refusal(AskPolicy::ModelCalled, refused),
                Some(AskRefusal::NoGrant),
                "{refused}"
            );
            assert!(matches!(
                runtime.contact(refused, AskPolicy::ModelCalled).await,
                Err(ContactRefusal::NotTrusted)
            ));
            assert!(runtime.peers().get(refused).is_none());
        }
        for destination in [&running, &gone, &unlisted] {
            assert_eq!(
                runtime.ask_refusal(AskPolicy::HumanTyped, destination),
                AskPolicy::HumanTyped.ask_refusal(&runtime.trust(), destination)
            );
        }
        runtime.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
mod name_addressing_tests {
    use super::*;
    use crate::mesh::people::YOU;
    use crate::mesh::trust::IdentityStanding;

    /// A silence is worded for a line that reaches the model outside a fence, so it
    /// names the session by your own names or its hashes: the user and session names
    /// the peer advertised, which the REPL's namer does show, never reach the sentence
    /// or its `next_action`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_answer_never_names_the_peer_by_the_names_it_advertised() {
        let started = started_runtime("node-no-answer-advertised").await;
        let runtime = started.runtime.clone();
        let identity = hex_lower(&[0x31; 16]);
        let origin = [3u8; NAME_HASH_LEN];
        let destination =
            destination_address(&origin, &parse_hash(&identity).unwrap()).to_hex_string();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: identity.clone(),
                name_hash: hex_lower(&origin),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        let advertised = ["Zephyrine", "quasar-desk"];
        assert!(
            runtime
                .trust()
                .record_advertised(
                    &identity,
                    &destination,
                    Some(advertised[0]),
                    Some(advertised[1])
                )
                .unwrap()
        );
        let shown = runtime.who_at(&destination).to_string();
        assert_eq!(shown, format!("{} / {}", advertised[0], advertised[1]));

        let no_answer = runtime.decline(DeclineKind::Silent, &destination);
        for text in [no_answer.to_string(), no_answer.next_action()] {
            for name in advertised {
                assert!(!text.contains(name), "{name} reached the silence: {text}");
            }
            assert!(text.contains(short(&destination)), "{text}");
        }

        runtime.shutdown().await.unwrap();
        started.relay_handle.abort();
    }

    /// With the mesh on, a slot names a session the way its running node does, here
    /// by the names the peer advertised; a message that names no session is unnamed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slot_names_a_session_as_its_running_node_does() {
        let started = started_runtime("node-slot-who-on").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let identity = hex_lower(&[0x32; 16]);
        let origin = [4u8; NAME_HASH_LEN];
        let destination =
            destination_address(&origin, &parse_hash(&identity).unwrap()).to_hex_string();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: identity.clone(),
                name_hash: hex_lower(&origin),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        assert!(
            runtime
                .trust()
                .record_advertised(&identity, &destination, Some("Ada"), Some("lab-desk"))
                .unwrap()
        );

        let named = slot.who(&identity, &destination);

        assert_eq!(named, runtime.who(&identity, &destination).to_string());
        assert_eq!(named, "Ada / lab-desk");
        assert_eq!(slot.who(&identity, ""), "");
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// With the mesh off, a slot falls back to the short hashes of the identity and
    /// the session; a message that names no session is unnamed.
    #[test]
    fn a_slot_with_the_mesh_off_names_a_session_by_its_short_hashes() {
        let slot = MeshSlot::default();
        let identity = hex_lower(&[0x33; 16]);
        let destination = hex_lower(&[0x34; 16]);

        let named = slot.who(&identity, &destination);

        assert_eq!(
            named,
            Namer::default()
                .who(Some(&identity), &destination)
                .to_string()
        );
        assert_eq!(
            named,
            format!("{} / {}", short(&identity), short(&destination))
        );
        assert_eq!(slot.who(&identity, ""), "");
    }

    /// Your named sessions come first in destination order, then `you`, then each
    /// user's and session's name; a user carries every session the peer table proves
    /// is theirs and every one the trust list bound to them, even once its row aged
    /// out, never a row whose identity column does not derive its destination, and an
    /// unnamed session names nothing. Naming a user grants nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn address_names_lists_sessions_then_users_with_their_proven_sessions() {
        let started = started_runtime("node-address-names").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let now = SystemTime::now();
        let (temp, blank) = (hex_lower(&[0x10; 16]), hex_lower(&[0x11; 16]));
        for (id, destination, session) in [("temp-id", &temp, "temp"), ("blank-id", &blank, "  ")] {
            instances::register(
                &runtime.cache_dir,
                id,
                InstanceRow::started_now(destination.clone(), session.to_string(), None),
            );
        }
        let identities: Vec<String> = [0x21, 0x22, 0x23]
            .iter()
            .map(|byte| hex_lower(&[*byte; 16]))
            .collect();
        let mut heard = Vec::new();
        for (identity, origin) in [
            (&identities[1], 1u8),
            (&identities[2], 2),
            (&identities[2], 3),
        ] {
            let origin = [origin; NAME_HASH_LEN];
            let instance =
                destination_address(&origin, &parse_hash(identity).unwrap()).to_hex_string();
            runtime.peers().observe(
                PeerSighting {
                    destination_hash: instance.clone(),
                    identity_hash: identity.clone(),
                    name_hash: hex_lower(&origin),
                    public_key: None,
                    display_name: None,
                    protocol_version: MESH_PROTOCOL_VERSION,
                },
                now,
            );
            heard.push(instance);
        }
        let forged = hex_lower(&[0x44; 16]);
        runtime.peers().observe(
            PeerSighting {
                destination_hash: forged.clone(),
                identity_hash: identities[1].clone(),
                name_hash: hex_lower(&[9; NAME_HASH_LEN]),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            now,
        );
        let trust = runtime.trust();
        // A trusted session of the first user whose row has since aged out.
        let quiet_origin = [7u8; NAME_HASH_LEN];
        let quiet = destination_address(&quiet_origin, &parse_hash(&identities[0]).unwrap())
            .to_hex_string();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: quiet.clone(),
                identity_hash: identities[0].clone(),
                name_hash: hex_lower(&quiet_origin),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            now - PEER_TTL - Duration::from_secs(60),
        );
        trust
            .trust_destination(slot.as_ref(), &quiet, TrustOptions::default(), now)
            .unwrap();
        assert_eq!(runtime.peers().sweep(now), vec![quiet.clone()]);
        for (identity, name) in identities
            .iter()
            .zip(["none-heard", "one-heard", "two-heard"])
        {
            trust.set_person_alias(identity, Some(name), &[]).unwrap();
        }
        trust
            .set_session_alias(&identities[1], &heard[0], Some("laptop"), &[])
            .unwrap();
        assert_eq!(
            trust.identity_standing(&identities[1]),
            IdentityStanding::Unknown,
            "a name grants nothing"
        );

        let names = runtime.address_names();
        let temp_at = names.iter().position(|name| name.name == "temp").unwrap();
        let first_user = names
            .iter()
            .position(|name| !matches!(name.target, NameTarget::Session { .. }))
            .unwrap();
        assert!(temp_at < first_user, "sessions come first: {names:?}");
        assert_eq!(names[first_user].name, YOU, "{names:?}");
        assert_eq!(
            names[temp_at].target,
            NameTarget::Session {
                destination: temp.clone(),
                identity: runtime.fingerprint.clone(),
            }
        );
        assert!(
            !names.iter().any(|name| name.name.trim().is_empty()),
            "{names:?}"
        );
        let sessions_of = |user: &str| match &names
            .iter()
            .find(|name| name.name == user)
            .unwrap_or_else(|| panic!("{user} is missing: {names:?}"))
            .target
        {
            NameTarget::User { sessions, .. } => sessions.clone(),
            other => panic!("{user} is {other:?}"),
        };
        assert_eq!(
            sessions_of("none-heard"),
            std::slice::from_ref(&quiet),
            "a trusted session counts once its row aged out, as `<user>/<session>` counts it"
        );
        assert_eq!(
            runtime.who_at(&quiet).to_string(),
            format!("none-heard / {}", short(&quiet)),
            "a quiet trusted session is named under the identity its record is bound to"
        );
        assert_eq!(
            sessions_of("one-heard"),
            [heard[0].clone()],
            "a row whose identity column does not derive its destination is not theirs"
        );
        let mut two = vec![heard[1].clone(), heard[2].clone()];
        two.sort_unstable();
        assert_eq!(sessions_of("two-heard"), two);
        let laptop = names.iter().find(|name| name.name == "laptop").unwrap();
        assert_eq!(
            laptop.target,
            NameTarget::UserSession {
                destination: heard[0].clone(),
                identity: identities[1].clone(),
            }
        );
        assert_eq!(runtime.who_at(&heard[0]).to_string(), "one-heard / laptop");
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// What the address list, the proven sessions and both namers make of one fixed
    /// registry, peer table and trust list, pinned whole so a change to how they read
    /// those sources cannot move a name, a target or the order they come in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn address_names_known_sessions_and_both_namers_on_a_static_registry() {
        let started = started_runtime("node-names-static-registry").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let now = SystemTime::now();
        let you = runtime.fingerprint.clone();
        let own = runtime.current_destination_hash();
        runtime.rename_session("main");
        let [desk, shared, twice, empty, blank, case, retired] =
            [0x10, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17].map(|byte| hex_lower(&[byte; 16]));
        let row = |destination: &str, session: &str| {
            InstanceRow::started_now(destination.to_string(), session.to_string(), None)
        };
        let tombstone = |destination: &str, session: &str, ago: u64| InstanceRow {
            gone_at: Some(now - Duration::from_secs(ago)),
            ..row(destination, session)
        };
        let cache_dir = &runtime.cache_dir;
        instances::register(cache_dir, "desk-id", row(&desk, "desk"));
        instances::register(cache_dir, "old-id", row(&shared, "old"));
        instances::unregister(cache_dir, "old-id");
        instances::register(cache_dir, "new-id", row(&shared, "new"));
        instances::register(cache_dir, "twice-1", tombstone(&twice, "second", 1));
        instances::register(cache_dir, "twice-2", tombstone(&twice, "first", 2));
        instances::register(cache_dir, "empty-id", row(&empty, ""));
        instances::register(cache_dir, "blank-id", tombstone(&blank, "  ", 1));
        instances::register(cache_dir, "case-id", tombstone(&case, "Laptop", 1));
        instances::register(cache_dir, "retired-id", tombstone(&retired, "retired", 1));

        let [alice, bob, carol] = [0x21, 0x22, 0x23].map(|byte| hex_lower(&[byte; 16]));
        let derived = |identity: &str, origin: [u8; NAME_HASH_LEN]| {
            destination_address(&origin, &parse_hash(identity).unwrap()).to_hex_string()
        };
        let sighting =
            |destination: &str, identity: &str, origin: [u8; NAME_HASH_LEN]| PeerSighting {
                destination_hash: destination.to_string(),
                identity_hash: identity.to_string(),
                name_hash: hex_lower(&origin),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            };
        let heard = derived(&alice, [1; NAME_HASH_LEN]);
        runtime
            .peers()
            .observe(sighting(&heard, &alice, [1; NAME_HASH_LEN]), now);
        let forged = hex_lower(&[0x44; 16]);
        runtime
            .peers()
            .observe(sighting(&forged, &bob, [9; NAME_HASH_LEN]), now);
        let quiet = derived(&carol, [7; NAME_HASH_LEN]);
        runtime.peers().observe(
            sighting(&quiet, &carol, [7; NAME_HASH_LEN]),
            now - PEER_TTL - Duration::from_secs(60),
        );
        let trust = runtime.trust();
        trust
            .trust_destination(slot.as_ref(), &quiet, TrustOptions::default(), now)
            .unwrap();
        assert_eq!(runtime.peers().sweep(now), vec![quiet.clone()]);
        trust.set_person_alias(&alice, Some("alice"), &[]).unwrap();
        trust
            .set_session_alias(&alice, &heard, Some("laptop"), &[])
            .unwrap();
        trust.set_person_alias(&bob, Some("desk"), &[]).unwrap();
        trust
            .set_session_alias(&you, &own, Some("home"), &[])
            .unwrap();
        assert!(
            trust
                .record_advertised(&carol, &quiet, Some("carol-adv"), Some("carol-box"))
                .unwrap()
        );

        let session = |name: &str, destination: &str| AddressName {
            name: name.to_string(),
            target: NameTarget::Session {
                destination: destination.to_string(),
                identity: you.clone(),
            },
        };
        let user = |name: &str, identity: &str, sessions: &[&String]| AddressName {
            name: name.to_string(),
            target: NameTarget::User {
                identity: identity.to_string(),
                sessions: sessions.iter().map(|at| at.to_string()).collect(),
            },
        };
        let user_session = |name: &str, identity: &str, destination: &str| AddressName {
            name: name.to_string(),
            target: NameTarget::UserSession {
                destination: destination.to_string(),
                identity: identity.to_string(),
            },
        };
        let mut running = vec![(&own, "main"), (&desk, "desk"), (&shared, "new")];
        running.sort_unstable();
        let mut yours = vec![&own, &desk, &shared, &empty];
        yours.sort_unstable();
        let mut people = vec![
            ((&alice, None), user("alice", &alice, &[&heard])),
            (
                (&alice, Some(&heard)),
                user_session("laptop", &alice, &heard),
            ),
            ((&carol, None), user("carol-adv", &carol, &[&quiet])),
            (
                (&carol, Some(&quiet)),
                user_session("carol-box", &carol, &quiet),
            ),
            ((&you, Some(&own)), session("home", &own)),
        ];
        people.sort_unstable_by_key(|(key, _)| *key);
        let mut expected: Vec<AddressName> = running
            .into_iter()
            .map(|(destination, name)| session(name, destination))
            .collect();
        expected.push(user(YOU, &you, &yours));
        expected.extend(people.into_iter().map(|(_, name)| name));
        expected.push(session("second", &twice));
        expected.push(session("retired", &retired));
        assert_eq!(runtime.address_names(), expected);

        let mut known = vec![
            (you.clone(), own.clone()),
            (you.clone(), desk.clone()),
            (you.clone(), shared.clone()),
            (you.clone(), empty.clone()),
            (alice.clone(), heard.clone()),
            (carol.clone(), quiet.clone()),
        ];
        known.sort_unstable();
        assert_eq!(runtime.known_sessions(), known);

        let asked = [
            (&you, &own),
            (&you, &desk),
            (&you, &shared),
            (&you, &twice),
            (&you, &empty),
            (&you, &blank),
            (&you, &case),
            (&you, &retired),
            (&alice, &heard),
            (&bob, &forged),
            (&carol, &quiet),
        ];
        let named = |namer: Namer| -> Vec<(String, String)> {
            assert_eq!(namer.own_label(&own).as_deref(), Some("home"));
            asked
                .iter()
                .map(|(identity, destination)| {
                    (
                        namer.who(Some(identity), destination).to_string(),
                        namer.who(None, destination).to_string(),
                    )
                })
                .collect()
        };
        let both = |who: String| (who.clone(), who);
        let unnamed = |destination: &str| format!("unnamed / {}", short(destination));
        let expected_namer = |quiet_who: String| {
            vec![
                both("you / home".to_string()),
                both("you / desk".to_string()),
                both("you / new".to_string()),
                both("you / second".to_string()),
                both(format!("you / {}", short(&empty))),
                both(format!("you / {}", short(&blank))),
                both("you / Laptop".to_string()),
                both("you / retired".to_string()),
                ("alice / laptop".to_string(), unnamed(&heard)),
                (
                    format!("{} / {}", short(&bob), short(&forged)),
                    unnamed(&forged),
                ),
                (quiet_who, unnamed(&quiet)),
            ]
        };
        assert_eq!(
            named(runtime.namer()),
            expected_namer("carol-adv / carol-box".to_string())
        );
        assert_eq!(
            named(runtime.owner_namer()),
            expected_namer(format!("{} / {}", short(&carol), short(&quiet)))
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// A person name that reads as one of your running sessions' names, whether your
    /// own alias or one the peer advertised, is left out of both namers and of the
    /// address list, so the name only ever means your session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_namers_hide_a_person_name_that_reads_as_a_running_session_name() {
        let started = started_runtime("node-names-hide-running").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let now = SystemTime::now();
        runtime.rename_session("main");
        let [build, review] = [0x10, 0x11].map(|byte| hex_lower(&[byte; 16]));
        let cache_dir = &runtime.cache_dir;
        for (id, destination, session) in [
            ("build-id", &build, "build"),
            ("review-id", &review, "Review"),
        ] {
            let row = InstanceRow::started_now(destination.to_string(), session.to_string(), None);
            instances::register(cache_dir, id, row);
        }

        let [a, b, c] = [0x31, 0x32, 0x33].map(|byte| hex_lower(&[byte; 16]));
        let derived = |identity: &str, origin: [u8; NAME_HASH_LEN]| {
            destination_address(&origin, &parse_hash(identity).unwrap()).to_hex_string()
        };
        let sighting =
            |destination: &str, identity: &str, origin: [u8; NAME_HASH_LEN]| PeerSighting {
                destination_hash: destination.to_string(),
                identity_hash: identity.to_string(),
                name_hash: hex_lower(&origin),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            };
        let [a_dest, b_dest, c_dest] = [(&a, 1), (&b, 2), (&c, 3)].map(|(identity, byte)| {
            let destination = derived(identity, [byte; NAME_HASH_LEN]);
            runtime
                .peers()
                .observe(sighting(&destination, identity, [byte; NAME_HASH_LEN]), now);
            destination
        });
        let trust = runtime.trust();
        trust.set_person_alias(&a, Some("build"), &[]).unwrap();
        trust
            .trust_destination(slot.as_ref(), &b_dest, TrustOptions::default(), now)
            .unwrap();
        assert!(
            trust
                .record_advertised(&b, &b_dest, Some("review"), Some("b-box"))
                .unwrap()
        );
        trust.set_person_alias(&c, Some("carol"), &[]).unwrap();

        let hashes = |identity: &str, destination: &str| {
            format!("{} / {}", short(identity), short(destination))
        };
        for namer in [runtime.namer(), runtime.owner_namer()] {
            assert_eq!(
                namer.who(Some(&a), &a_dest).to_string(),
                hashes(&a, &a_dest)
            );
            assert_eq!(
                namer.who(Some(&c), &c_dest).to_string(),
                format!("carol / {}", short(&c_dest))
            );
        }
        assert_eq!(
            runtime.namer().who(Some(&b), &b_dest).to_string(),
            format!("{} / b-box", short(&b))
        );
        assert_eq!(
            runtime.owner_namer().who(Some(&b), &b_dest).to_string(),
            hashes(&b, &b_dest)
        );

        let names = runtime.address_names();
        let you = runtime.fingerprint.clone();
        let identity_of = |target: &NameTarget| match target {
            NameTarget::Session { identity, .. }
            | NameTarget::User { identity, .. }
            | NameTarget::UserSession { identity, .. } => identity.clone(),
        };
        let build_not_yours = |name: &AddressName| {
            name.name == "build"
                && !matches!(&name.target, NameTarget::Session { identity, .. } if *identity == you)
        };
        let review_of_b = |name: &AddressName| {
            name.name.eq_ignore_ascii_case("review") && identity_of(&name.target) == b
        };
        assert!(!names.iter().any(build_not_yours), "{names:?}");
        assert!(!names.iter().any(review_of_b), "{names:?}");
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// The running sessions, the ended ones, `you` and the namer behind the user
    /// names all come from one registry read, so they judge the same sessions alive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn address_names_reads_the_instance_registry_once() {
        let started = started_runtime("node-address-names-one-read").await;
        let runtime = started.runtime.clone();
        let desk = hex_lower(&[0x10; 16]);
        instances::register(
            &runtime.cache_dir,
            "desk-id",
            InstanceRow::started_now(desk.clone(), "desk".to_string(), None),
        );

        let before = instances::registry_reads();
        let names = runtime.address_names();
        assert_eq!(
            instances::registry_reads() - before,
            1,
            "address_names must read the registry exactly once: {names:?}"
        );
        assert!(names.iter().any(|name| name.name == "desk"), "{names:?}");
        runtime.shutdown().await.unwrap();
        started.relay_handle.abort();
    }
}

const REMEMBERED_PEER: &str = "0123456789abcdef0123456789abcdef";

/// The destination `REMEMBERED_PEER` sends from: the instance `inbound_record` names.
fn remembered_from() -> String {
    hex_lower(&PEER_INSTANCE)
}

mod own_grant_seed_tests {
    use super::*;
    #[cfg(unix)]
    use crate::mesh::trust::SELF_TRUST_LABEL;

    const OWN: &str = "00112233445566778899aabbccddeeff";

    #[test]
    fn a_seed_that_writes_reads_as_granted() {
        let tmp = TempDir::new("node-seed-own-grant");
        let trust = TrustStore::open(&tmp.path).unwrap();

        assert!(seed_own_grant(&trust, OWN, true));
    }

    /// The trust file turns unreadable after the store loaded it, so the seed's
    /// write is refused while the start has nothing left that can fail.
    #[test]
    fn a_seed_that_fails_is_a_warning_naming_the_trust_command() {
        install_log_collector();
        let tmp = TempDir::new("node-seed-own-grant-fails");
        let trust = TrustStore::open(&tmp.path).unwrap();
        std::fs::create_dir_all(trust.path().parent().unwrap()).unwrap();
        std::fs::write(trust.path(), "{not yaml").unwrap();

        assert!(!seed_own_grant(&trust, OWN, true));

        let remedy = format!(
            "make '{}' readable and writable again (fix or move it), then run `.mesh access trust user you`.",
            trust.path().display()
        );
        let warned = warn_snapshot();
        assert!(
            warned.iter().any(|line| {
                line.contains(&format!(
                    "your user ({}) could not be trusted for your other sessions",
                    short(OWN)
                )) && line.contains(&remedy)
                    && !line.contains(OWN)
            }),
            "{warned:#?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_start_writes_no_own_grant_and_no_marker() {
        let port = closed_port().await;
        let tmp = TempDir::new("node-refused-start-no-seed");
        let trust_path =
            crate::mesh::mesh_config_dir(&mesh_paths(&tmp).config_dir).join("trust.yaml");
        let mut session = Session::default();

        TestNode::untagged()
            .rnsd_port(port)
            .options(NodeOptions {
                connect_timeout: Duration::from_millis(300),
                ..NodeOptions::default()
            })
            .start_in(&tmp, &mut session)
            .await
            .err()
            .expect("a closed relay port must be refused");

        let written = std::fs::read_to_string(&trust_path).unwrap_or_default();
        assert!(!written.contains("self_trust_seeded"), "{written}");
        assert!(!written.contains(SELF_TRUST_LABEL), "{written}");
    }
}

fn peer_turns() -> Vec<EnvoyTurn> {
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
    ]
}

fn remembered_record(store: &EnvoySessions, thread: &str) -> PathBuf {
    store.dir().join(format!(
        "{}.yaml",
        session_key(REMEMBERED_PEER, &remembered_from(), thread).unwrap()
    ))
}

fn two_hours_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(2 * 3_600)
}

/// The record's thread comes off disk, so the late answer gates it like every
/// other path to the store: a thread that is not a wire id touches nothing, even
/// when a record was planted under it.
#[test]
fn a_late_answer_to_a_thread_that_is_not_a_wire_id_remembers_nothing() {
    let tmp = TempDir::new("node-late-answer-thread-gate");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "not a wire id!",
            peer_turns(),
            now,
        )
        .unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "not a wire id!".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    let turns = store
        .load(REMEMBERED_PEER, &remembered_from(), "not a wire id!", now)
        .unwrap()
        .expect("the planted record is left as it was")
        .turns;
    assert_eq!(turns, peer_turns());
}

/// A held answer the run wrote before a send that failed is the thread's last turn
/// already; the owner's retry of the same words adds no second copy.
#[test]
fn a_late_answer_sent_again_is_remembered_once() {
    let tmp = TempDir::new("node-late-answer-retry");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-9",
            peer_turns(),
            now,
        )
        .unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());
    let record = InboundRecord {
        peer_identity: REMEMBERED_PEER.to_string(),
        thread: "t-9".to_string(),
        ..inbound_record("a-1")
    };

    slot.remember_human_answer(&record, "the owner says yes", Closer::Owner);
    slot.remember_human_answer(&record, "the owner says yes", Closer::Owner);

    let turns = store
        .load(REMEMBERED_PEER, &remembered_from(), "t-9", now)
        .unwrap()
        .unwrap()
        .turns;
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().text, "the owner says yes");
}

/// The late answer keeps who gave it, so a later run is shown the owner's or their
/// model's words as theirs; the envoy's own last words are kept unmarked.
#[test]
fn a_late_answer_keeps_who_answered_it() {
    for (n, (by, kept)) in [
        (Closer::Owner, Some(AnsweredBy::Owner)),
        (Closer::Model, Some(AnsweredBy::Model)),
        (Closer::Envoy, None),
    ]
    .into_iter()
    .enumerate()
    {
        let tmp = TempDir::new(&format!("node-late-answer-closer-{n}"));
        let config = EnvoyMemoryConfig {
            enabled: true,
            ..EnvoyMemoryConfig::default()
        };
        let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
        let now = SystemTime::now();
        store
            .save(
                REMEMBERED_PEER,
                &remembered_from(),
                "t-9",
                peer_turns(),
                now,
            )
            .unwrap();
        let slot = MeshSlot::default();
        slot.set_envoy_memory_for_tests(store.clone());
        let record = InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-9".to_string(),
            ..inbound_record("a-1")
        };

        slot.remember_human_answer(&record, "the answer", by);

        let turns = store
            .load(REMEMBERED_PEER, &remembered_from(), "t-9", now)
            .unwrap()
            .unwrap()
            .turns;
        assert_eq!(
            turns.last().unwrap(),
            &EnvoyTurn {
                role: EnvoyRole::Assistant,
                text: "the answer".to_string(),
                answered_by: kept,
                correlation: Some("a-1".to_string()),
                interim: false,
            },
            "{by:?}"
        );
    }
}

/// An escalated question naming a thread the store did not hold ran in a new
/// session under its own id, so the owner's late answer joins that session, and
/// nothing is written under the thread the question named.
#[test]
fn a_late_answer_in_a_fresh_session_lands_under_the_question_id() {
    let tmp = TempDir::new("node-late-answer-fresh-session");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "a-1",
            peer_turns(),
            now,
        )
        .unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-authored".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    let turns = store
        .load(REMEMBERED_PEER, &remembered_from(), "a-1", now)
        .unwrap()
        .expect("the session the run used holds the answer")
        .turns;
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().text, "the owner says yes");
    assert!(
        store
            .load(REMEMBERED_PEER, &remembered_from(), "t-authored", now)
            .unwrap()
            .is_none(),
        "nothing is kept under the thread the question named"
    );
    assert!(!remembered_record(&store, "t-authored").exists());
}

/// The thread the question named became held after its run, as another message
/// in it opened that session meanwhile. The owner's answer still joins the session
/// the run used, under the question's id, and the newer one is left as it was.
#[test]
fn a_late_answer_stays_in_its_session_when_the_wire_thread_is_held_since() {
    let tmp = TempDir::new("node-late-answer-thread-held-since");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "a-1",
            peer_turns(),
            now,
        )
        .unwrap();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-later",
            peer_turns(),
            now,
        )
        .unwrap();
    let held_since = std::fs::read(remembered_record(&store, "t-later")).unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-later".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    let turns = store
        .load(REMEMBERED_PEER, &remembered_from(), "a-1", now)
        .unwrap()
        .expect("the session the run used holds the answer")
        .turns;
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().text, "the owner says yes");
    assert_eq!(
        std::fs::read(remembered_record(&store, "t-later")).unwrap(),
        held_since,
        "the thread held since is untouched"
    );
}

/// A record under the asked key that names another identity is the store's
/// refusal, not the late answer's to override: the file is left byte for byte.
#[test]
fn a_late_answer_never_writes_over_another_identitys_record() {
    let tmp = TempDir::new("node-late-answer-wrong-identity");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-9",
            peer_turns(),
            now,
        )
        .unwrap();
    let path = remembered_record(&store, "t-9");
    let other = "fedcba9876543210fedcba9876543210";
    let planted = std::fs::read_to_string(&path)
        .unwrap()
        .replace(REMEMBERED_PEER, other);
    std::fs::write(&path, &planted).unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-9".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    assert_eq!(std::fs::read_to_string(&path).unwrap(), planted);
    assert!(matches!(
        store.load(REMEMBERED_PEER, &remembered_from(), "t-9", now),
        Err(EnvoyMemoryError::WrongIdentity { .. })
    ));
}

/// A record that names the session its run wrote to is answered there, whatever
/// the wire thread holds by then: the thread that became held after the run is
/// left as it was.
#[test]
fn a_late_answer_lands_in_the_session_the_record_names() {
    let tmp = TempDir::new("node-late-answer-named-session");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "a-1",
            peer_turns(),
            now,
        )
        .unwrap();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-later",
            peer_turns(),
            now,
        )
        .unwrap();
    let held_since = std::fs::read(remembered_record(&store, "t-later")).unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-later".to_string(),
            session_thread: "a-1".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    let turns = store
        .load(REMEMBERED_PEER, &remembered_from(), "a-1", now)
        .unwrap()
        .expect("the session the record names holds the answer")
        .turns;
    assert_eq!(turns.len(), peer_turns().len() + 1, "{turns:?}");
    assert_eq!(turns.last().unwrap().text, "the owner says yes");
    assert_eq!(
        std::fs::read(remembered_record(&store, "t-later")).unwrap(),
        held_since,
        "the thread held since is untouched"
    );
}

/// The session the record names was deleted before the answer came, while the wire
/// thread became held: the answer is remembered nowhere, and never in the wire
/// thread, which belongs to another conversation.
#[test]
fn a_late_answer_whose_session_is_gone_is_remembered_nowhere() {
    let tmp = TempDir::new("node-late-answer-session-gone");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "a-1",
            peer_turns(),
            now,
        )
        .unwrap();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-later",
            peer_turns(),
            now,
        )
        .unwrap();
    store.delete(REMEMBERED_PEER, "a-1").unwrap();
    let held_since = std::fs::read(remembered_record(&store, "t-later")).unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-later".to_string(),
            session_thread: "a-1".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    assert!(
        store
            .load(REMEMBERED_PEER, &remembered_from(), "a-1", now)
            .unwrap()
            .is_none()
    );
    assert!(!remembered_record(&store, "a-1").exists());
    assert_eq!(
        std::fs::read(remembered_record(&store, "t-later")).unwrap(),
        held_since,
        "the wire thread is untouched"
    );
}

/// A record filed before it named its session, with an unreadable record under the
/// question's id: that record is still the session, so the append refuses it and
/// nothing is written to the wire thread.
#[test]
fn a_late_answer_over_an_unreadable_session_writes_nothing_to_the_wire_thread() {
    let tmp = TempDir::new("node-late-answer-unreadable-session");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    let now = SystemTime::now();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "a-1",
            peer_turns(),
            now,
        )
        .unwrap();
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "t-later",
            peer_turns(),
            now,
        )
        .unwrap();
    std::fs::write(remembered_record(&store, "a-1"), "turns: [unclosed").unwrap();
    let held_since = std::fs::read(remembered_record(&store, "t-later")).unwrap();
    let slot = MeshSlot::default();
    slot.set_envoy_memory_for_tests(store.clone());

    slot.remember_human_answer(
        &InboundRecord {
            peer_identity: REMEMBERED_PEER.to_string(),
            thread: "t-later".to_string(),
            ..inbound_record("a-1")
        },
        "the owner says yes",
        Closer::Owner,
    );

    assert!(
        store
            .load(REMEMBERED_PEER, &remembered_from(), "a-1", now)
            .is_err()
    );
    assert_eq!(
        std::fs::read(remembered_record(&store, "t-later")).unwrap(),
        held_since,
        "the wire thread is untouched"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_prunes_the_envoy_memory_it_opens() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let tmp = TempDir::new("node-envoy-memory-start");
    let paths = mesh_paths(&tmp);
    let config = MeshConfig {
        envoy_memory: EnvoyMemoryConfig {
            enabled: true,
            ttl_hours: 1,
            ..EnvoyMemoryConfig::default()
        },
        ..rnsd_config(addr.port())
    };
    let mut session = Session::default();
    let instance_id = session.ensure_mesh_instance_id().to_string();
    let planted =
        EnvoySessions::open(&paths.cache_dir, &instance_id, &config.envoy_memory).unwrap();
    planted
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "fresh",
            peer_turns(),
            SystemTime::now(),
        )
        .unwrap();
    planted
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "stale",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    assert!(
        remembered_record(&planted, "stale").exists(),
        "a save never evicts the thread it writes, so the stale one is planted"
    );

    let runtime = TestNode::untagged()
        .config(config)
        .start_in(&tmp, &mut session)
        .await
        .unwrap();

    let store = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    assert_eq!(store.dir(), planted.dir());
    assert!(
        !remembered_record(&planted, "stale").exists(),
        "the thread past its ttl went on load"
    );
    assert!(remembered_record(&planted, "fresh").exists());
    assert_eq!(store.stats().unwrap(), (1, 1));
    runtime.shutdown().await.unwrap();
    relay_handle.abort();
}

/// Plants an envoy memory store under `instance_id` last used a year ago.
fn plant_year_old_store(paths: &MeshPaths, instance_id: &str) -> EnvoySessions {
    let on = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let store = EnvoySessions::open(&paths.cache_dir, instance_id, &on).unwrap();
    let year_ago = SystemTime::now() - Duration::from_secs(365 * 86_400);
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "old",
            peer_turns(),
            year_ago,
        )
        .unwrap();
    store
}

/// With `prune_unused_after_days` set the join sweeps every store, memory on or
/// off: another instance's store unused for a year goes, the running one's stays
/// however old its stamp.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_sweeps_unused_envoy_stores_with_the_memory_off() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let tmp = TempDir::new("node-envoy-store-sweep");
    let paths = mesh_paths(&tmp);
    let config = MeshConfig {
        envoy_memory: EnvoyMemoryConfig {
            enabled: false,
            prune_unused_after_days: Some(30),
            ..EnvoyMemoryConfig::default()
        },
        ..rnsd_config(addr.port())
    };
    let mut session = Session::default();
    let instance_id = session.ensure_mesh_instance_id().to_string();
    let running = plant_year_old_store(&paths, &instance_id);
    let other = plant_year_old_store(&paths, "inst-other");

    let runtime = TestNode::untagged()
        .config(config)
        .start_in(&tmp, &mut session)
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while other.dir().exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!other.dir().exists(), "the unused store went at join");
    assert!(remembered_record(&running, "old").exists());
    runtime.shutdown().await.unwrap();
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_without_prune_unused_after_days_leaves_other_envoy_stores_alone() {
    let (addr, relay_handle, _) = loopback_relay().await;
    let tmp = TempDir::new("node-envoy-store-no-sweep");
    let paths = mesh_paths(&tmp);
    let config = rnsd_config(addr.port());
    assert_eq!(config.envoy_memory.prune_unused_after_days, None);
    let mut session = Session::default();
    let other = plant_year_old_store(&paths, "inst-other");

    let runtime = TestNode::untagged()
        .config(config)
        .start_in(&tmp, &mut session)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    runtime.shutdown().await.unwrap();
    relay_handle.abort();

    assert!(remembered_record(&other, "old").exists());
}

#[test]
fn an_unreadable_instance_registry_removes_no_envoy_store_that_tick() {
    let tmp = TempDir::new("node-envoy-store-sweep-bad-registry");
    let paths = mesh_paths(&tmp);
    let other = plant_year_old_store(&paths, &"ab".repeat(16));
    std::fs::write(
        mesh_cache_dir(&paths.cache_dir).join("instances.json"),
        "{not json",
    )
    .unwrap();

    let swept = prune_unused_envoy_stores(
        &paths.cache_dir,
        &EnvoyMemoryConfig::default(),
        30,
        SystemTime::now(),
        "cd".repeat(16),
        &|| false,
    );

    assert!(remembered_record(&other, "old").exists());
    assert!(!swept.registry_read);
    assert_eq!(swept.unused.unwrap().removed, 0);
}

/// A session that is starting holds its instance lock before it files its registry
/// row; its store is left until the lock is free.
#[test]
fn a_store_whose_instance_lock_is_held_survives_the_sweep_without_a_registry_row() {
    let tmp = TempDir::new("node-envoy-store-sweep-locked");
    let paths = mesh_paths(&tmp);
    let starting_id = "ab".repeat(16);
    let starting = plant_year_old_store(&paths, &starting_id);
    let held = InstanceLock::acquire(&paths.cache_dir, &starting_id).unwrap();
    let sweep = || {
        prune_unused_envoy_stores(
            &paths.cache_dir,
            &EnvoyMemoryConfig::default(),
            30,
            SystemTime::now(),
            "cd".repeat(16),
            &|| false,
        )
        .unused
        .unwrap()
    };

    assert_eq!(sweep(), UnusedStores::default());
    assert!(remembered_record(&starting, "old").exists());

    drop(held);
    assert_eq!(sweep().removed, 1);
    assert!(!starting.dir().exists());
}

/// The real sweep future under a paused clock: a store that crosses the days unused
/// after the join sweep goes on the next daily sweep, not before.
#[tokio::test(start_paused = true)]
async fn the_unused_store_sweep_removes_a_store_on_the_first_daily_sweep_after_it_crosses() {
    let tmp = TempDir::new("node-envoy-store-sweep-daily");
    let paths = mesh_paths(&tmp);
    let days = 30;
    let joined = SystemTime::now();
    let already = plant_year_old_store(&paths, &"ab".repeat(16));
    let crossing = EnvoySessions::open(
        &paths.cache_dir,
        &"ef".repeat(16),
        &EnvoyMemoryConfig {
            enabled: true,
            ..EnvoyMemoryConfig::default()
        },
    )
    .unwrap();
    crossing
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "old",
            peer_turns(),
            joined - Duration::from_secs(days * 86_400 - 3_600),
        )
        .unwrap();
    let started = tokio::time::Instant::now();
    let cancel = CancellationToken::new();
    let current_id = "cd".repeat(16);
    let sweep = tokio::spawn(sweep_unused_envoy_stores(
        paths.cache_dir.clone(),
        EnvoyMemoryConfig::default(),
        days,
        move || Some(current_id.clone()),
        move || joined + started.elapsed(),
        cancel.clone(),
    ));
    let gone = |store: &EnvoySessions| {
        let dir = store.dir().to_path_buf();
        async move {
            for _ in 0..500 {
                if !dir.exists() {
                    return true;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            false
        }
    };

    assert!(
        gone(&already).await,
        "the join sweep removes the year-old store"
    );
    assert!(remembered_record(&crossing, "old").exists());

    tokio::time::advance(Duration::from_secs(ENVOY_STORE_SWEEP_SECS - 1)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        remembered_record(&crossing, "old").exists(),
        "no sweep runs before the day is out"
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(gone(&crossing).await, "the daily sweep removes it");
    cancel.cancel();
    sweep.await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_with_envoy_memory_off_creates_no_store_directory() {
    let started = started_runtime_with("node-envoy-memory-off", |c| {
        c.envoy_memory.enabled = false;
    })
    .await;

    assert!(started.runtime.envoy_memory().is_none());
    assert!(
        !mesh_cache_dir(started.runtime.cache_dir())
            .join("envoy-sessions")
            .exists()
    );
    started.runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// The real sweep future under a paused clock: nothing goes on the immediate first
/// tick, then each heartbeat lets the expired escalations go with one idle line
/// each, in the shape their kind takes, and leaves the fresh ones filed.
#[tokio::test(start_paused = true)]
async fn the_pending_sweep_expires_a_question_and_an_access_request_with_one_idle_line_each() {
    let tmp = TempDir::new("node-pending-sweep");
    let slot = Arc::new(slot_with_inbound(&tmp));
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let store = slot.inbound_store().unwrap();
    let now = SystemTime::now();
    store.upsert(inbound_record("fresh"), now).unwrap();
    let then = now - Duration::from_secs(8 * 86_400);
    store
        .upsert(
            InboundRecord {
                received_at: Rfc3339::at(then),
                ..inbound_record("stale-q")
            },
            then,
        )
        .unwrap();
    store
        .upsert(
            InboundRecord {
                kind: InboundKind::Access,
                paths: vec!["src/x.rs".into()],
                question: String::new(),
                received_at: Rfc3339::at(then),
                ..inbound_record("stale-a")
            },
            then,
        )
        .unwrap();
    let cancel = CancellationToken::new();
    let sweep = tokio::spawn(sweep_pending(Arc::downgrade(&slot), cancel.clone()));
    let settle = || async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    };
    settle().await;
    assert!(
        idle.notes().is_empty(),
        "the immediate first tick is skipped"
    );
    assert!(store.get("stale-q").unwrap().is_some());

    tokio::time::advance(Duration::from_secs(HEARTBEAT_SECS)).await;
    settle().await;

    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let id8 = &hex_lower(&PEER_IDENTITY)[..8];
    {
        let pushed = idle.notes();
        assert_eq!(
            pushed
                .iter()
                .map(|note| note.text.plain())
                .collect::<Vec<_>>(),
            [
                format!("access request stale-a from {id8} / {dest8} expired"),
                format!("question stale-q from {id8} / {dest8} expired unanswered"),
            ]
        );
        for note in pushed.iter() {
            assert_eq!(note.source, Source::Message);
            assert_eq!(
                note.origin,
                NoticeOrigin::Peer(id8.to_string()),
                "the idle line is keyed on the identity, like every other"
            );
            assert!(note.model_note.is_none());
        }
    }
    let left: Vec<String> = store
        .list(now)
        .unwrap()
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(left, ["fresh"]);
    cancel.cancel();
    sweep.await.unwrap();
}

/// A filing made after a row expired leaves that row for the sweep, so the next
/// heartbeat announces it once, with the fresh question still filed.
#[tokio::test(start_paused = true)]
async fn the_pending_sweep_announces_an_expiry_that_a_later_filing_would_once_have_dropped() {
    let tmp = TempDir::new("node-pending-sweep-after-filing");
    let slot = Arc::new(slot_with_inbound(&tmp));
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let store = slot.inbound_store().unwrap();
    let now = SystemTime::now();
    let then = now - Duration::from_secs(8 * 86_400);
    store
        .upsert(
            InboundRecord {
                received_at: Rfc3339::at(then),
                ..inbound_record("stale-q")
            },
            then,
        )
        .unwrap();
    store.upsert(inbound_record("fresh"), now).unwrap();
    assert!(
        store.get("stale-q").unwrap().is_some(),
        "the fresh filing leaves the expired row for the sweep"
    );
    let cancel = CancellationToken::new();
    let sweep = tokio::spawn(sweep_pending(Arc::downgrade(&slot), cancel.clone()));
    let settle = || async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    };
    settle().await;

    tokio::time::advance(Duration::from_secs(HEARTBEAT_SECS)).await;
    settle().await;

    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let id8 = &hex_lower(&PEER_IDENTITY)[..8];
    assert_eq!(
        idle.texts(),
        [format!(
            "question stale-q from {id8} / {dest8} expired unanswered"
        )]
    );
    assert!(store.get("stale-q").unwrap().is_none());
    assert!(store.get("fresh").unwrap().is_some());
    cancel.cancel();
    sweep.await.unwrap();
}

/// A row past its TTL that no sweep has taken out yet is no question to answer or
/// dismiss: the verbs reach the node only after finding the row open, so both read
/// it as closed under them, with the typed race marker a `--all` loop tells apart
/// from a failure; the row stays for the sweep to announce.
#[tokio::test]
async fn open_question_reads_an_expired_row_as_already_closed() {
    let tmp = TempDir::new("slot-open-question-expired");
    let slot = slot_with_inbound(&tmp);
    let store = slot.inbound_store().unwrap();
    let then = SystemTime::now() - Duration::from_secs(8 * 86_400);
    let stale = InboundRecord {
        received_at: Rfc3339::at(then),
        ..inbound_record("stale-q")
    };
    store.upsert(stale.clone(), then).unwrap();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);

    for silent in [false, true] {
        let err = slot.dismiss_inbound("stale-q", silent).await.unwrap_err();
        assert!(err.downcast_ref::<AlreadyClosed>().is_some(), "{err}");
        assert_eq!(
            err.to_string(),
            "`stale-q` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open."
        );
    }
    let err = slot.answer_inbound("stale-q", "yes").await.unwrap_err();
    assert!(err.downcast_ref::<AlreadyClosed>().is_some(), "{err}");
    assert_eq!(err.to_string(), already_closed("stale-q").to_string());

    assert_eq!(store.get("stale-q").unwrap(), Some(stale));
    assert!(idle.notes().is_empty(), "nothing is announced here");
    assert!(slot.peer_inbox().drain().0.is_empty(), "nothing is filed");
}

/// The real sweep future under a paused clock: its first tick is the start's prune
/// and does nothing; every heartbeat after it prunes, so a thread that expires while
/// the node runs goes without a load or save to notice it. Once the store is swapped,
/// as a re-key does, the next tick prunes the new store and leaves the old one alone.
#[tokio::test(start_paused = true)]
async fn the_envoy_memory_sweep_prunes_on_each_tick() {
    let tmp = TempDir::new("node-envoy-memory-sweep");
    let config = EnvoyMemoryConfig {
        enabled: true,
        ttl_hours: 1,
        ..EnvoyMemoryConfig::default()
    };
    let store = Arc::new(EnvoySessions::open(&tmp.path, "inst", &config).unwrap());
    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "first",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    let cancel = CancellationToken::new();
    let bound = Arc::new(ArcSwapOption::new(Some(store.clone())));
    let sweep = tokio::spawn(sweep_envoy_memory(
        {
            let bound = bound.clone();
            move || bound.load_full()
        },
        cancel.clone(),
    ));
    let settle = || async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    };
    settle().await;
    assert!(
        remembered_record(&store, "first").exists(),
        "the immediate first tick is skipped"
    );

    tokio::time::advance(Duration::from_secs(HEARTBEAT_SECS)).await;
    settle().await;
    assert!(!remembered_record(&store, "first").exists());

    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "second",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    tokio::time::advance(Duration::from_secs(HEARTBEAT_SECS)).await;
    settle().await;
    assert!(
        !remembered_record(&store, "second").exists(),
        "the tick after prunes too"
    );
    assert_eq!(store.stats().unwrap(), (0, 0));

    store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "left-behind",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    let fork_store = Arc::new(EnvoySessions::open(&tmp.path, "fork", &config).unwrap());
    fork_store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "third",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    bound.store(Some(fork_store.clone()));
    tokio::time::advance(Duration::from_secs(HEARTBEAT_SECS)).await;
    settle().await;
    assert!(
        !remembered_record(&fork_store, "third").exists(),
        "the tick after the swap prunes the store now bound"
    );
    assert!(
        remembered_record(&store, "left-behind").exists(),
        "the displaced store is no longer swept"
    );

    cancel.cancel();
    sweep.await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_moves_destination_and_never_reuses_original_hash() {
    let started = started_runtime("node-rekey").await;
    let runtime = &started.runtime;
    let original_id = runtime.instance_id().await;
    let old_hash = runtime.destination_hash().await;
    let fork_id = fresh_instance_id();

    runtime
        .rekey(ForkRekey {
            original_instance_id: Some(original_id.clone()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap();

    let new_hash = runtime.destination_hash().await;
    assert_ne!(new_hash, old_hash);
    assert_eq!(runtime.instance_id().await, fork_id);
    assert_eq!(
        started.session.mesh_instance_id(),
        Some(original_id.as_str()),
        "re-keying moves the node, not the original session's id"
    );
    assert!(lock_path(&runtime.cache_dir, &fork_id).exists());
    assert!(!runtime.has_destination(&old_hash).await);
    assert!(runtime.has_destination(&new_hash).await);
    let _original_lock = InstanceLock::acquire(&runtime.cache_dir, &original_id)
        .expect("re-keying must release the original instance lock");

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// The fork's first announce has `ANNOUNCE_STAMP_GRACE` of its own, as every other
/// first announce does: one whose stamp takes longer than `REKEY_GRACE` still goes out
/// during the re-key rather than at the next heartbeat, an hour away.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rekey_whose_announce_outlasts_the_rekey_grace_still_announces_the_fork() {
    let started = started_runtime("node-rekey-slow-announce").await;
    let runtime = &started.runtime;
    let fork_id = fresh_instance_id();
    let fork_hash = SingleInputDestination::new(
        runtime.transport_identity.clone(),
        session_destination_name(&fork_id),
    )
    .desc
    .address_hash;
    delay_next_announce_of(fork_hash, REKEY_GRACE + Duration::from_secs(1));
    let before = runtime.last_announce_at();

    runtime
        .rekey(ForkRekey {
            original_instance_id: Some(runtime.instance_id().await),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap();

    assert_eq!(runtime.destination_hash().await, fork_hash.to_hex_string());
    assert!(
        runtime.destination.lock().await.last_announce.is_some(),
        "the fork was announced during the re-key"
    );
    assert_ne!(runtime.last_announce_at(), before);

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// A peer's refusal tells the owner on the other side which destination to trust:
/// this node's current one. After a re-key (a `.session` switch moves the node to a
/// fork instance) the sentence and the tool's `next_action` name the fork's
/// destination and never the retired one, in every place the hash appears.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_after_a_rekey_names_the_forks_destination_not_the_retired_one() {
    let started = started_runtime("node-rekey-refusal").await;
    let runtime = &started.runtime;
    let peer = "ab".repeat(16);
    let old_hash = runtime.destination_hash().await;
    let before = runtime.decline(DeclineKind::Refused, &peer).to_string();
    assert_eq!(before.matches(&old_hash).count(), 3, "{before}");

    runtime
        .rekey(ForkRekey {
            original_instance_id: Some(runtime.instance_id().await),
            fork_instance_id: fresh_instance_id(),
        })
        .await
        .unwrap();
    let new_hash = runtime.destination_hash().await;
    assert_ne!(new_hash, old_hash);

    let refusal = runtime.decline(DeclineKind::Refused, &peer);
    let sentence = refusal.to_string();
    assert!(
        !sentence.contains(&old_hash),
        "the retired destination must not be the one the peer's owner is told to trust: {sentence}"
    );
    assert_eq!(sentence.matches(&new_hash).count(), 3, "{sentence}");
    assert!(
        sentence.contains(&format!(
            "Its user can run .mesh access trust session {new_hash} (or .mesh access unblock session {new_hash} if they blocked this session)."
        )),
        "{sentence}"
    );
    let next_action = refusal.next_action();
    assert!(!next_action.contains(&old_hash), "{next_action}");
    assert!(
        next_action.contains(&format!("to run .mesh access trust session {new_hash};")),
        "{next_action}"
    );
    let json = serde_json::to_value(&refusal).unwrap();
    assert_eq!(json["kind"], "refused");
    assert_eq!(json["message"], sentence);
    assert_eq!(json["next_action"], next_action);
    assert!(
        !json.to_string().contains("0xf1"),
        "the code stays out of the words: {json}"
    );

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_refuses_when_original_instance_does_not_match() {
    let started = started_runtime("node-rekey-mismatch").await;
    let runtime = &started.runtime;
    let original_id = runtime.instance_id().await;
    let hash = runtime.destination_hash().await;

    let err = runtime
        .rekey(ForkRekey {
            original_instance_id: Some(fresh_instance_id()),
            fork_instance_id: fresh_instance_id(),
        })
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains(".mesh off"), "{err}");
    assert_eq!(runtime.destination_hash().await, hash);
    assert_eq!(runtime.instance_id().await, original_id);
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_refuses_when_fork_lock_is_held_and_keeps_original() {
    let started = started_runtime("node-rekey-locked").await;
    let runtime = &started.runtime;
    let original_id = runtime.instance_id().await;
    let hash = runtime.destination_hash().await;
    let fork_id = fresh_instance_id();
    let _held = InstanceLock::acquire(&runtime.cache_dir, &fork_id).unwrap();

    let result = runtime
        .rekey(ForkRekey {
            original_instance_id: Some(original_id.clone()),
            fork_instance_id: fork_id,
        })
        .await;

    assert!(result.is_err());
    assert_eq!(runtime.instance_id().await, original_id);
    assert_eq!(runtime.destination_hash().await, hash);
    assert!(runtime.has_destination(&hash).await);
    assert!(
        InstanceLock::acquire(&runtime.cache_dir, &original_id).is_err(),
        "a refused re-key must keep the original instance lock"
    );
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_and_awaits_registered_tasks() {
    let started = started_runtime("node-stop").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    let token = runtime.cancellation_token();
    let done = Arc::new(AtomicBool::new(false));
    let task_done = done.clone();
    runtime.register_task(tokio::spawn(async move {
        token.cancelled().await;
        sleep(Duration::from_millis(50)).await;
        task_done.store(true, Ordering::SeqCst);
    }));
    slot.install(runtime).unwrap();

    assert!(slot.stop().await.unwrap());

    assert!(
        done.load(Ordering::SeqCst),
        "stop must wait for registered tasks, not just cancel them"
    );
    assert!(slot.get().is_none());
    assert!(!slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_the_attached_envoy_once_and_leaves_it_attached() {
    let started = started_runtime("node-stop-envoy").await;
    let slot = Arc::new(MeshSlot::default());
    let envoy = RecordingEnvoy::new(true, false);
    slot.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
    slot.install(started.runtime.clone()).unwrap();

    assert!(slot.stop().await.unwrap());

    assert_eq!(envoy.interrupts.load(Ordering::SeqCst), 1);
    assert!(
        slot.envoy_delivery.envoy.load_full().is_some(),
        "the envoy belongs to the session, not the node; stop leaves it attached"
    );
    assert!(!slot.stop().await.unwrap());
    assert_eq!(
        envoy.interrupts.load(Ordering::SeqCst),
        1,
        "a stop with no node interrupts nothing"
    );
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_on_a_stopped_runtime_is_not_running() {
    let started = started_runtime("node-request-stopped").await;
    let runtime = &started.runtime;
    let peer = SingleInputDestination::new(
        TransportIdentity::new_from_rand(OsRng),
        session_destination_name("peer"),
    )
    .desc;
    runtime.shutdown().await.unwrap();

    let result = runtime
        .request(&peer, "/echo", rmpv::Value::Nil, RequestOptions::default())
        .await;

    assert_eq!(result.unwrap_err(), RequestError::NotRunning);
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_refuses_when_a_runtime_is_already_installed() {
    let started = started_runtime("node-install").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();

    let err = slot
        .install(started.runtime.clone())
        .unwrap_err()
        .to_string();

    assert!(err.contains(".mesh off"), "{err}");
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The answered question has no reply, so reopening the pending file would drop it
/// and rewrite the file; a refused install must not get that far.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_second_install_leaves_the_pending_file_unread() {
    let started = started_runtime("node-install-twice-pending").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let store = PendingStore::new(
        started.runtime.cache_dir(),
        &started.runtime.current_instance_id(),
    );
    store
        .upsert(
            PendingRecord {
                state: PendingState::Answered,
                ..pending("q-answered")
            },
            SystemTime::now(),
        )
        .unwrap();
    let before = std::fs::read(store.path()).unwrap();

    let err = slot
        .install(started.runtime.clone())
        .unwrap_err()
        .to_string();

    assert_eq!(err, MESH_ALREADY_ON);
    assert_eq!(std::fs::read(store.path()).unwrap(), before);
    reopen_pending(&store);
    assert_ne!(
        std::fs::read(store.path()).unwrap(),
        before,
        "a reopen would have rewritten the file"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// `install` attaches the slot to the trust list as well as to the knock gate, so a key
/// change the list notes reaches the same sink a knock would.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_change_noted_after_install_reaches_the_slots_sink() {
    let started = started_runtime("node-install-key-change").await;
    let (slot, notifier) = notified_slot();
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let origin = [9u8; NAME_HASH_LEN];
    let old = TransportIdentity::new_from_rand(OsRng);
    let old_destination = destination_address(&origin, old.address_hash()).to_hex_string();
    started.runtime.peers().observe(
        PeerSighting {
            destination_hash: old_destination.clone(),
            identity_hash: old.address_hash().to_hex_string(),
            name_hash: hex_lower(&origin),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
        },
        now,
    );
    let trust = started.runtime.trust();
    trust
        .trust_destination(&*slot, &old_destination, TrustOptions::default(), now)
        .unwrap();
    let new_hex = TransportIdentity::new_from_rand(OsRng)
        .address_hash()
        .to_hex_string();

    let marked = trust.note_key_change(
        &new_hex,
        &hex_lower(&origin),
        KeyChangeOutcome::Refused,
        now,
    );

    assert_eq!(marked.len(), 1);
    let received = notifier.received().clone();
    assert_eq!(received.len(), 1, "{received:#?}");
    let line = &received[0].lines()[0];
    assert!(line.contains("presented under"), "{line}");
    assert!(line.contains(&new_hex), "{line}");
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_carries_escalated_questions_into_the_fork_store() {
    let started = started_runtime("node-rekey-inbound").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.inbound_store()
        .unwrap()
        .upsert(inbound_record("q-before-fork"), SystemTime::now())
        .unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    let fork_store = slot.inbound_store().unwrap();
    assert_eq!(
        fork_store.path(),
        InboundStore::new(&cache_dir, &fork_id).path(),
        "the slot serves the fork's inbound file"
    );
    assert!(fork_store.get("q-before-fork").unwrap().is_some());
    assert!(
        InboundStore::new(&cache_dir, &original_id)
            .get("q-before-fork")
            .unwrap()
            .is_some(),
        "the original's file is left as it was"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A question that expired before the fork is announced once, by the sweep the
/// re-key runs before it carries anything, and is in neither file afterwards: the
/// carry copies live rows only, so without that sweep the row would sit in the
/// original's orphaned file and never be announced. An expired row the fork's own
/// file already held under a live row's id gives way to the carried row and is
/// announced too, once, though the carry runs twice.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_announces_the_expired_rows_once_and_carries_only_the_live_one() {
    let started = started_runtime("node-rekey-expired-inbound").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let store = slot.inbound_store().unwrap();
    let then = SystemTime::now() - Duration::from_secs(8 * 86_400);
    store
        .upsert(
            InboundRecord {
                received_at: Rfc3339::at(then),
                ..inbound_record("stale-q")
            },
            then,
        )
        .unwrap();
    let fresh = inbound_record("fresh");
    store.upsert(fresh.clone(), SystemTime::now()).unwrap();
    InboundStore::new(&cache_dir, &fork_id)
        .upsert(
            InboundRecord {
                question: "an earlier asking".to_string(),
                received_at: Rfc3339::at(then),
                ..inbound_record("fresh")
            },
            then,
        )
        .unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    let dest8 = &hex_lower(&PEER_INSTANCE)[..8];
    let id8 = &hex_lower(&PEER_IDENTITY)[..8];
    assert_eq!(
        idle.texts(),
        [
            format!("question stale-q from {id8} / {dest8} expired unanswered"),
            format!("question fresh from {id8} / {dest8} expired unanswered"),
        ],
        "the sweep's line first, then the displaced twin's, each once"
    );
    let fork_store = slot.inbound_store().unwrap();
    assert!(fork_store.get("stale-q").unwrap().is_none());
    assert_eq!(
        fork_store.get("fresh").unwrap(),
        Some(fresh),
        "the carried live row took the expired twin's id"
    );
    assert_eq!(fork_store.list(SystemTime::now()).unwrap().len(), 1);
    let original = InboundStore::new(&cache_dir, &original_id);
    assert!(
        original.get("stale-q").unwrap().is_none(),
        "the sweep took the expired row out of the original's file"
    );
    assert!(original.get("fresh").unwrap().is_some());
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The re-key judges expiry on one reading of the clock: the sweep that runs before
/// the first carry and both carries take the same `now`, so a row that is live when
/// the sweep looks cannot cross `PENDING_TTL` a moment later and be dropped by the
/// carry as neither pruned, announced nor carried. The window is sub-millisecond
/// and the clock is not injectable here, so the contract is pinned on the shape:
/// one clock read ahead of the sweep, the sweep ahead of the carry closure, and the
/// carry handing that reading to `adopt_from`.
#[test]
fn the_rekey_sweeps_and_carries_on_one_reading_of_the_clock() {
    let code = node_module_code();
    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let mut carrying: Vec<source_scan::Function> =
        source_scan::function_definitions_named("rekey", &roots)
            .into_iter()
            .filter(|rekey| rekey.text.contains("adopt_from("))
            .collect();
    assert_eq!(
        carrying.len(),
        1,
        "exactly one `rekey` in the node carries the inbound rows"
    );
    let rekey = carrying.remove(0);
    let body = rekey.text.as_str();
    let before_grants = &body[..body
        .find("rebind_grants(")
        .expect("the grants are rebound after the inbound carry")];

    assert_eq!(
        before_grants.matches("SystemTime::now()").count(),
        1,
        "the sweep and the carries read the clock once between them:\n{before_grants}"
    );
    let clock = before_grants
        .find("let now = SystemTime::now();")
        .expect("the one reading is bound to `now`");
    let sweep = before_grants
        .find("self.sweep_expired_pending(now);")
        .expect("the sweep takes that reading");
    let carry = before_grants
        .find("let carry = ||")
        .expect("the carry is a closure the re-key runs twice");
    assert!(
        clock < sweep && sweep < carry,
        "clock, then sweep, then carry"
    );
    assert_eq!(
        before_grants.matches("adopt_from(").count(),
        1,
        "one carry shape, run twice"
    );
    assert!(
        before_grants.contains("adopt_from(current, now)"),
        "the carry hands adopt_from the same reading"
    );
    assert_eq!(before_grants.matches("carry();").count(), 2);
}

/// Every announce bounded by `ANNOUNCE_STAMP_GRACE` names it as the budget it ran out
/// of. No seam holds the real transport's announce for 30 s, so the pin is on the shape:
/// each timeout message formats `ANNOUNCE_STAMP_GRACE.as_secs()` and nothing else.
#[test]
fn the_announce_timeouts_print_the_announce_stamp_grace() {
    assert_eq!(ANNOUNCE_STAMP_GRACE, Duration::from_secs(30));
    let code = node_module_code();
    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let restart = "\"The mesh transport did not show session address {} online within {}s; run `.mesh off` and then `.mesh on` to restart the mesh\"";
    for (function, template) in [
        (
            "start",
            "\"The mesh session did not show session address {} online within {}s\"",
        ),
        ("announce_now", restart),
        ("announce_on_connect", restart),
        (
            "rekey",
            "\"Mesh node {} did not announce fork instance {} within {}s of re-keying; the heartbeat will announce it\"",
        ),
    ] {
        let printing: Vec<source_scan::Function> =
            source_scan::function_definitions_named(function, &roots)
                .into_iter()
                .filter(|found| found.text.contains(template))
                .collect();
        assert_eq!(
            printing.len(),
            1,
            "exactly one `{function}` in the node prints {template}"
        );
        let (_, after) = printing[0].text.split_once(template).unwrap();
        let arguments = macro_arguments(after);
        assert!(
            arguments
                .trim_end()
                .trim_end_matches(',')
                .ends_with("ANNOUNCE_STAMP_GRACE.as_secs()"),
            "`{function}` prints {template} with the arguments {arguments}"
        );
        assert_eq!(arguments.matches(".as_secs()").count(), 1, "{arguments}");
    }
}

/// The rest of a macro call after its template: everything up to the parenthesis
/// that closes the call.
fn macro_arguments(after_template: &str) -> &str {
    let mut depth = 1;
    for (at, c) in after_template.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &after_template[..at];
                }
            }
            _ => {}
        }
    }
    panic!("the macro call never closes: {after_template}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_detaches_the_pending_store_and_leaves_the_file_for_the_next_install() {
    let started = started_runtime("node-stop-pending").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let instance_id = started.runtime.current_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.correlations().open(pending("q-1")).unwrap();

    assert!(slot.stop().await.unwrap());

    assert!(slot.correlations().list().is_empty());
    assert_eq!(
        PendingStore::new(&cache_dir, &instance_id)
            .list(SystemTime::now())
            .unwrap()
            .len(),
        1,
        "the question waits on disk for the next install"
    );
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_with_an_unreadable_pending_file_still_serves_and_warns() {
    install_log_collector();
    let started = started_runtime("node-install-unreadable").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let instance_id = started.runtime.current_instance_id();
    let store = PendingStore::new(&cache_dir, &instance_id);
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    std::fs::write(store.path(), "not a record\n").unwrap();
    let slot = Arc::new(MeshSlot::default());

    slot.install(started.runtime.clone()).unwrap();

    assert!(slot.get().is_some(), "the node serves");
    assert!(slot.correlations().list().is_empty());
    let warned = warn_snapshot();
    // The warning passes the error text through `redact_hashes`, which cuts the
    // instance id run in the file name to eight hex digits.
    let full_path = store.path().display().to_string();
    let path = redact_hashes(&full_path);
    assert_ne!(
        path, full_path,
        "the store path carries a full instance-id hash"
    );
    assert!(
        warned.iter().any(|message| {
            message.contains("could not be reopened")
                && message.contains(&path)
                && !message.contains(&full_path)
                && message.contains("move the file aside")
        }),
        "{warned:#?}"
    );
    assert_eq!(
        std::fs::read_to_string(store.path()).unwrap(),
        "not a record\n",
        "the unreadable file is left for the person to move aside"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_pending_store_to_the_fork_instance() {
    install_log_collector();
    let started = started_runtime("node-rekey-pending").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.correlations().open(pending("q-original")).unwrap();
    let fork_store = PendingStore::new(&cache_dir, &fork_id);
    fork_store
        .upsert(pending("q-fork-earlier"), SystemTime::now())
        .unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    assert!(
        slot.correlations().get("q-original").is_none(),
        "the fork does not collect the original's questions"
    );
    assert!(
        slot.correlations().is_open("q-fork-earlier"),
        "the fork's own file is reopened"
    );
    slot.correlations().open(pending("q-fork")).unwrap();
    let now = SystemTime::now();
    let ids = |instance: &str| -> Vec<String> {
        PendingStore::new(&cache_dir, instance)
            .list(now)
            .unwrap()
            .into_iter()
            .map(|record| record.id)
            .collect()
    };
    assert_eq!(ids(&original_id), ["q-original"]);
    assert_eq!(ids(&fork_id), ["q-fork", "q-fork-earlier"]);

    let second_fork_id = fresh_instance_id();
    let second_store = PendingStore::new(&cache_dir, &second_fork_id);
    std::fs::write(second_store.path(), "not a record\n").unwrap();
    slot.rekey(ForkRekey {
        original_instance_id: Some(fork_id.clone()),
        fork_instance_id: second_fork_id.clone(),
    })
    .await
    .unwrap();
    assert_eq!(started.runtime.current_instance_id(), second_fork_id);
    assert!(
        slot.correlations().list().is_empty(),
        "an unreadable fork file leaves nothing pending"
    );
    let full_path = second_store.path().display().to_string();
    let path = redact_hashes(&full_path);
    assert_ne!(
        path, full_path,
        "the store path carries a full instance-id hash"
    );
    assert!(
        warn_snapshot().iter().any(|message| {
            message.contains("could not be reopened")
                && message.contains(&path)
                && !message.contains(&full_path)
        }),
        "{:#?}",
        warn_snapshot()
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The slot names a share root only from a published snapshot whose `cwd` is absolute:
/// no snapshot, an empty `cwd` (a failed `current_dir()` at capture) and a relative one
/// all share nothing, so a share list can never resolve against the process's own
/// directory by accident.
#[test]
fn the_slot_names_a_share_root_only_from_an_absolute_snapshot_cwd() {
    let slot = MeshSlot::default();
    assert_eq!(slot.share_root(), None, "nothing published");

    let mut snapshot = snapshot_fixture();
    snapshot.cwd = PathBuf::new();
    slot.publish(snapshot);
    assert_eq!(slot.share_root(), None, "an empty cwd");

    let mut snapshot = snapshot_fixture();
    snapshot.cwd = PathBuf::from("relative/dir");
    slot.publish(snapshot);
    assert_eq!(slot.share_root(), None, "a relative cwd");

    let root = std::env::temp_dir();
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = root.clone();
    slot.publish(snapshot);
    assert_eq!(slot.share_root(), Some(root));
}

/// The workspace share file is named relative to the root under the default config
/// directory name, so the test holds the override unset for its whole body.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn the_slot_names_the_share_files_only_once_a_snapshot_names_a_root() {
    let _default_name =
        crate::testing::EnvVarGuard::unset(crate::utils::get_env_name("workspace_config_dir"));
    let slot = MeshSlot::default();
    assert!(
        slot.share_locations(|| None, default_work_root).is_none(),
        "nothing published"
    );

    let tmp = TempDir::new("slot-share-locations");
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = tmp.path.clone();
    slot.publish(snapshot);

    let (root, locations) = slot.share_locations(|| None, default_work_root).unwrap();
    assert_eq!(root, tmp.path);
    assert!(
        locations.global.ends_with("mesh/shares.yaml"),
        "{locations:?}"
    );
    assert!(locations.workspace.starts_with(&tmp.path), "{locations:?}");
}

fn default_work_root(cache_dir: &Path) -> PathBuf {
    WorkerConfig::default().work_root_in(cache_dir)
}

/// What a node started with `paths` and the default config protects under `root`.
fn default_node_locations(paths: &MeshPaths, root: &Path) -> ShareLocations {
    ShareLocations::new(&paths.config_dir, root)
        .with_cache_dir(&paths.cache_dir)
        .with_work_root(&default_work_root(&paths.cache_dir))
}

#[test]
fn the_slot_without_a_node_resolves_the_inbox_dir_once_and_protects_it() {
    let slot = MeshSlot::default();
    let tmp = TempDir::new("slot-share-locations-inbox");
    let inbox = tmp.path.join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = tmp.path.clone();
    slot.publish(snapshot);
    let resolutions = std::cell::Cell::new(0);

    let (_, locations) = slot
        .share_locations(
            || {
                resolutions.set(resolutions.get() + 1);
                Some(inbox.clone())
            },
            default_work_root,
        )
        .unwrap();

    assert_eq!(resolutions.get(), 1);
    assert!(locations.protected_dirs().contains(&inbox), "{locations:?}");
}

#[test]
fn the_slot_without_a_node_closes_the_work_root_a_node_with_the_same_config_would() {
    let slot = MeshSlot::default();
    let tmp = TempDir::new("slot-share-locations-work-root");
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = tmp.path.clone();
    slot.publish(snapshot);

    let (root, locations) = slot.share_locations(|| None, default_work_root).unwrap();

    assert_eq!(
        locations,
        default_node_locations(&MeshPaths::from_env(), &root)
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_slot_with_a_running_node_never_resolves_the_inbox_dir_itself() {
    let started = started_runtime("node-share-locations-live").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = started.tmp.path.clone();
    slot.publish(snapshot);

    let (root, locations) = slot
        .share_locations(
            || panic!("a running node protects its own inbox"),
            |_| panic!("a running node protects its own work root"),
        )
        .unwrap();

    assert_eq!(root, started.tmp.path);
    assert_eq!(locations, started.runtime.serving().share_locations(&root));
    assert_eq!(
        locations,
        default_node_locations(&mesh_paths(&started.tmp), &root),
        "a node started without a work root closes it and serves no work artifacts"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A worker hands the node the work root it already resolved, and that root wins over
/// the configured `mesh.worker.work_root`. That work root is what marks the node as a
/// worker that serves its artifacts.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_given_a_work_root_closes_that_one_and_not_the_configured_one() {
    let given = TempDir::new("node-work-root-given");
    let configured = TempDir::new("node-work-root-configured");
    let configured_path = configured.path.clone();
    let options = NodeOptions {
        work_root: Some(given.path.clone()),
        ..NodeOptions::default()
    };
    let started = started_runtime_with_options("node-work-root", options, move |config| {
        config.worker.work_root = Some(configured_path.clone());
    })
    .await;
    let root = started.tmp.path.clone();
    let paths = mesh_paths(&started.tmp);

    assert_eq!(
        started.runtime.serving().share_locations(&root),
        ShareLocations::new(&paths.config_dir, &root)
            .with_cache_dir(&paths.cache_dir)
            .with_work_root(&given.path)
            .serving_work_artifacts()
    );
    started.runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// A worker publishes no snapshot, so without the work-root fallback its `/fetch`
/// provider would find no share root and answer every request `not_shared`. A node
/// started without a work root, as a REPL's is, still shares nothing until a snapshot
/// names its root, and a published snapshot's `cwd` wins over a worker's work root.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_worker_node_shares_its_work_root_without_a_snapshot() {
    let given = TempDir::new("node-worker-share-root");
    let options = NodeOptions {
        work_root: Some(given.path.clone()),
        ..NodeOptions::default()
    };
    let worker = started_runtime_with_options("node-worker-share", options, |_| {}).await;
    let worker_slot = Arc::new(MeshSlot::default());
    worker_slot.install(worker.runtime.clone()).unwrap();
    let repl = started_runtime("node-repl-share").await;
    let repl_slot = Arc::new(MeshSlot::default());
    repl_slot.install(repl.runtime.clone()).unwrap();

    assert_eq!(worker_slot.share_root(), Some(given.path.clone()));
    assert_eq!(repl_slot.share_root(), None);

    let mut snapshot = snapshot_fixture();
    snapshot.cwd = worker.tmp.path.clone();
    worker_slot.publish(snapshot);
    assert_eq!(worker_slot.share_root(), Some(worker.tmp.path.clone()));

    assert!(worker_slot.stop().await.unwrap());
    assert!(repl_slot.stop().await.unwrap());
    worker.relay_handle.abort();
    repl.relay_handle.abort();
}

/// The info lines announcing an `inbox_dir` translation that mention `configured`.
#[cfg(unix)]
fn inbox_translation_lines(configured: &Path) -> Vec<String> {
    let needle = format!("mesh.fetch.inbox_dir '{}' not found", configured.display());
    crate::testing::info_snapshot()
        .into_iter()
        .filter(|line| line.contains(&needle))
        .collect()
}

/// An `inbox_dir` that exists is the node's staging root as configured, with no
/// translation announced at start; the node protects exactly that directory.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_adopts_an_existing_inbox_dir_as_is_and_announces_nothing() {
    install_log_collector();
    let inbox_home = TempDir::new("node-inbox-exists");
    let configured = inbox_home.path.join("inbox");
    std::fs::create_dir_all(&configured).unwrap();
    let configured_for_node = configured.clone();

    let started = started_runtime_with("node-inbox-exists-rt", move |config| {
        config.fetch.inbox_dir = Some(configured_for_node);
    })
    .await;

    let instance = started.runtime.current_instance_id();
    assert_eq!(
        started.runtime.inbox_staging().root(),
        configured.join(&instance)
    );
    assert!(
        inbox_translation_lines(&configured).is_empty(),
        "{:?}",
        inbox_translation_lines(&configured)
    );
    let root = started.tmp.path.clone();
    let locations = started.runtime.serving().share_locations(&root);
    assert!(
        locations.protected_dirs().contains(&configured),
        "{locations:?}"
    );
    started.runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// An `inbox_dir` that does not exist but whose sandbox-home translation does is
/// taken as the staging root, announced at info level exactly once by the node
/// start, and never again by later resolutions of the same config. A temp dir stands
/// in for the sandbox home through `NodeOptions::translate_inbox_dir`, so the test
/// needs no writable `/home/agent`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_announces_a_translated_inbox_dir_once_at_start() {
    install_log_collector();
    let home = TempDir::new("node-inbox-translated-home");
    let configured = home.path.join("probe-user").join("inbox");
    let translated = home.path.join("agent").join("inbox");
    std::fs::create_dir_all(&translated).unwrap();
    assert!(!configured.exists());
    let translate: InboxDirTranslation = {
        let (configured, translated) = (configured.clone(), translated.clone());
        Arc::new(move |path: &Path| (path == configured).then(|| translated.clone()))
    };
    let configured_for_node = configured.clone();

    let started = started_runtime_with_options(
        "node-inbox-translated",
        NodeOptions {
            translate_inbox_dir: Arc::clone(&translate),
            ..NodeOptions::default()
        },
        move |config| {
            config.fetch.inbox_dir = Some(configured_for_node);
        },
    )
    .await;

    let instance = started.runtime.current_instance_id();
    assert_eq!(
        started.runtime.inbox_staging().root(),
        translated.join(&instance),
        "the node stages under the translation"
    );
    let lines = inbox_translation_lines(&configured);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!(
            "resolved to sandboxed path '{}'",
            translated.display()
        )),
        "{}",
        lines[0]
    );
    let root = started.tmp.path.clone();
    let locations = started.runtime.serving().share_locations(&root);
    assert!(
        locations.protected_dirs().contains(&translated),
        "the translated inbox is protected: {locations:?}"
    );

    // Later resolutions, as the REPL's `.mesh files list` would do with no node, are quiet.
    let fetch = crate::config::mesh_config::MeshFetch {
        inbox_dir: Some(configured.clone()),
        ..Default::default()
    };
    for _ in 0..3 {
        assert_eq!(
            fetch.inbox_dir_with(|path| translate(path)),
            Some(translated.clone())
        );
    }
    assert_eq!(
        inbox_translation_lines(&configured).len(),
        1,
        "the resolver announces nothing at info level"
    );
    assert!(
        !configured.exists(),
        "nothing is created at the configured path"
    );
    started.runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// The node's default translation is the sandboxed-home one, so a configured
/// `/home/<user>/...` inbox resolves under `/home/agent` only inside a sandbox.
#[test]
#[serial_test::serial]
fn the_default_inbox_dir_translation_is_the_sandboxed_home_one() {
    let configured = Path::new("/home/probe-user/inbox");
    let translate = NodeOptions::default().translate_inbox_dir;
    {
        let _outside = crate::testing::EnvVarGuard::unset("IS_SANDBOX");
        assert_eq!(translate(configured), None);
    }
    let _sandbox = crate::testing::EnvVarGuard::set("IS_SANDBOX", "1");
    assert_eq!(
        translate(configured).as_deref(),
        Some(Path::new("/home/agent/inbox"))
    );
}

/// A fork serves from its own grants file: a path granted to the fork's instance is
/// honoured after the re-key, one granted to the original is not, and a refund after
/// the re-key lands in the fork's file.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_grant_store_to_the_fork_instance() {
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-rekey-grants").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3c; 16]);
    let peer = PeerRef {
        identity: "ignored-by-grants",
        destination: &peer_destination,
    };
    let grant = |instance: &str, path: &str| {
        GrantStore::new(&cache_dir, instance)
            .grant(
                "0123456789abcdef",
                &peer_destination,
                &[path.into()],
                None,
                crate::mesh::grants::DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();
    };
    grant(&original_id, "docs/original.md");
    grant(&fork_id, "docs/fork.md");
    let serving = started.runtime.serving();
    assert!(
        serving
            .grants()
            .is_granted(&peer, "docs/original.md", now)
            .unwrap()
    );

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    let grants = serving.grants();
    assert!(grants.is_granted(&peer, "docs/fork.md", now).unwrap());
    assert!(
        !grants.is_granted(&peer, "docs/original.md", now).unwrap(),
        "the fork does not serve the original instance's grants"
    );
    assert!(grants.consume(&peer, "docs/fork.md", now).unwrap());
    assert!(!grants.is_granted(&peer, "docs/fork.md", now).unwrap());
    assert!(grants.refund(&peer, "docs/fork.md", now).unwrap());
    assert!(
        GrantStore::new(&cache_dir, &fork_id)
            .is_granted(&peer, "docs/fork.md", now)
            .unwrap(),
        "the refund landed in the fork's own file"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork keeps its own card-fetch stops: a refusal recorded after the re-key lands
/// in the fork's card-refusals file and not the original's, the cadence holds the
/// fork's stops rather than the original's, and what it heard in this run is kept.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_card_refusals_to_the_fork_instance() {
    use crate::mesh::card_refusals::{load_card_refusals, save_card_refusals};
    use crate::mesh::test_support::derived_sighting;

    let started = started_runtime("node-rekey-card-refusals").await;
    let runtime = &started.runtime;
    let cache_dir = runtime.cache_dir().to_path_buf();
    let original_id = runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let [original_stop, fork_stop, stopped_after] = ["original", "fork", "after"].map(|whose| {
        let sighting = derived_sighting(&format!("node-rekey-card-refusals-{whose}"), None);
        let destination = sighting.destination_hash.clone();
        runtime.peers().observe(sighting, SystemTime::now());
        destination
    });
    let cadence = runtime.card_cadence();
    cadence.note_heard(&original_stop);
    cadence.refused(&original_stop);
    let original_file = card_refusals_path(&cache_dir, &original_id);
    let fork_file = card_refusals_path(&cache_dir, &fork_id);
    save_card_refusals(&fork_file, std::slice::from_ref(&fork_stop));
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id),
        fork_instance_id: fork_id,
    })
    .await
    .unwrap();
    cadence.refused(&stopped_after);

    assert_eq!(
        load_card_refusals(&original_file).unwrap().to_vec(),
        std::slice::from_ref(&original_stop),
        "the fork's refusal is not written to the original's file"
    );
    assert_eq!(
        load_card_refusals(&fork_file).unwrap().to_vec(),
        [fork_stop.clone(), stopped_after.clone()],
        "the fork's refusal lands in the fork's own file"
    );
    assert!(cadence.is_refused(&fork_stop), "the fork's stops are held");
    assert!(
        !cadence.is_refused(&original_stop),
        "the original's stops stay the original's"
    );
    assert!(
        cadence.heard_in_run(&original_stop),
        "what the run heard is kept across the re-key"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork remembers into its own envoy memory: after the re-key the node's store is
/// the fork's, pruned on the way in, and a thread the original remembered is not
/// found there while its record stays on the original's disk.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_envoy_memory_to_the_fork_instance() {
    let config = EnvoyMemoryConfig {
        enabled: true,
        ttl_hours: 1,
        ..EnvoyMemoryConfig::default()
    };
    let started = started_runtime_with("node-rekey-envoy-memory", |c| {
        c.envoy_memory = config.clone();
    })
    .await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let now = SystemTime::now();
    let original_store = started
        .runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    original_store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "original",
            peer_turns(),
            now,
        )
        .unwrap();
    let fork_store = EnvoySessions::open(&cache_dir, &fork_id, &config).unwrap();
    fork_store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "fork",
            peer_turns(),
            now,
        )
        .unwrap();
    fork_store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "stale",
            peer_turns(),
            two_hours_ago(),
        )
        .unwrap();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id),
        fork_instance_id: fork_id,
    })
    .await
    .unwrap();

    let bound = started.runtime.envoy_memory().unwrap();
    assert_eq!(bound.dir(), fork_store.dir());
    assert!(
        bound
            .load(REMEMBERED_PEER, &remembered_from(), "fork", now)
            .unwrap()
            .is_some()
    );
    assert!(
        bound
            .load(REMEMBERED_PEER, &remembered_from(), "original", now)
            .unwrap()
            .is_none(),
        "the fork does not read the original's conversations"
    );
    assert!(
        !remembered_record(&fork_store, "stale").exists(),
        "the fork's store was pruned on rebind"
    );
    assert!(
        remembered_record(&original_store, "original").exists(),
        "the original's record is left on its own disk"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// Forgetting an identity forgets every thread the envoy remembered of it, out of the
/// store the node serves; another identity's thread stays. Untrusting the identity
/// withdraws its grant and leaves the threads while a record of its instance stays
/// bound: it is still a name the list holds.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgetting_an_identity_forgets_its_remembered_threads_where_untrusting_does_not() {
    use crate::mesh::trust::TrustOptions;

    let started = started_runtime_with("node-untrust-envoy-memory", |c| {
        c.envoy_memory.enabled = true;
    })
    .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let store = started
        .runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let now = SystemTime::now();
    let other = hex_lower(&[0x77; 16]);
    for thread in ["first", "second"] {
        store
            .save(
                REMEMBERED_PEER,
                &remembered_from(),
                thread,
                peer_turns(),
                now,
            )
            .unwrap();
    }
    store
        .save(&other, &remembered_from(), "theirs", peer_turns(), now)
        .unwrap();
    let trust = started.runtime.trust();
    let origin = [9u8; NAME_HASH_LEN];
    let instance =
        destination_address(&origin, &parse_hash(REMEMBERED_PEER).unwrap()).to_hex_string();
    started.runtime.peers().observe(
        PeerSighting {
            destination_hash: instance.clone(),
            identity_hash: REMEMBERED_PEER.to_string(),
            name_hash: hex_lower(&origin),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
        },
        now,
    );
    trust
        .trust_destination(slot.as_ref(), &instance, TrustOptions::default(), now)
        .unwrap();
    trust
        .trust_identity(slot.as_ref(), REMEMBERED_PEER, TrustOptions::default(), now)
        .unwrap();

    assert_eq!(
        trust
            .untrust_identity(slot.as_ref(), REMEMBERED_PEER, false)
            .unwrap()
            .removed,
        vec![instance.clone()],
        "the bound instance record goes with the grant"
    );
    for thread in ["first", "second"] {
        assert!(
            store
                .load(REMEMBERED_PEER, &remembered_from(), thread, now)
                .unwrap()
                .is_some(),
            "{thread} went with a revoke"
        );
    }

    trust
        .forget_identity(slot.as_ref(), REMEMBERED_PEER, false)
        .unwrap();

    for thread in ["first", "second"] {
        assert!(
            store
                .load(REMEMBERED_PEER, &remembered_from(), thread, now)
                .unwrap()
                .is_none(),
            "{thread} outlived the forget"
        );
        assert!(!remembered_record(&store, thread).exists());
    }
    assert!(
        store
            .load(&other, &remembered_from(), "theirs", now)
            .unwrap()
            .is_some()
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// Trust is per config directory, the stores per instance: revoking an identity
/// forgets its threads in every instance's store under the cache directory, not only
/// the one the node serves, other identities' threads left in each.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_an_identity_forgets_its_threads_in_every_instance_store() {
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let started = started_runtime_with("node-forget-every-instance", |c| {
        c.envoy_memory = config.clone();
    })
    .await;
    let runtime = started.runtime.clone();
    let served = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let other_instance =
        EnvoySessions::open(runtime.cache_dir(), &fresh_instance_id(), &config).unwrap();
    let now = SystemTime::now();
    let other = hex_lower(&[0x77; 16]);
    for store in [served.as_ref(), &other_instance] {
        store
            .save(
                REMEMBERED_PEER,
                &remembered_from(),
                "first",
                peer_turns(),
                now,
            )
            .unwrap();
        store
            .save(&other, &remembered_from(), "theirs", peer_turns(), now)
            .unwrap();
    }
    assert_eq!(
        runtime
            .remembered_of(&REMEMBERED_PEER.to_uppercase())
            .unwrap()
            .threads,
        1,
        "the identity is taken in either case and a thread two stores hold is one"
    );
    assert!(matches!(
        runtime.remembered_of("not-a-hash"),
        Err(EnvoyMemoryError::NotAnIdentity(_))
    ));

    runtime.forget_identity(REMEMBERED_PEER);

    assert_eq!(runtime.remembered_of(REMEMBERED_PEER).unwrap().threads, 0);
    for store in [served.as_ref(), &other_instance] {
        assert_eq!(
            store
                .load(REMEMBERED_PEER, &remembered_from(), "first", now)
                .unwrap(),
            None,
            "{}",
            store.dir().display()
        );
        assert!(!remembered_record(store, "first").exists());
        assert!(
            store
                .load(&other, &remembered_from(), "theirs", now)
                .unwrap()
                .is_some(),
            "{}",
            store.dir().display()
        );
    }
    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// The runtime's sweep tells the log what it did, and only when it did something.
/// With a store whose index cannot be read beside the served one, forgetting an
/// identity logs one debug line that counts the conversations forgotten and the one
/// store that could not be swept, naming the identity by its short form only; the
/// store it could not sweep is left byte-for-byte as it was. An identity nothing is
/// remembered of, with no such store around, logs nothing at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgetting_an_identity_logs_what_it_forgot_and_the_store_it_could_not_sweep() {
    install_log_collector();
    let config = EnvoyMemoryConfig {
        enabled: true,
        ..EnvoyMemoryConfig::default()
    };
    let started = started_runtime_with("node-forget-logs-the-sweep", |c| {
        c.envoy_memory = config.clone();
    })
    .await;
    let runtime = started.runtime.clone();
    let served = runtime
        .envoy_memory()
        .expect("an enabled store is opened at start");
    let now = SystemTime::now();
    let identity = hex_lower(&[0x5c; 16]);
    let short_form = short(&identity).to_string();
    let other_instance = hex_lower(&[0x5d; 16]);
    for destination in [remembered_from(), other_instance.clone()] {
        served
            .save(&identity, &destination, "first", peer_turns(), now)
            .unwrap();
    }
    let broken = runtime
        .cache_dir()
        .join("mesh")
        .join("envoy-sessions")
        .join("inst-unread");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("index.json"), "{not json").unwrap();
    let record = broken.join(format!("{}.yaml", "ad".repeat(16)));
    std::fs::write(&record, "version: 1\n").unwrap();
    let sweep_lines = |since: usize| -> Vec<String> {
        debug_snapshot()
            .into_iter()
            .skip(since)
            .filter(|line| line.starts_with("Mesh forgot ") && line.contains(&short_form))
            .collect()
    };

    let since = debug_snapshot().len();
    runtime.forget_identity(&identity);

    let logged = sweep_lines(since);
    assert_eq!(
        logged,
        [format!(
            "Mesh forgot 2 remembered envoy conversation(s) of {short_form}; 1 store(s) could not be swept"
        )],
        "one sweep, one line, every destination's thread: {:?}",
        debug_snapshot()
    );
    assert!(
        !logged[0].contains(&identity),
        "the identity is named by its short form only: {}",
        logged[0]
    );
    for destination in [remembered_from(), other_instance] {
        assert_eq!(
            served.load(&identity, &destination, "first", now).unwrap(),
            None
        );
    }
    assert_eq!(
        std::fs::read_to_string(broken.join("index.json")).unwrap(),
        "{not json",
        "the store that could not be swept is left as it was"
    );
    assert!(record.exists());

    // A second sweep of the same identity still finds the unread store and says so,
    // with nothing left to forget beside it.
    let since = debug_snapshot().len();
    runtime.forget_identity(&identity);
    assert_eq!(
        sweep_lines(since),
        [format!(
            "Mesh forgot 0 remembered envoy conversation(s) of {short_form}; 1 store(s) could not be swept"
        )]
    );

    // With the unread store gone and nothing remembered, the sweep is silent.
    std::fs::remove_dir_all(&broken).unwrap();
    let since = debug_snapshot().len();
    runtime.forget_identity(&identity);
    assert_eq!(sweep_lines(since), Vec::<String>::new());

    runtime.shutdown().await.unwrap();
    started.relay_handle.abort();
}

/// The envoy memory is rebound before the runtime re-keys; when the runtime then
/// refuses (here: the caller named the wrong original instance), the store rolls back
/// with the grants, so the node remembers into the original's store and never the
/// fork's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_rekey_leaves_the_original_envoy_memory_bound() {
    let config = EnvoyMemoryConfig {
        enabled: true,
        ttl_hours: 1,
        ..EnvoyMemoryConfig::default()
    };
    let started = started_runtime_with("node-rekey-envoy-memory-refused", |c| {
        c.envoy_memory = config.clone();
    })
    .await;
    let fork_id = fresh_instance_id();
    let now = SystemTime::now();
    let original_store = started.runtime.envoy_memory().unwrap();
    original_store
        .save(
            REMEMBERED_PEER,
            &remembered_from(),
            "original",
            peer_turns(),
            now,
        )
        .unwrap();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();

    let refused = slot
        .rekey(ForkRekey {
            original_instance_id: Some(fresh_instance_id()),
            fork_instance_id: fork_id,
        })
        .await;

    assert!(refused.is_err());
    let bound = started.runtime.envoy_memory().unwrap();
    assert_eq!(bound.dir(), original_store.dir());
    assert!(
        bound
            .load(REMEMBERED_PEER, &remembered_from(), "original", now)
            .unwrap()
            .is_some(),
        "the original's memory is back in force"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The grant store is rebound before the runtime re-keys; when the runtime then
/// refuses (here: the caller named the wrong original instance), the store rolls back
/// with the pending store, so the node keeps serving the original's grants and never
/// the fork's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_rekey_rolls_the_grant_store_back_to_the_original() {
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-probe-rekey-grants-rollback").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3d; 16]);
    let peer = PeerRef {
        identity: "ignored-by-grants",
        destination: &peer_destination,
    };
    for (instance, path) in [
        (&original_id, "docs/original.md"),
        (&fork_id, "docs/fork.md"),
    ] {
        GrantStore::new(&cache_dir, instance)
            .grant(
                "0123456789abcdef",
                &peer_destination,
                &[path.into()],
                None,
                crate::mesh::grants::DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();
    }
    let serving = started.runtime.serving();

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(fresh_instance_id()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains(".mesh off"), "{err}");
    assert_eq!(started.runtime.current_instance_id(), original_id);
    let grants = serving.grants();
    assert!(
        grants.is_granted(&peer, "docs/original.md", now).unwrap(),
        "the original's grants are back in force"
    );
    assert!(
        !grants.is_granted(&peer, "docs/fork.md", now).unwrap(),
        "the fork's grants are not served by a node that never re-keyed"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork grants file that cannot be read refuses the re-key the way it would refuse
/// `start`: the error names the store, the node stays the original instance, keeps
/// serving the original's grants, and its pending questions are still open.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_fork_grants_file_refuses_the_rekey_and_keeps_the_original() {
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-probe-rekey-grants-unreadable").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let original_hash = started.runtime.destination_hash().await;
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.correlations().open(pending("q-original")).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3e; 16]);
    let peer = PeerRef {
        identity: "ignored-by-grants",
        destination: &peer_destination,
    };
    GrantStore::new(&cache_dir, &original_id)
        .grant(
            "0123456789abcdef",
            &peer_destination,
            &["docs/original.md".into()],
            None,
            crate::mesh::grants::DEFAULT_GRANT_USES,
            now,
        )
        .unwrap();
    let fork_store = GrantStore::new(&cache_dir, &fork_id);
    std::fs::create_dir_all(fork_store.path().parent().unwrap()).unwrap();
    std::fs::write(fork_store.path(), "not a grant record\n").unwrap();

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(original_id.clone()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap_err();
    let chain = format!("{err:#}");

    assert!(
        chain.contains("The fork's grant store could not be opened"),
        "{chain}"
    );
    assert_eq!(started.runtime.current_instance_id(), original_id);
    assert_eq!(started.runtime.destination_hash().await, original_hash);
    assert!(
        started
            .runtime
            .serving()
            .grants()
            .is_granted(&peer, "docs/original.md", now)
            .unwrap(),
        "the original's grants are still served"
    );
    assert!(
        slot.correlations().is_open("q-original"),
        "the original's pending questions are reopened after the refused re-key"
    );
    assert!(
        InstanceLock::acquire(&cache_dir, &original_id).is_err(),
        "a refused re-key keeps the original instance lock"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork sent-threads list at a version this build does not write refuses the
/// re-key: the error says the node stays the original and what to do, the original's
/// grants are served again and the original's list still answers the tools.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_fork_sent_threads_file_refuses_the_rekey_and_keeps_the_original() {
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-rekey-sent-threads-newer").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.remember_sent_thread("m-original");
    let original_path = slot.sent_threads().unwrap().path().to_path_buf();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3f; 16]);
    let peer = PeerRef {
        identity: "ignored-by-grants",
        destination: &peer_destination,
    };
    GrantStore::new(&cache_dir, &original_id)
        .grant(
            "0123456789abcdef",
            &peer_destination,
            &["docs/original.md".into()],
            None,
            crate::mesh::grants::DEFAULT_GRANT_USES,
            now,
        )
        .unwrap();
    let fork_path = SentThreads::open(&cache_dir, &fork_id)
        .unwrap()
        .path()
        .to_path_buf();
    let newer = br#"{"version": 2, "sent": ["m-fork"], "received": []}"#;
    std::fs::create_dir_all(fork_path.parent().unwrap()).unwrap();
    std::fs::write(&fork_path, newer).unwrap();

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(original_id.clone()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap_err();
    let chain = format!("{err:#}");

    assert!(
        chain.contains(
            "The fork's sent-threads list could not be opened, so the session still serves the original instance and its grants. Move the fork's sent-threads file named below aside, then fork again."
        ),
        "{chain}"
    );
    assert!(chain.contains(&fork_path.display().to_string()), "{chain}");
    assert_eq!(started.runtime.current_instance_id(), original_id);
    assert!(
        started
            .runtime
            .serving()
            .grants()
            .is_granted(&peer, "docs/original.md", now)
            .unwrap(),
        "the original's grants are served again"
    );
    let threads = slot.sent_threads().unwrap();
    assert_eq!(threads.path(), original_path);
    assert!(threads.contains("m-original"));
    assert!(!threads.contains("m-fork"));
    assert_eq!(
        std::fs::read(&fork_path).unwrap(),
        newer,
        "the refused file is left as it was"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork grants file the store cannot read, so a re-key to `fork_id` fails opening
/// the fork's grants.
#[cfg(unix)]
fn write_unreadable_fork_grants(cache_dir: &Path, fork_id: &str) {
    let fork_store = GrantStore::new(cache_dir, fork_id);
    std::fs::create_dir_all(fork_store.path().parent().unwrap()).unwrap();
    std::fs::write(fork_store.path(), "not a grant record\n").unwrap();
}

/// A fork sent-threads list at a version this build does not write, so a re-key to
/// `fork_id` opens the fork's grants and then fails on its threads.
#[cfg(unix)]
fn write_newer_fork_sent_threads(cache_dir: &Path, fork_id: &str) {
    let fork_path = SentThreads::open(cache_dir, fork_id)
        .unwrap()
        .path()
        .to_path_buf();
    std::fs::create_dir_all(fork_path.parent().unwrap()).unwrap();
    std::fs::write(
        &fork_path,
        br#"{"version": 2, "sent": ["m-fork"], "received": []}"#,
    )
    .unwrap();
}

/// A fork card-refusal list that is not JSON, so a re-key to `fork_id` opens the
/// fork's grants and sent-threads list and then fails on its card refusals.
#[cfg(unix)]
fn write_unreadable_fork_card_refusals(cache_dir: &Path, fork_id: &str) {
    let fork_path = card_refusals_path(cache_dir, fork_id);
    std::fs::create_dir_all(fork_path.parent().unwrap()).unwrap();
    std::fs::write(&fork_path, "not a card-refusal list\n").unwrap();
}

#[cfg(unix)]
type WriteRefusingFile = fn(&Path, &str);

/// The fork files a re-key opens that can refuse it: the grants first, then the
/// sent-threads list once the grants were rebound, then the card refusals.
#[cfg(unix)]
const REFUSING_FORK_FILES: [(&str, WriteRefusingFile); 3] = [
    ("grants", write_unreadable_fork_grants),
    ("sent-threads", write_newer_fork_sent_threads),
    ("card-refusals", write_unreadable_fork_card_refusals),
];

/// A re-key refused by the fork's grant store says so first: the outermost message is
/// the sentence telling the user the original is still served, with the store's own
/// error chained beneath it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_grants_refusal_leads_with_the_original_still_served() {
    let started = started_runtime("node-rekey-grants-wording").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    write_unreadable_fork_grants(&cache_dir, &fork_id);

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(started.runtime.current_instance_id()),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap_err();

    let outermost = "The fork's grant store could not be opened, so the session still serves the original instance";
    assert_eq!(err.to_string(), outermost);
    let chain = format!("{err:#}");
    assert!(
        chain
            .strip_prefix(outermost)
            .and_then(|rest| rest.strip_prefix(": "))
            .is_some_and(|cause| !cause.is_empty()),
        "the store's error is chained beneath: {chain}"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A re-key refused by the fork's sent-threads list says so first, with what to do,
/// and serves the very grant store it displaced rather than one reopened from disk.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_sent_threads_refusal_leads_with_the_fix_and_restores_the_same_grants() {
    let started = started_runtime("node-rekey-sent-threads-wording").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let grants_before = started.runtime.serving().grants();
    write_newer_fork_sent_threads(&cache_dir, &fork_id);

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(started.runtime.current_instance_id()),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap_err();

    let outermost = "The fork's sent-threads list could not be opened, so the session still serves the original instance and its grants. Move the fork's sent-threads file named below aside, then fork again.";
    assert_eq!(err.to_string(), outermost);
    let chain = format!("{err:#}");
    assert!(
        chain
            .strip_prefix(outermost)
            .and_then(|rest| rest.strip_prefix(": "))
            .is_some_and(|cause| !cause.is_empty()),
        "the list's error is chained beneath: {chain}"
    );
    assert!(
        Arc::ptr_eq(&grants_before, &started.runtime.serving().grants()),
        "the displaced grant store itself is served again"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A re-key refused by the fork's card-refusal list says so first, with what to do,
/// names the refused file beneath it and leaves that file as it was.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_card_refusals_refusal_leads_with_the_fix() {
    let started = started_runtime("node-rekey-card-refusals-wording").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    write_unreadable_fork_card_refusals(&cache_dir, &fork_id);
    let fork_path = card_refusals_path(&cache_dir, &fork_id);
    let planted = std::fs::read(&fork_path).unwrap();

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(started.runtime.current_instance_id()),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap_err();

    let outermost = "The fork's card-refusal list could not be opened, so the session still serves the original instance, its grants and its sent threads. Move the fork's card-refusals file named below aside, then fork again.";
    assert_eq!(err.to_string(), outermost);
    let chain = format!("{err:#}");
    assert!(
        chain
            .strip_prefix(outermost)
            .and_then(|rest| rest.strip_prefix(": "))
            .is_some_and(|cause| cause.contains(&fork_path.display().to_string())),
        "the list's error, naming the file, is chained beneath: {chain}"
    );
    assert_eq!(
        std::fs::read(&fork_path).unwrap(),
        planted,
        "the refused file is left as it was"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A re-key refused by a fork file puts back the original's pending and inbound
/// stores as they are on disk, not as the slot last held them: a question only the
/// original's pending file holds is open afterwards, and the inbound store is a new
/// one on the original's file that sees what was filed there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_fork_rereads_the_original_pending_and_inbound_from_disk() {
    for (refusing, write_refusing_file) in REFUSING_FORK_FILES {
        let started = started_runtime(&format!("node-rekey-reread-{refusing}")).await;
        let cache_dir = started.runtime.cache_dir().to_path_buf();
        let original_id = started.runtime.current_instance_id();
        let fork_id = fresh_instance_id();
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        let now = SystemTime::now();
        PendingStore::new(&cache_dir, &original_id)
            .upsert(pending("q-on-disk"), now)
            .unwrap();
        assert!(
            !slot.correlations().is_open("q-on-disk"),
            "the slot does not hold the question written behind its back"
        );
        let inbound_before = slot.inbound_store().unwrap();
        InboundStore::new(&cache_dir, &original_id)
            .upsert(inbound_record("in-on-disk"), now)
            .unwrap();
        write_refusing_file(&cache_dir, &fork_id);

        slot.rekey(ForkRekey {
            original_instance_id: Some(original_id.clone()),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap_err();

        assert!(
            slot.correlations().is_open("q-on-disk"),
            "{refusing}: the original's pending file was read again"
        );
        let inbound_after = slot.inbound_store().unwrap();
        assert!(
            !Arc::ptr_eq(&inbound_before, &inbound_after),
            "{refusing}: the inbound store was opened again"
        );
        assert_eq!(
            inbound_after.path(),
            InboundStore::new(&cache_dir, &original_id).path(),
            "{refusing}"
        );
        assert!(
            inbound_after.get("in-on-disk").unwrap().is_some(),
            "{refusing}: the reopened store reads the original's file"
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }
}

/// A re-key refused by a fork file never touches the envoy memory: the original's
/// store stays bound and the fork's store is not pruned, since rebinding it would
/// have pruned it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_fork_keeps_the_original_envoy_memory_and_leaves_the_fork_unpruned() {
    let config = EnvoyMemoryConfig {
        enabled: true,
        ttl_hours: 1,
        ..EnvoyMemoryConfig::default()
    };
    for (refusing, write_refusing_file) in REFUSING_FORK_FILES {
        let started =
            started_runtime_with(&format!("node-rekey-envoy-memory-kept-{refusing}"), |c| {
                c.envoy_memory = config.clone();
            })
            .await;
        let cache_dir = started.runtime.cache_dir().to_path_buf();
        let fork_id = fresh_instance_id();
        let bound_before = started
            .runtime
            .envoy_memory()
            .expect("an enabled store is opened at start");
        let fork_store = EnvoySessions::open(&cache_dir, &fork_id, &config).unwrap();
        fork_store
            .save(
                REMEMBERED_PEER,
                &remembered_from(),
                "stale",
                peer_turns(),
                two_hours_ago(),
            )
            .unwrap();
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        write_refusing_file(&cache_dir, &fork_id);

        slot.rekey(ForkRekey {
            original_instance_id: Some(started.runtime.current_instance_id()),
            fork_instance_id: fork_id,
        })
        .await
        .unwrap_err();

        assert!(
            Arc::ptr_eq(&bound_before, &started.runtime.envoy_memory().unwrap()),
            "{refusing}: the original's store is still the one bound"
        );
        assert!(
            remembered_record(&fork_store, "stale").exists(),
            "{refusing}: the fork's store was never rebound, so never pruned"
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }
}

/// Messages parked for the envoy are filed as left behind by the fork only once a
/// re-key takes: after a refused one the original still serves and they stay parked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_rekey_that_takes_files_the_parked_messages() {
    let started = started_runtime("node-rekey-files-held").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let idle = RecordingIdleSink::new(true);
    slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let message = peer_message(PeerKind::Message, "m-parked", None);
    let received = ReceivedFacts::of(&message);
    slot.envoy_delivery
        .held
        .lock()
        .entry(message.source_identity.clone())
        .or_default()
        .push_back(HeldMessage { message, received });
    slot.envoy_delivery
        .held_count
        .fetch_add(1, Ordering::SeqCst);
    let unreadable_grants_fork = fresh_instance_id();
    write_unreadable_fork_grants(&cache_dir, &unreadable_grants_fork);

    for (refused, original_instance_id, fork_instance_id) in [
        (
            "the wrong original",
            fresh_instance_id(),
            fresh_instance_id(),
        ),
        (
            "an unreadable fork grants file",
            original_id.clone(),
            unreadable_grants_fork,
        ),
    ] {
        slot.rekey(ForkRekey {
            original_instance_id: Some(original_instance_id),
            fork_instance_id,
        })
        .await
        .unwrap_err();

        assert_eq!(
            slot.envoy_delivery.held_count.load(Ordering::SeqCst),
            1,
            "{refused}: still parked"
        );
        assert_eq!(slot.peer_inbox().len(), 0, "{refused}: nothing filed");
    }

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id),
        fork_instance_id: fresh_instance_id(),
    })
    .await
    .unwrap();

    assert_eq!(slot.envoy_delivery.held_count.load(Ordering::SeqCst), 0);
    assert!(slot.envoy_delivery.held.lock().is_empty());
    let (envelopes, _) = slot.peer_inbox().drain();
    assert_eq!(peer_ids(&envelopes), ["m-parked"]);
    assert!(
        idle.texts()
            .iter()
            .any(|text| text.starts_with("the session forked before the envoy could run; ")),
        "{:?}",
        idle.texts()
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A re-key one refused row asks for, with the fork lock it holds until the re-key
/// has been refused.
#[cfg(unix)]
type RefusedRekey = (ForkRekey, Option<InstanceLock>);

#[cfg(unix)]
type RefuseRekey = fn(&Path, &str, &str) -> RefusedRekey;

#[cfg(unix)]
fn rekey_from_to(original_id: &str, fork_id: &str) -> ForkRekey {
    ForkRekey {
        original_instance_id: Some(original_id.to_string()),
        fork_instance_id: fork_id.to_string(),
    }
}

#[cfg(unix)]
fn refused_by_unreadable_fork_grants(
    cache_dir: &Path,
    original_id: &str,
    fork_id: &str,
) -> RefusedRekey {
    write_unreadable_fork_grants(cache_dir, fork_id);
    (rekey_from_to(original_id, fork_id), None)
}

#[cfg(unix)]
fn refused_by_newer_fork_sent_threads(
    cache_dir: &Path,
    original_id: &str,
    fork_id: &str,
) -> RefusedRekey {
    write_newer_fork_sent_threads(cache_dir, fork_id);
    (rekey_from_to(original_id, fork_id), None)
}

#[cfg(unix)]
fn refused_by_unreadable_fork_card_refusals(
    cache_dir: &Path,
    original_id: &str,
    fork_id: &str,
) -> RefusedRekey {
    write_unreadable_fork_card_refusals(cache_dir, fork_id);
    (rekey_from_to(original_id, fork_id), None)
}

#[cfg(unix)]
fn refused_by_the_wrong_original(_: &Path, _: &str, fork_id: &str) -> RefusedRekey {
    (rekey_from_to(&fresh_instance_id(), fork_id), None)
}

#[cfg(unix)]
fn refused_by_the_held_fork_lock(
    cache_dir: &Path,
    original_id: &str,
    fork_id: &str,
) -> RefusedRekey {
    let held = InstanceLock::acquire(cache_dir, fork_id).unwrap();
    (rekey_from_to(original_id, fork_id), Some(held))
}

/// Every step of a re-key that can refuse it: the three fork files, opened before
/// the node re-keys, and the runtime's own re-key after every store was rebound.
#[cfg(unix)]
const REFUSED_REKEYS: [(&str, RefuseRekey); 5] = [
    ("fork grants unreadable", refused_by_unreadable_fork_grants),
    (
        "fork sent-threads newer",
        refused_by_newer_fork_sent_threads,
    ),
    (
        "fork card refusals unreadable",
        refused_by_unreadable_fork_card_refusals,
    ),
    ("wrong original", refused_by_the_wrong_original),
    ("fork lock held", refused_by_the_held_fork_lock),
];

/// Wherever a re-key is refused, the slot is left on the original exactly as it was:
/// the same instance, the very grant store, sent-threads list and envoy memory it
/// served, its card-fetch stops kept in and written to its own card-refusals file,
/// its open questions, its inbound file, and its parked messages still parked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rekey_refused_at_any_step_leaves_the_previous_scope_in_place() {
    use crate::mesh::card_refusals::load_card_refusals;
    use crate::mesh::test_support::derived_sighting;

    let config = EnvoyMemoryConfig {
        enabled: true,
        ttl_hours: 1,
        ..EnvoyMemoryConfig::default()
    };
    for (refused, refuse) in REFUSED_REKEYS {
        let started = started_runtime_with(
            &format!("node-rekey-scope-kept-{}", refused.replace(' ', "-")),
            |c| c.envoy_memory = config.clone(),
        )
        .await;
        let runtime = &started.runtime;
        let cache_dir = runtime.cache_dir().to_path_buf();
        let original_id = runtime.current_instance_id();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        slot.correlations().open(pending("q-original")).unwrap();
        let message = peer_message(PeerKind::Message, "m-parked", None);
        let received = ReceivedFacts::of(&message);
        slot.envoy_delivery
            .held
            .lock()
            .entry(message.source_identity.clone())
            .or_default()
            .push_back(HeldMessage { message, received });
        slot.envoy_delivery
            .held_count
            .fetch_add(1, Ordering::SeqCst);
        let grants_before = runtime.serving().grants();
        let sent_threads_before = runtime.sent_threads();
        let envoy_memory_before = runtime
            .envoy_memory()
            .expect("an enabled store is opened at start");
        let inbound_path_before = slot.inbound_store().unwrap().path().to_path_buf();
        let [stopped_before, stopped_after] = ["before", "after"].map(|when| {
            let sighting = derived_sighting(
                &format!("node-rekey-scope-kept-{}-{when}", refused.replace(' ', "-")),
                None,
            );
            let destination = sighting.destination_hash.clone();
            runtime.peers().observe(sighting, SystemTime::now());
            destination
        });
        let cadence = runtime.card_cadence();
        cadence.refused(&stopped_before);
        let fork_id = fresh_instance_id();
        let fork_refusals = card_refusals_path(&cache_dir, &fork_id);
        let (rekey, held_lock) = refuse(&cache_dir, &original_id, &fork_id);
        let fork_refusals_before = std::fs::read(&fork_refusals).ok();

        slot.rekey(rekey).await.unwrap_err();
        drop(held_lock);
        cadence.refused(&stopped_after);

        assert_eq!(
            runtime.current_instance_id(),
            original_id,
            "{refused}: the original instance is still served"
        );
        assert!(
            cadence.is_refused(&stopped_before) && cadence.is_refused(&stopped_after),
            "{refused}: the original's card-fetch stops are still held"
        );
        assert_eq!(
            load_card_refusals(&card_refusals_path(&cache_dir, &original_id))
                .unwrap()
                .to_vec(),
            [stopped_before.clone(), stopped_after.clone()],
            "{refused}: a stop recorded after the refusal is written to the original's file"
        );
        assert_eq!(
            std::fs::read(&fork_refusals).ok(),
            fork_refusals_before,
            "{refused}: the fork's card-refusals file is not written"
        );
        assert!(
            Arc::ptr_eq(&grants_before, &runtime.serving().grants()),
            "{refused}: the original's grant store itself is served"
        );
        assert!(
            Arc::ptr_eq(&sent_threads_before, &runtime.sent_threads()),
            "{refused}: the original's sent-threads list itself records"
        );
        assert!(
            Arc::ptr_eq(&envoy_memory_before, &runtime.envoy_memory().unwrap()),
            "{refused}: the original's envoy memory itself is bound"
        );
        assert!(
            slot.correlations().is_open("q-original"),
            "{refused}: the original's question is still open"
        );
        assert_eq!(
            slot.inbound_store().unwrap().path(),
            inbound_path_before,
            "{refused}: the inbound store is the original's file"
        );
        assert_eq!(
            slot.envoy_delivery.held_count.load(Ordering::SeqCst),
            1,
            "{refused}: still parked"
        );
        assert_eq!(slot.peer_inbox().len(), 0, "{refused}: nothing filed");
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }
}

/// The fork's grant store is opened at its own reading of the clock, taken when the
/// grants are rebound, not the `now` the sweep and the carries share.
#[test]
fn the_rekey_opens_the_fork_grants_at_its_own_reading_of_the_clock() {
    let code = node_module_code();
    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let carrying: Vec<source_scan::Function> =
        source_scan::function_definitions_named("rekey", &roots)
            .into_iter()
            .filter(|rekey| rekey.text.contains("adopt_from("))
            .collect();
    assert_eq!(
        carrying.len(),
        1,
        "exactly one `rekey` in the node carries the inbound rows"
    );
    let (_, after) = carrying[0]
        .text
        .split_once("rebind_grants(")
        .expect("the re-key rebinds the grants");
    let arguments = macro_arguments(after);

    assert!(
        arguments.contains("SystemTime::now()"),
        "the grants are opened at a fresh reading: {arguments}"
    );
    assert!(
        !arguments
            .split(',')
            .any(|argument| argument.trim() == "now"),
        "the grants are not opened at the shared reading: {arguments}"
    );
}

/// A refused re-key puts the original's stores back only after its pending and
/// inbound stores were re-read from disk, and does so from one place: the rollback.
/// The stores go back in the order the fork rebind took them.
#[test]
fn a_refused_rekey_restores_the_stores_once_after_the_questions_are_reread() {
    let code = node_module_code();
    let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
    let only = |name: &str, marker: &str| {
        let mut found: Vec<source_scan::Function> =
            source_scan::function_definitions_named(name, &roots)
                .into_iter()
                .filter(|function| function.text.contains(marker))
                .collect();
        assert_eq!(found.len(), 1, "exactly one `{name}` holding `{marker}`");
        found.remove(0).text
    };
    let rekey = only("rekey", "adopt_from(");
    let roll_back = only("roll_back_rekey", "open_questions()");
    let restore = only("restore", "self.envoy_memory.take()");

    let at = |body: &str, needle: &str| {
        body.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` is in:\n{body}"))
    };
    let reread = at(&roll_back, ".open_questions()");
    let adopt = at(&roll_back, ".adopt(");
    let inbound = at(&roll_back, "inbound.lock()");
    let put_back = at(&roll_back, ".restore()");
    assert!(
        reread < adopt && adopt < inbound && inbound < put_back,
        "the stores are put back after the original's questions are re-read and adopted:\n{roll_back}"
    );
    assert_eq!(
        rekey.matches(".restore()").count(),
        0,
        "the re-key leaves putting the stores back to its rollback:\n{rekey}"
    );
    assert_eq!(
        roll_back.matches(".restore()").count(),
        1,
        "the rollback puts the stores back once:\n{roll_back}"
    );
    let grants = at(&restore, "self.grants.take()");
    let sent_threads = at(&restore, "self.sent_threads.take()");
    let card_cadence = at(&restore, "self.card_cadence.take()");
    let envoy_memory = at(&restore, "self.envoy_memory.take()");
    assert!(
        grants < sent_threads && sent_threads < card_cadence && card_cadence < envoy_memory,
        "grants, then sent threads, then card refusals, then envoy memory go back:\n{restore}"
    );
    let rebind_grants = at(&rekey, ".rebind_grants(");
    let rebind_sent_threads = at(&rekey, ".rebind_sent_threads()");
    let rebind_card_cadence = at(&rekey, ".rebind_card_cadence(");
    let rebind_envoy_memory = at(&rekey, ".rebind_envoy_memory()");
    assert!(
        rebind_grants < rebind_sent_threads
            && rebind_sent_threads < rebind_card_cadence
            && rebind_card_cadence < rebind_envoy_memory,
        "grants, then sent threads, then card refusals, then envoy memory are rebound:\n{rekey}"
    );
}

/// After a re-key the tools read the fork's own sent-threads list: a thread in the
/// fork's file is known, one the original sent is not, and a new send records into
/// the fork's file. The original's list stays on disk for a resume of the original.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_sent_threads_list_to_the_fork_instance() {
    let started = started_runtime("node-rekey-sent-threads").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.remember_sent_thread("m-original");
    let fork_path = SentThreads::open(&cache_dir, &fork_id)
        .unwrap()
        .path()
        .to_path_buf();
    std::fs::create_dir_all(fork_path.parent().unwrap()).unwrap();
    std::fs::write(
        &fork_path,
        br#"{"version": 1, "sent": ["m-fork"], "received": ["t-fork"]}"#,
    )
    .unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    let threads = slot.sent_threads().unwrap();
    assert_eq!(threads.path(), fork_path);
    assert!(threads.contains("m-fork"));
    assert!(threads.contains("t-fork"));
    assert!(
        !threads.contains("m-original"),
        "a fork continues only its own threads"
    );
    slot.remember_sent_thread("m-new");
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&fork_path).unwrap()).unwrap();
    assert_eq!(written["sent"], serde_json::json!(["m-fork", "m-new"]));
    assert!(
        SentThreads::open(&cache_dir, &original_id)
            .unwrap()
            .contains("m-original"),
        "the original's own list is kept for its resume"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A fork with no list of its own on disk starts empty: it continues none of the
/// original's threads until it sends or receives one itself.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_starts_with_an_empty_sent_threads_list() {
    let started = started_runtime("node-rekey-sent-threads-empty").await;
    let original_id = started.runtime.current_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.remember_sent_thread("m-original");
    slot.remember_received_thread("t-original");

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id),
        fork_instance_id: fresh_instance_id(),
    })
    .await
    .unwrap();

    let threads = slot.sent_threads().unwrap();
    assert!(!threads.contains("m-original"));
    assert!(!threads.contains("t-original"));
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A re-key the node itself refuses, after the fork's list was already bound, puts
/// the original's own list back: the same handle, still answering the original's
/// threads.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_rekey_puts_back_the_original_sent_threads_list() {
    let started = started_runtime("node-rekey-sent-threads-rollback").await;
    let original_id = started.runtime.current_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    slot.remember_sent_thread("m-original");
    let before = slot.sent_threads().unwrap();

    slot.rekey(ForkRekey {
        original_instance_id: Some(fresh_instance_id()),
        fork_instance_id: fresh_instance_id(),
    })
    .await
    .unwrap_err();

    let after = slot.sent_threads().unwrap();
    assert!(
        Arc::ptr_eq(&before, &after),
        "the displaced list itself is put back"
    );
    assert!(after.contains("m-original"));
    assert_eq!(started.runtime.current_instance_id(), original_id);
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A thread the list cannot write is warned about with the remedy and no hash, and
/// is still continuable from memory until the node stops.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_thread_that_cannot_be_written_is_warned_about_and_kept_in_memory() {
    use crate::testing::{install_log_collector, warn_snapshot};
    use std::os::unix::fs::PermissionsExt;

    install_log_collector();
    let started = started_runtime("node-sent-threads-unwritable").await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let dir = started.runtime.cache_dir().join("mesh");
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    let set_mode =
        |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o500);
    let probe = dir.join("writable-probe");
    if std::fs::write(&probe, b"").is_ok() {
        // Root writes anywhere; nothing to show here.
        std::fs::remove_file(&probe).unwrap();
        set_mode(mode);
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
        return;
    }

    slot.remember_sent_thread("m-unwritten");
    set_mode(mode);

    assert!(slot.sent_threads().unwrap().contains("m-unwritten"));
    let file = dir
        .join(format!(
            "sent-threads-{}.json",
            started.runtime.current_instance_id()
        ))
        .display()
        .to_string();
    let warns = warn_snapshot();
    let warned = warns
        .iter()
        .find(|message| {
            message.starts_with(
                "Mesh sent-threads list could not be written, so the thread just sent or received can be continued only until the node stops. Check the permissions and free space of the mesh cache directory; the error says which file: ",
            ) && message.contains(&dir.display().to_string())
                && !message.contains(&file)
        })
        .unwrap_or_else(|| panic!("no unwritable-list warning; captured: {warns:#?}"));
    assert!(
        !warned.contains(&started.runtime.current_instance_id()),
        "{warned}"
    );
    assert!(!warned.contains(started.runtime.fingerprint()), "{warned}");
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
fn deliver_peer_notes_name_the_sending_instance_never_the_peers_own_id() {
    let slot = MeshSlot::default();
    let message = PeerMessage::new(RawPeerMessage {
        source_identity: hex_lower(&PEER_IDENTITY),
        source_destination: hex_lower(&PEER_INSTANCE),
        content: "hello".to_string(),
        message_id: format!("\u{1b}[2J{}", "i".repeat(PEER_ID_MAX_CHARS + 5)),
        ..RawPeerMessage::fixture()
    });

    slot.deliver_peer(message);

    let notes = slot.take_model_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].id().unwrap(),
        format!("peer:{}", &hex_lower(&PEER_INSTANCE)[..8])
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_nodes_exchange_announces_over_tcp() {
    let port = closed_port().await;
    let node_b = Transport::new(transport_config(
        "b",
        &TransportIdentity::new_from_rand(OsRng),
        false,
    ));
    let server = TcpServer::new(format!("127.0.0.1:{port}"), node_b.iface_manager());
    let server_status = server.runtime_status_handle();
    let server_iface = node_b
        .iface_manager()
        .lock()
        .await
        .spawn(server, TcpServer::spawn);
    wait_until("node B to listen", || {
        server_status.to_json()["listener_state"].as_str() == Some("listening")
    })
    .await;
    let mut b_announces = node_b.recv_announces().await;

    let TestNodeHandle {
        tmp: _tmp,
        session: _session,
        runtime: node_a,
        ..
    } = TestNode::new("node-interop")
        .rnsd_port(port)
        .adjust(|config| config.display_name = Some("Alex".to_string()))
        .start()
        .await;
    let a_hash = node_a.destination_hash().await;

    let event = timeout(INTEROP_TIMEOUT, b_announces.recv())
        .await
        .expect("node B must hear node A's start announce")
        .unwrap();
    assert_eq!(
        event
            .destination
            .lock()
            .await
            .desc
            .address_hash
            .to_hex_string(),
        a_hash
    );
    assert_eq!(
        AnnounceAppData::decode(event.app_data.as_slice()),
        Some(AnnounceAppData {
            version: 1,
            display_name: Some("Alex".to_string()),
        })
    );

    let b_name = session_destination_name(&fresh_instance_id());
    let b_dest = node_b
        .add_destination(TransportIdentity::new_from_rand(OsRng), b_name)
        .await;
    let (b_hash, b_identity_hash) = {
        let desc = &b_dest.lock().await.desc;
        (
            desc.address_hash.to_hex_string(),
            desc.identity.address_hash.to_hex_string(),
        )
    };
    let b_app_data = AnnounceAppData {
        version: 1,
        display_name: Some("Bea".to_string()),
    }
    .encode()
    .unwrap();
    let packet = b_dest
        .lock()
        .await
        .announce(OsRng, Some(&b_app_data))
        .unwrap();
    node_b.send_packet(packet).await;

    let peers = node_a.peers();
    wait_until("node A to file node B as a peer", || {
        peers
            .snapshot()
            .iter()
            .any(|peer| peer.destination_hash == b_hash)
    })
    .await;
    let snapshot = peers.snapshot();
    let bea = snapshot
        .iter()
        .find(|peer| peer.destination_hash == b_hash)
        .unwrap();
    assert_eq!(bea.display_name.as_deref(), Some("Bea"));
    assert_eq!(bea.protocol_version, 1);
    assert_eq!(bea.name_hash, hex_lower(b_name.as_name_hash_slice()));
    assert_eq!(bea.identity_hash, b_identity_hash);
    assert!(
        !snapshot.iter().any(|peer| peer.destination_hash == a_hash),
        "a node must not file its own announce as a peer"
    );

    let slot = Arc::new(MeshSlot::default());
    slot.install(node_a).unwrap();
    assert!(slot.stop().await.unwrap());
    node_b
        .iface_manager()
        .lock()
        .await
        .stop_interface(server_iface);
    drop(node_b);
}

/// The debug lines logged after `mark` that report a link to `destination_hex` coming
/// up: `open_link` names the truncated hash, so the filter is this test's own.
#[cfg(unix)]
fn links_opened_since(mark: usize, destination_hex: &str) -> Vec<String> {
    let needle = format!("to destination {} is active", short(destination_hex));
    debug_snapshot()
        .into_iter()
        .skip(mark)
        .filter(|line| line.contains(&needle))
        .collect()
}

/// A peer the announce called compatible refuses this node's version over the wire:
/// the refusal comes back typed, the peer is marked, and the next send stops at the
/// table without a link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_refusing_our_protocol_version_is_marked_incompatible() {
    use crate::mesh::message::SendError;
    use crate::mesh::trust::TrustOptions;

    install_log_collector();
    let stub = PeerStub::listen("node-version-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-version-refused", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    assert_eq!(
        peers.get(&to).unwrap().compatibility,
        Compatibility::Compatible
    );
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let desc = runtime.resolve_destination(&to).await.unwrap();
    let newer = MESH_PROTOCOL_VERSION + 1;
    let mut envelope = runtime.envelope(rmpv::Value::Nil).await;
    envelope.version = newer;

    let err = runtime
        .request_envelope(
            &desc,
            STATUS_PATH,
            envelope,
            RequestOptions::default(),
            true,
        )
        .await
        .unwrap_err();

    assert_eq!(
        err,
        RequestError::UnsupportedVersion {
            found: Some(newer),
            min: MESH_PROTOCOL_MIN_SUPPORTED,
            max: MESH_PROTOCOL_VERSION,
        }
    );
    assert_eq!(
        peers.get(&to).unwrap().compatibility,
        Compatibility::Incompatible {
            found: MESH_PROTOCOL_VERSION
        }
    );

    let mark = debug_snapshot().len();
    let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();
    let err = runtime.send_peer(&to, &message).await.unwrap_err();

    assert_eq!(
        err,
        SendError::IncompatibleVersion {
            destination: to.clone(),
            found: Some(MESH_PROTOCOL_VERSION),
            min: MESH_PROTOCOL_MIN_SUPPORTED,
            max: MESH_PROTOCOL_VERSION,
        }
    );
    let links = links_opened_since(mark, &to);
    assert!(
        links.is_empty(),
        "a marked peer is never linked to: {links:?}"
    );
    assert!(stub.seen().is_empty());
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// An announce at a version this node does not speak is filed like any other, marked
/// incompatible, and a send to it is refused at the table without a link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_incompatible_announce_is_recorded_but_refused_outbound() {
    use crate::mesh::message::SendError;
    use crate::mesh::trust::TrustOptions;

    install_log_collector();
    let newer = MESH_PROTOCOL_VERSION + 1;
    let app_data = AnnounceAppData {
        version: newer,
        display_name: Some("Newer".to_string()),
    }
    .encode()
    .unwrap();
    let now = SystemTime::now();
    let tmp = TempDir::new("node-incompatible-announce");
    let table = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let hash = "ab".repeat(16);

    let change = record_announce(
        &table,
        AnnouncedDestination::without_key(hash.clone(), "cd".repeat(16), "ef".repeat(10)),
        &app_data,
        1,
        now,
    );

    assert_eq!(change.map(|filed| filed.change), Some(PeerChange::Added));
    let record = table.get(&hash).unwrap();
    assert_eq!(record.protocol_version, newer);
    assert_eq!(
        record.compatibility,
        Compatibility::Incompatible { found: newer }
    );
    assert_eq!(
        record.compatibility_line().as_deref(),
        Some("incompatible: speaks protocol 2, this Coyote supports 1..=1")
    );
    let expected = format!(
        "Mesh peer {} is incompatible: it speaks protocol {newer}, this Coyote supports 1..=1",
        &hash[..8]
    );
    assert!(
        debug_snapshot().iter().any(|line| line == &expected),
        "expected {expected:?} in {:#?}",
        debug_snapshot()
    );

    // The stub announces at the current version so the transport learns a path to it;
    // the same announce at the newer version is then what the runtime's table says.
    let stub = PeerStub::listen("node-incompatible-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-incompatible-outbound", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    let filed = peers.get(&to).unwrap();
    assert_eq!(
        record_announce(
            peers.as_ref(),
            AnnouncedDestination::without_key(to.clone(), filed.identity_hash, filed.name_hash),
            &app_data,
            1,
            SystemTime::now(),
        )
        .map(|filed| filed.change),
        Some(PeerChange::Refreshed)
    );
    assert_eq!(
        peers.get(&to).unwrap().compatibility,
        Compatibility::Incompatible { found: newer }
    );
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();

    let mark = debug_snapshot().len();
    let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();
    let err = runtime.send_peer(&to, &message).await.unwrap_err();

    assert_eq!(
        err,
        SendError::IncompatibleVersion {
            destination: to.clone(),
            found: Some(newer),
            min: MESH_PROTOCOL_MIN_SUPPORTED,
            max: MESH_PROTOCOL_VERSION,
        }
    );
    let links = links_opened_since(mark, &to);
    assert!(
        links.is_empty(),
        "an incompatible peer is never linked to: {links:?}"
    );
    assert!(stub.seen().is_empty());
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

fn compatible_peer_table(tag: &str) -> (TempDir, PeerTable, String) {
    let tmp = TempDir::new(tag);
    let now = SystemTime::now();
    let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
    let hash = "ab".repeat(16);
    peers.observe(
        PeerSighting {
            destination_hash: hash.clone(),
            identity_hash: "cd".repeat(16),
            name_hash: "ef".repeat(10),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
        },
        now,
    );
    (tmp, peers, hash)
}

/// Only a refusal whose window is consistent and excludes the version this node sent
/// marks the peer, and it is marked with the peer's `max`; an inverted or containing
/// window, and any other outcome, leave the record alone.
#[test]
fn version_refusal_marks_only_a_consistent_window_that_excludes_our_version() {
    let refusal = |min, max| {
        Err(RequestError::UnsupportedVersion {
            found: Some(2),
            min,
            max,
        })
    };

    let (_tmp, peers, hash) = compatible_peer_table("node-refusal-excluding");
    note_version_refusal(&peers, &hash, STATUS_PATH, 1, &refusal(2, 3));
    assert_eq!(
        peers.get(&hash).unwrap().compatibility,
        Compatibility::Incompatible { found: 3 }
    );

    let (_tmp, peers, hash) = compatible_peer_table("node-refusal-inverted");
    note_version_refusal(&peers, &hash, STATUS_PATH, 1, &refusal(3, 2));
    assert_eq!(
        peers.get(&hash).unwrap().compatibility,
        Compatibility::Compatible
    );

    let (_tmp, peers, hash) = compatible_peer_table("node-refusal-containing");
    note_version_refusal(&peers, &hash, STATUS_PATH, 1, &refusal(1, 2));
    assert_eq!(
        peers.get(&hash).unwrap().compatibility,
        Compatibility::Compatible
    );

    let (_tmp, peers, hash) = compatible_peer_table("node-refusal-other");
    note_version_refusal(
        &peers,
        &hash,
        STATUS_PATH,
        1,
        &Err(RequestError::Timeout {
            path: STATUS_PATH.to_string(),
            after: Duration::from_secs(1),
        }),
    );
    note_version_refusal(
        &peers,
        &hash,
        STATUS_PATH,
        1,
        &Err(RequestError::NotRunning),
    );
    assert_eq!(
        peers.get(&hash).unwrap().compatibility,
        Compatibility::Compatible
    );
}

/// A link retried right after a path request that still did not come up never says
/// a recently heard session may have left; a row that said it left keeps today's
/// wording instead of the far-session one.
#[test]
fn a_retried_link_says_may_have_left_only_for_a_row_that_left() {
    use crate::mesh::peers::FarewellTime;

    let (_tmp, peers, hash) = compatible_peer_table("node-link-outcome-retried");
    let now = SystemTime::now();
    let retried = || {
        Err(RequestError::LinkActivationTimeout {
            path: STATUS_PATH.to_string(),
            after: Duration::from_secs(13),
            recently_seen: false,
            retried_to: Some("Ann / laptop".to_string()),
        })
    };
    let outcome = note_recently_seen(&peers, &hash, retried(), now);
    assert!(
        matches!(
            &outcome,
            Err(RequestError::LinkActivationTimeout {
                recently_seen: false,
                retried_to: Some(_),
                ..
            })
        ),
        "{outcome:?}"
    );

    peers.mark_left(&hash, FarewellTime::Arrived(now + Duration::from_secs(1)));
    let outcome = note_recently_seen(&peers, &hash, retried(), now);
    assert!(
        matches!(
            &outcome,
            Err(RequestError::LinkActivationTimeout {
                recently_seen: true,
                retried_to: None,
                ..
            })
        ),
        "{outcome:?}"
    );
}

/// A farewell over a link whose fields break a cap loses them on receipt, so it is an
/// ordinary bulletin and the allowed-request hook lifts the sender's left mark; one
/// within the caps is presence and leaves the mark.
#[test]
fn a_link_farewell_over_the_field_caps_lifts_the_left_mark() {
    use crate::mesh::message::{
        OutboundPeer, PEER_FIELDS_MAX_BYTES, PEER_FIELDS_MAX_DEPTH, farewell_message,
    };
    use crate::mesh::peers::FarewellTime;

    let deep = (0..PEER_FIELDS_MAX_DEPTH).fold(
        serde_json::json!("leaf"),
        |inner, _| serde_json::json!({ "n": inner }),
    );
    let cases = [
        (
            "too large",
            serde_json::json!({
                "presence": "leaving",
                "pad": "x".repeat(PEER_FIELDS_MAX_BYTES),
            }),
            false,
        ),
        (
            "too deep",
            serde_json::json!({ "presence": "leaving", "deep": deep }),
            false,
        ),
        ("within", serde_json::json!({ "presence": "leaving" }), true),
    ];
    for (case, fields, still_left) in cases {
        let (_tmp, peers, hash) = compatible_peer_table(&format!("node-hook-farewell-{case}"));
        let peers = Arc::new(peers);
        assert_eq!(
            peers.mark_left(
                &hash,
                FarewellTime::Arrived(SystemTime::now() + Duration::from_secs(1))
            ),
            LeftMark::Marked,
            "{case}"
        );
        let farewell = OutboundPeer {
            fields: Some(fields),
            ..farewell_message().unwrap()
        };
        let body = to_request_body(&farewell, unix_now());
        AllowedRequestHook {
            peers: peers.clone(),
            runtime: Weak::new(),
        }
        .allowed(
            &AddressHash::new_from_hex_string(&hash).unwrap(),
            PathHash::of(MESSAGE_PATH),
            &body,
            &crate::mesh::test_support::packed(&body),
        );
        assert_eq!(
            peers.get(&hash).unwrap().left_at.is_some(),
            still_left,
            "{case}"
        );
    }
}

/// A farewell whose fields fit the cap only once re-encoded, here because an int was
/// sent as a uint32, is measured as sent by the allowed-request hook as by the
/// `/message` handler: both read it as an ordinary bulletin, so the hook lifts the
/// sender's left mark and the handler files it. Sent minimally, the same fields are a
/// farewell to both.
#[tokio::test]
async fn a_link_farewell_over_the_field_cap_only_as_sent_is_a_bulletin_to_hook_and_handler() {
    use crate::mesh::message::{
        OutboundPeer, PEER_FIELDS_MAX_BYTES, PRESENCE_LEAVING, farewell_message,
    };
    use crate::mesh::peers::FarewellTime;
    use crate::mesh::test_support::packed;

    let farewell_padded = |pad: usize| OutboundPeer {
        fields: Some(serde_json::json!({
            "presence": PRESENCE_LEAVING,
            "n": 5,
            "pad": "x".repeat(pad),
        })),
        ..farewell_message().unwrap()
    };
    let fields_of = |body: &rmpv::Value| {
        body.as_map()
            .unwrap()
            .iter()
            .find(|(key, _)| key.as_str() == Some("fields"))
            .map(|(_, value)| packed(value))
            .unwrap()
    };
    let overhead = fields_of(&to_request_body(&farewell_padded(1_000), unix_now())).len() - 1_000;
    let farewell = farewell_padded(PEER_FIELDS_MAX_BYTES - overhead);
    let body = to_request_body(&farewell, unix_now());
    let minimal_body = packed(&body);
    let minimal_fields = fields_of(&body);
    assert_eq!(minimal_fields.len(), PEER_FIELDS_MAX_BYTES);

    let splice = |haystack: &[u8], needle: &[u8], with: &[u8]| {
        let at = haystack
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        [&haystack[..at], with, &haystack[at + needle.len()..]].concat()
    };
    let wide_fields = splice(
        &minimal_fields,
        &[0xa1, b'n', 0x05],
        &[0xa1, b'n', 0xce, 0, 0, 0, 5],
    );
    let wide_body = splice(&minimal_body, &minimal_fields, &wide_fields);
    assert_eq!(
        rmpv::decode::read_value(&mut wide_body.as_slice()).unwrap(),
        body,
        "the uint32 decodes to the same body"
    );

    for (case, body_bytes, is_farewell) in [
        ("non-minimal, over the cap as sent", wide_body, false),
        ("minimal, at the cap", minimal_body, true),
    ] {
        let (_tmp, peers, hash) = compatible_peer_table("node-hook-farewell-as-sent");
        let peers = Arc::new(peers);
        assert_eq!(
            peers.mark_left(
                &hash,
                FarewellTime::Arrived(SystemTime::now() + Duration::from_secs(1))
            ),
            LeftMark::Marked,
            "{case}"
        );
        let destination = AddressHash::new_from_hex_string(&hash).unwrap();
        AllowedRequestHook {
            peers: peers.clone(),
            runtime: Weak::new(),
        }
        .allowed(&destination, PathHash::of(MESSAGE_PATH), &body, &body_bytes);
        assert_eq!(
            peers.get(&hash).unwrap().left_at.is_some(),
            is_farewell,
            "{case}: the hook"
        );

        let slot = Arc::new(MeshSlot::default());
        let handler = PeerMessageHandler::new(Arc::downgrade(&slot) as Weak<dyn PeerSurface>);
        let reply = handler
            .handle(AdmittedRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: *TransportIdentity::new_from_rand(OsRng).as_identity(),
                destination_hash: destination,
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(MESSAGE_PATH),
                body: body.clone(),
                body_bytes,
            })
            .await;
        match reply {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &farewell.id), "{case}: {value}")
            }
            Reply::Code(code) => panic!("{case}: refused with {code:?}"),
            Reply::Silent => panic!("{case}: not acknowledged"),
        }
        let (filed, _) = slot.peer_inbox().drain();
        assert_eq!(
            peer_ids(&filed),
            if is_farewell {
                vec![]
            } else {
                vec![farewell.id.as_str()]
            },
            "{case}: the handler"
        );
    }
}

/// A link that never came up says the peer may have left when it was heard within the
/// stale window, and says nothing more once the row is stale.
#[test]
fn a_failed_link_says_the_peer_may_have_left_only_while_its_row_is_fresh() {
    let (_tmp, peers, hash) = compatible_peer_table("node-link-outcome");
    let now = SystemTime::now();
    let never_linked = || {
        Err(RequestError::LinkActivationTimeout {
            path: STATUS_PATH.to_string(),
            after: Duration::from_secs(10),
            recently_seen: false,
            retried_to: None,
        })
    };

    let outcome = note_recently_seen(&peers, &hash, never_linked(), now);
    assert!(
        matches!(
            outcome,
            Err(RequestError::LinkActivationTimeout {
                recently_seen: true,
                ..
            })
        ),
        "{outcome:?}"
    );
    let later = now + PEER_STALE_AFTER;
    let outcome = note_recently_seen(&peers, &hash, never_linked(), later);
    assert!(
        matches!(
            outcome,
            Err(RequestError::LinkActivationTimeout {
                recently_seen: false,
                ..
            })
        ),
        "a stale row says nothing more: {outcome:?}"
    );
}

/// A stub filed as compatible, then marked incompatible in the table as a wire refusal
/// would, with a link mark taken after the marking. The temp dir comes back with them:
/// dropping it removes the node's `trust.yaml`, and a vanished trust file trusts nobody.
#[cfg(unix)]
async fn marked_incompatible_stub(
    tag: &str,
) -> (
    PeerStub,
    Arc<MeshRuntime>,
    Arc<MeshSlot>,
    DestinationDesc,
    String,
    usize,
    TempDir,
) {
    marked_incompatible_stub_with(tag, |_| {}).await
}

/// `marked_incompatible_stub` with the node's config adjusted first.
#[cfg(unix)]
async fn marked_incompatible_stub_with(
    tag: &str,
    adjust: impl FnOnce(&mut MeshConfig),
) -> (
    PeerStub,
    Arc<MeshRuntime>,
    Arc<MeshSlot>,
    DestinationDesc,
    String,
    usize,
    TempDir,
) {
    use crate::mesh::trust::TrustOptions;

    install_log_collector();
    let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
    let StartedRuntime { runtime, tmp, .. } =
        started_runtime_on_with(tag, stub.port(), adjust).await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;
    let desc = runtime.resolve_destination(&to).await.unwrap();
    peers.mark_incompatible(&to, 7);
    let mark = debug_snapshot().len();
    (stub, runtime, slot, desc, to, mark, tmp)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knock_with_stops_at_a_peer_already_marked_incompatible() {
    let (stub, runtime, slot, desc, to, mark, _tmp) =
        marked_incompatible_stub("node-knock-incompatible").await;

    let err = runtime
        .knock_with(
            &desc,
            &KnockIntro::new("hi").unwrap(),
            KnockOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        err,
        KnockError::Direct(RequestError::UnsupportedVersion {
            found: Some(7),
            min: MESH_PROTOCOL_MIN_SUPPORTED,
            max: MESH_PROTOCOL_VERSION,
        })
    );
    let links = links_opened_since(mark, &to);
    assert!(
        links.is_empty(),
        "a marked peer is never knocked over a link: {links:?}"
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_status_with_stops_at_a_peer_already_marked_incompatible() {
    use crate::mesh::card::StatusError;

    let (stub, runtime, slot, desc, to, mark, _tmp) =
        marked_incompatible_stub("node-status-incompatible").await;

    let err = runtime
        .request_status_with(&desc, RequestOptions::default())
        .await
        .unwrap_err();

    assert_eq!(
        err,
        StatusError::Transport(RequestError::UnsupportedVersion {
            found: Some(7),
            min: MESH_PROTOCOL_MIN_SUPPORTED,
            max: MESH_PROTOCOL_VERSION,
        })
    );
    let links = links_opened_since(mark, &to);
    assert!(
        links.is_empty(),
        "a marked peer is never asked for status over a link: {links:?}"
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// The deadlines `path` hands the client when driven once against a node whose
/// `mesh.request_timeout_secs` / `mesh.link_timeout_secs` are `timers`. The peer is
/// marked incompatible, so every request is recorded and refused before a link opens.
#[cfg(unix)]
async fn deadlines_handed_to(
    tag: &str,
    timers: (Option<u64>, Option<u64>),
    path: &str,
) -> RequestOptions {
    let (stub, runtime, slot, desc, to, _, _tmp) = marked_incompatible_stub_with(tag, |config| {
        config.request_timeout_secs = timers.0;
        config.link_timeout_secs = timers.1;
    })
    .await;
    drive(&runtime, &slot, Route::unasked(desc), &to, path).await;
    let recorded = runtime.requests_made();
    let options = recorded
        .iter()
        .find(|(made, _)| made == path)
        .map(|(_, options)| *options)
        .unwrap_or_else(|| panic!("{path} made no request: {recorded:?}"));
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
    options
}

/// Makes one request on `path` through the entry point a caller of the runtime uses,
/// over `route`, so the recorded options are the ones that entry point chose.
#[cfg(unix)]
async fn drive(
    runtime: &Arc<MeshRuntime>,
    slot: &Arc<MeshSlot>,
    route: Route,
    to: &str,
    path: &str,
) {
    match path {
        MESSAGE_PATH => {
            let message = OutboundPeer::new(PeerKind::Message, "hi", None, None, None).unwrap();
            runtime.send_peer(to, &message).await.unwrap_err();
        }
        KNOCK_PATH => {
            runtime
                .knock(route, &KnockIntro::new("hi").unwrap())
                .await
                .unwrap_err();
        }
        LIST_PATH => {
            runtime.list_shares(route, None, None).await.unwrap_err();
        }
        ACCESS_PATH => {
            let trusted = runtime
                .trusted_contact(to, &runtime.listed_peer(to).unwrap())
                .unwrap();
            slot.request_access(
                to,
                &["docs/a.md".to_string()],
                "",
                Some((trusted, route)),
                SentBy::Human,
            )
            .await
            .unwrap_err();
        }
        STATUS_PATH => {
            runtime.request_status(route).await.unwrap_err();
        }
        FETCH_PATH => {
            runtime
                .fetch_file(route, "docs/a.md", None)
                .await
                .unwrap_err();
        }
        other => panic!("no driver for {other}"),
    }
}

#[cfg(unix)]
const RAISED_TIMERS: (Option<u64>, Option<u64>) = (Some(90), Some(45));
#[cfg(unix)]
const RAISED: RequestOptions = RequestOptions {
    request_timeout: Duration::from_secs(90),
    link_timeout: Duration::from_secs(45),
    path_requested: false,
    foreground: false,
    first_contact: false,
};

/// With both timers unset every path hands the client its own constants: 15 s / 10 s
/// on the four peer paths, 30 s / 10 s on `/status`, 120 s / 10 s on `/fetch`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unset_timers_leave_every_paths_own_deadlines() {
    let (stub, runtime, slot, desc, to, _, _tmp) =
        marked_incompatible_stub("node-timers-unset").await;
    for path in [
        MESSAGE_PATH,
        KNOCK_PATH,
        LIST_PATH,
        ACCESS_PATH,
        STATUS_PATH,
        FETCH_PATH,
    ] {
        drive(&runtime, &slot, Route::unasked(desc), &to, path).await;
    }

    let peer = RequestOptions {
        request_timeout: Duration::from_secs(15),
        link_timeout: Duration::from_secs(10),
        path_requested: false,
        foreground: false,
        first_contact: false,
    };
    assert_eq!(
        runtime.requests_made(),
        vec![
            (MESSAGE_PATH.to_string(), peer),
            (KNOCK_PATH.to_string(), peer),
            (LIST_PATH.to_string(), peer),
            (ACCESS_PATH.to_string(), peer),
            (
                STATUS_PATH.to_string(),
                RequestOptions {
                    request_timeout: Duration::from_secs(30),
                    link_timeout: Duration::from_secs(10),
                    path_requested: false,
                    foreground: false,
                    first_contact: false,
                }
            ),
            (
                FETCH_PATH.to_string(),
                RequestOptions {
                    request_timeout: Duration::from_secs(120),
                    link_timeout: Duration::from_secs(10),
                    path_requested: false,
                    foreground: false,
                    first_contact: false,
                }
            ),
        ]
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// A route whose resolve already sent a path request reaches the request options of
/// every verb that takes a route, so none of their links asks a second time.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_that_asked_for_its_path_reaches_every_verbs_request_options() {
    let (stub, runtime, slot, desc, to, _, _tmp) =
        marked_incompatible_stub("node-route-asked").await;
    let asked = Route {
        desc,
        path_requested: true,
        foreground: false,
        first_contact: false,
    };
    let paths = [KNOCK_PATH, LIST_PATH, ACCESS_PATH, STATUS_PATH, FETCH_PATH];
    for path in paths {
        drive(&runtime, &slot, asked, &to, path).await;
    }

    let recorded = runtime.requests_made();
    assert_eq!(
        recorded
            .iter()
            .map(|(made, _)| made.as_str())
            .collect::<Vec<_>>(),
        paths,
        "{recorded:?}"
    );
    for (path, options) in &recorded {
        assert!(
            options.path_requested,
            "{path} dropped the route's path request: {options:?}"
        );
    }
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_deadlines_come_from_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-message", RAISED_TIMERS, MESSAGE_PATH).await,
        RAISED
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knock_deadlines_come_from_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-knock", RAISED_TIMERS, KNOCK_PATH).await,
        RAISED
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_deadlines_come_from_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-list", RAISED_TIMERS, LIST_PATH).await,
        RAISED
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn access_deadlines_come_from_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-access", RAISED_TIMERS, ACCESS_PATH).await,
        RAISED
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_deadlines_come_from_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-status", RAISED_TIMERS, STATUS_PATH).await,
        RAISED
    );
}

/// A request timer between the floors is raise-only per path.
/// `request_timeout_secs: 20` with `link_timeout_secs: 10` (its floor) gives
/// `/message` 20 s where its own is 15 s, and leaves `/status` its own 30 s, the
/// link deadline staying 10 s on both; the same timers raise `/knock` to 20 s.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_between_the_floors_raises_the_short_paths_and_leaves_status_its_own() {
    let between = (Some(20), Some(10));
    assert_eq!(
        deadlines_handed_to("node-timers-between-message", between, MESSAGE_PATH).await,
        RequestOptions {
            request_timeout: Duration::from_secs(20),
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    );
    assert_eq!(
        deadlines_handed_to("node-timers-between-status", between, STATUS_PATH).await,
        RequestOptions {
            request_timeout: Duration::from_secs(30),
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    );
    assert_eq!(
        deadlines_handed_to("node-timers-between-knock", between, KNOCK_PATH).await,
        RequestOptions {
            request_timeout: Duration::from_secs(20),
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    );
}

/// `/fetch` is not governed: under the raised timers it still hands the client its own
/// 120 s / 10 s.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_deadlines_ignore_the_configured_timers() {
    assert_eq!(
        deadlines_handed_to("node-timers-fetch", RAISED_TIMERS, FETCH_PATH).await,
        RequestOptions {
            request_timeout: Duration::from_secs(120),
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    );
}

/// `mesh__peers --with_status` sweeps with `request_status_with` at 5 s / 5 s; the
/// caller's deadlines pass through untouched under the raised timers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_status_with_keeps_the_callers_deadlines_under_the_configured_timers() {
    let (stub, runtime, slot, desc, _, _, _tmp) =
        marked_incompatible_stub_with("node-timers-sweep", |config| {
            config.request_timeout_secs = RAISED_TIMERS.0;
            config.link_timeout_secs = RAISED_TIMERS.1;
        })
        .await;
    let sweep = RequestOptions {
        request_timeout: Duration::from_secs(5),
        link_timeout: Duration::from_secs(5),
        path_requested: false,
        foreground: false,
        first_contact: false,
    };

    runtime.request_status_with(&desc, sweep).await.unwrap_err();

    assert_eq!(
        runtime.requests_made(),
        vec![(STATUS_PATH.to_string(), sweep)]
    );
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// A trusted destination last heard ten days ago announces: the trust record's
/// `last_seen_at` moves forward in memory while `trust.yaml` keeps its bytes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_announce_refreshes_a_trusted_destinations_last_seen_without_writing() {
    use crate::mesh::trust::TrustOptions;

    let stub = PeerStub::listen("node-seen-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("node-seen-refresh", stub.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let to = stub.destination_hex();
    // The trust file keeps whole seconds, so the seeded sighting is a whole second too
    // and the record reads back equal to it.
    let since_epoch = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ten_days_ago = std::time::UNIX_EPOCH + Duration::from_secs(since_epoch - 10 * 86_400);
    runtime.peers().observe(
        PeerSighting {
            destination_hash: to.clone(),
            identity_hash: stub.identity_hex(),
            name_hash: hex_lower(session_destination_name("node-seen-stub").as_name_hash_slice()),
            display_name: Some("Stub".to_string()),
            protocol_version: MESH_PROTOCOL_VERSION,
            public_key: None,
        },
        ten_days_ago,
    );
    let trust = runtime.trust();
    trust
        .trust_destination(slot.as_ref(), &to, TrustOptions::default(), ten_days_ago)
        .unwrap();
    let last_seen = |records: Vec<crate::mesh::trust::TrustRecord>| {
        records
            .into_iter()
            .find(|record| record.hash == to)
            .unwrap()
            .last_seen_at
    };
    assert_eq!(last_seen(trust.records()), ten_days_ago);
    let bytes_before = std::fs::read(trust.path()).unwrap();

    stub.announce(Some("Stub")).await;

    wait_until("the announce to refresh the trusted destination", || {
        last_seen(trust.records()) > ten_days_ago
    })
    .await;
    assert_eq!(std::fs::read(trust.path()).unwrap(), bytes_before);
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
}

/// When a re-key is refused the node goes on serving the ORIGINAL instance's grants
/// even if the original's grant file cannot be re-opened at that moment: the store
/// that was displaced is the one put back (same handle, same path), never the fork's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_rekey_puts_back_the_displaced_grant_store_even_when_its_file_is_unreadable() {
    use crate::mesh::shares::PeerRef;
    use std::os::unix::fs::PermissionsExt;

    let started = started_runtime("node-probe-rekey-grants-no-reopen").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3f; 16]);
    let peer = PeerRef {
        identity: "ignored-by-grants",
        destination: &peer_destination,
    };
    for (instance, path) in [
        (&original_id, "docs/original.md"),
        (&fork_id, "docs/fork.md"),
    ] {
        GrantStore::new(&cache_dir, instance)
            .grant(
                "0123456789abcdef",
                &peer_destination,
                &[path.into()],
                None,
                crate::mesh::grants::DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();
    }
    let serving = started.runtime.serving();
    let before = serving.grants();
    let original_file = before.path().to_path_buf();
    assert!(
        original_file.to_string_lossy().contains(&original_id),
        "{}",
        original_file.display()
    );
    let set_mode = |mode| {
        std::fs::set_permissions(&original_file, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    if std::fs::read(&original_file).is_ok() {
        // Root reads anything; nothing to show here.
        set_mode(0o600);
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
        return;
    }

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(fresh_instance_id()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(".mesh off"), "{err}");

    let after = serving.grants();
    assert!(
        Arc::ptr_eq(&before, &after),
        "the displaced store itself is put back, not a re-opened copy"
    );
    assert_eq!(after.path(), original_file.as_path());
    assert!(
        !matches!(after.is_granted(&peer, "docs/fork.md", now), Ok(true)),
        "the fork's grants are never in force on a node that did not re-key"
    );

    // Once the file is readable again the original's accounting resumes untouched.
    set_mode(0o600);
    assert!(
        after.is_granted(&peer, "docs/original.md", now).unwrap(),
        "the original's grant is still there"
    );
    assert!(
        !after.is_granted(&peer, "docs/fork.md", now).unwrap(),
        "the fork's grant file was never consulted"
    );
    assert_eq!(started.runtime.current_instance_id(), original_id);
    assert!(
        GrantStore::new(&cache_dir, &fork_id)
            .is_granted(&peer, "docs/fork.md", now)
            .unwrap(),
        "the fork's own file still holds its grant: the rollback did not touch disk"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
fn open_steer_ids(slot: &MeshSlot, now: SystemTime) -> Vec<String> {
    slot.open_steers(now)
        .into_iter()
        .map(|open| open.record.id)
        .collect()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_slot_offers_steer_and_open_steers_only_while_the_sender_may_steer() {
    use crate::mesh::card::Requester;
    use crate::mesh::pending::PENDING_TTL;
    use crate::mesh::steering::SteerHandle;
    use crate::mesh::test_support::{
        Announced, announced_as, heard_by, steer_record, steering_node,
    };

    let transport = TransportIdentity::new_from_rand(OsRng);
    let sender = *transport.as_identity();
    let Announced {
        destination_hash: destination,
        identity_hash: identity,
        name_hash,
    } = announced_as(transport, "node-steer-open");
    let home = AddressHash::new_from_hex_string(&destination).unwrap();
    let sighting = PeerSighting {
        destination_hash: destination.clone(),
        identity_hash: identity.clone(),
        name_hash,
        public_key: None,
        display_name: None,
        protocol_version: 1,
    };
    let (node, slot, relay_handle) = steering_node("node-steer-open", &sighting).await;
    heard_by(&node, &sighting);
    let requester = Requester {
        identity: sender,
        destination: home,
    };
    let caps = |requester: Option<&Requester>| CardSource::view(slot.as_ref(), requester).caps;
    assert_eq!(caps(Some(&requester)), ["fetch", "steer"]);
    assert_eq!(caps(None), ["fetch"]);

    let now = SystemTime::now();
    let store = slot.inbound_store().unwrap();
    store
        .upsert(steer_record(&sighting, "s1", now), now)
        .unwrap();
    let question = InboundRecord {
        id: "q1".to_string(),
        received_at: Rfc3339::at(now),
        ..InboundRecord::fixture()
    };
    store.upsert(question, now).unwrap();
    let open = slot.open_steers(now);
    assert_eq!(open.len(), 1, "a question without a steer is not one");
    assert_eq!(
        open[0].handle,
        SteerHandle::mint(&identity, &destination, "s1").unwrap()
    );
    assert_eq!(open[0].record, store.get("s1").unwrap().unwrap());
    assert!(
        slot.open_steers(now + PENDING_TTL).is_empty(),
        "an expired steer is not open"
    );

    let trust = node.runtime.trust();
    trust.revoke_steering(&identity).unwrap();
    assert!(slot.open_steers(now).is_empty());
    assert_eq!(caps(Some(&requester)), ["fetch"]);
    trust.grant_steering(&identity, None, now).unwrap();
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);

    assert!(slot.stop().await.unwrap());
    assert!(slot.open_steers(now).is_empty(), "no node, no open steer");
    relay_handle.abort();
}

/// A granted sender whose peer row names a hash that does not decode, or one that does
/// not derive its destination, fails the origin proof, so its steer is not offered.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_steers_holds_back_a_steer_whose_sender_s_origin_does_not_prove() {
    use crate::mesh::test_support::{derived_sighting, heard_by, steer_record, steering_node};

    let sender = derived_sighting("node-steer-origin", None);
    let (node, slot, relay_handle) = steering_node("node-steer-origin", &sender).await;
    let now = SystemTime::now();
    slot.inbound_store()
        .unwrap()
        .upsert(steer_record(&sender, "s1", now), now)
        .unwrap();

    let other_name = derived_sighting("node-steer-origin-other", None).name_hash;
    for name_hash in ["zz".to_string(), other_name] {
        heard_by(
            &node,
            &PeerSighting {
                destination_hash: sender.destination_hash.clone(),
                identity_hash: sender.identity_hash.clone(),
                name_hash: name_hash.clone(),
                public_key: None,
                display_name: None,
                protocol_version: 1,
            },
        );
        assert!(slot.open_steers(now).is_empty(), "name hash {name_hash}");
    }

    heard_by(&node, &sender);
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);

    assert!(slot.stop().await.unwrap());
    relay_handle.abort();
}

/// A filed steer stays out of `open_steers` until its sender has been told, and the
/// epoch moves with the filing, the announce, each close and each re-filing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_opens_once_announced_and_again_when_its_close_is_undone() {
    use crate::mesh::test_support::{derived_sighting, heard_by, steer_record, steering_node};

    let sender = derived_sighting("node-steer-epoch", None);
    let (node, slot, relay_handle) = steering_node("node-steer-epoch", &sender).await;
    heard_by(&node, &sender);
    let now = SystemTime::now();
    let store = slot.inbound_store().unwrap();

    let before = slot.steer_epoch();
    let announcing = slot.steer_announcing("s1");
    store.upsert(steer_record(&sender, "s1", now), now).unwrap();
    assert!(slot.steer_epoch() > before);
    assert!(
        slot.open_steers(now).is_empty(),
        "held back until its sender is told"
    );
    let before = slot.steer_epoch();
    drop(announcing);
    assert!(slot.steer_epoch() > before);
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);
    let before = slot.steer_epoch();
    slot.steer_announced("never-held");
    assert_eq!(slot.steer_epoch(), before, "an id that was never held back");

    let before = slot.steer_epoch();
    let closed = slot.close_inbound("s1", Closer::Model).unwrap();
    assert!(slot.steer_epoch() > before);
    assert!(slot.open_steers(now).is_empty());
    let before = slot.steer_epoch();
    let err = closed.put_back(&slot, anyhow!("the reply could not be sent"));
    assert_eq!(err.to_string(), "the reply could not be sent");
    assert!(slot.steer_epoch() > before);
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);

    let before = slot.steer_epoch();
    drop(slot.close_inbound("s1", Closer::Model).unwrap());
    assert!(
        slot.steer_epoch() >= before + 2,
        "the close and the re-filing on drop"
    );
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);

    assert!(slot.stop().await.unwrap());
    relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filed_steer_opens_when_its_filing_returns_early_or_panics() {
    use crate::mesh::test_support::{derived_sighting, heard_by, steer_record, steering_node};

    let sender = derived_sighting("node-steer-guard", None);
    let (node, slot, relay_handle) = steering_node("node-steer-guard", &sender).await;
    heard_by(&node, &sender);
    let now = SystemTime::now();
    let store = slot.inbound_store().unwrap();

    let file_then_fail = |id: &str| -> anyhow::Result<()> {
        let _announcing = slot.steer_announcing(id);
        store.upsert(steer_record(&sender, id, now), now)?;
        assert!(!open_steer_ids(&slot, now).contains(&id.to_string()));
        Err(anyhow!("the reply could not be sent"))
    };
    assert!(file_then_fail("s1").is_err());
    assert_eq!(open_steer_ids(&slot, now), ["s1"]);

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _announcing = slot.steer_announcing("s2");
        store.upsert(steer_record(&sender, "s2", now), now).unwrap();
        panic!("the filing task panicked");
    }));
    assert!(panicked.is_err());
    let mut open = open_steer_ids(&slot, now);
    open.sort();
    assert_eq!(open, ["s1", "s2"]);

    assert!(slot.stop().await.unwrap());
    relay_handle.abort();
}

/// Lends `artifact` to `peer_destination` under `instance`, with the artifact's own
/// record on disk so the store's open does not prune the lend as one for a deleted
/// artifact.
#[cfg(unix)]
fn lend_own_artifact(
    cache_dir: &Path,
    instance: &str,
    artifact: &crate::artifacts::ArtifactId,
    peer_destination: &str,
    now: SystemTime,
) {
    let own = cache_dir
        .join("artifacts")
        .join("own")
        .join(artifact.as_str());
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("meta.json"), "{}").unwrap();
    crate::mesh::artifact_grants::ArtifactGrants::open(cache_dir, instance, now, |_| true)
        .unwrap()
        .lend(
            artifact,
            peer_destination,
            "msg-1",
            Duration::from_secs(3600),
            now,
        )
        .unwrap();
}

/// A fork answers artifact requests from its own lends: an artifact lent by the fork's
/// instance is readable after the re-key, one lent by the original is not.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_rebinds_the_artifact_grant_store_to_the_fork_instance() {
    use crate::artifacts::ArtifactId;
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-rekey-artifact-grants").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3e; 16]);
    let peer = PeerRef {
        identity: "ignored-by-lends",
        destination: &peer_destination,
    };
    let original_artifact = ArtifactId::parse("0123456789abcdef").unwrap();
    let fork_artifact = ArtifactId::parse("fedcba9876543210").unwrap();
    lend_own_artifact(
        &cache_dir,
        &original_id,
        &original_artifact,
        &peer_destination,
        now,
    );
    lend_own_artifact(&cache_dir, &fork_id, &fork_artifact, &peer_destination, now);
    let artifacts = &started.runtime.artifacts;
    assert!(
        artifacts
            .grants()
            .allows(&original_artifact, &peer, now)
            .unwrap()
    );

    slot.rekey(ForkRekey {
        original_instance_id: Some(original_id.clone()),
        fork_instance_id: fork_id.clone(),
    })
    .await
    .unwrap();

    let grants = artifacts.grants();
    assert!(grants.allows(&fork_artifact, &peer, now).unwrap());
    assert!(
        !grants.allows(&original_artifact, &peer, now).unwrap(),
        "the fork does not honour the original instance's lends"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The artifact grant store is rebound with the grant store before the runtime re-keys;
/// when the runtime then refuses, it rolls back too, so the node keeps honouring the
/// original's lends and never the fork's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_rekey_rolls_the_artifact_grant_store_back_to_the_original() {
    use crate::artifacts::ArtifactId;
    use crate::mesh::shares::PeerRef;

    let started = started_runtime("node-rekey-artifact-grants-rollback").await;
    let cache_dir = started.runtime.cache_dir().to_path_buf();
    let original_id = started.runtime.current_instance_id();
    let fork_id = fresh_instance_id();
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    let now = SystemTime::now();
    let peer_destination = hex_lower(&[0x3f; 16]);
    let peer = PeerRef {
        identity: "ignored-by-lends",
        destination: &peer_destination,
    };
    let original_artifact = ArtifactId::parse("0123456789abcdef").unwrap();
    let fork_artifact = ArtifactId::parse("fedcba9876543210").unwrap();
    lend_own_artifact(
        &cache_dir,
        &original_id,
        &original_artifact,
        &peer_destination,
        now,
    );
    lend_own_artifact(&cache_dir, &fork_id, &fork_artifact, &peer_destination, now);

    let err = slot
        .rekey(ForkRekey {
            original_instance_id: Some(fresh_instance_id()),
            fork_instance_id: fork_id.clone(),
        })
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains(".mesh off"), "{err}");
    assert_eq!(started.runtime.current_instance_id(), original_id);
    let grants = started.runtime.artifacts.grants();
    assert!(
        grants.allows(&original_artifact, &peer, now).unwrap(),
        "the original's lends are back in force"
    );
    assert!(
        !grants.allows(&fork_artifact, &peer, now).unwrap(),
        "the fork's lends are not honoured by a node that never re-keyed"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}
