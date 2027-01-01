use super::headless_mesh::{HeadlessMesh, StopCause, headless_stop_budget, join_and_report};
use super::mesh_config::MeshConfig;
use super::{AppConfig, AppState, RequestContext, Session, WorkingMode};
use crate::mesh::idle::{IdleNotify, NoticeOrigin};
use crate::mesh::notify::{Source, mesh_notification};
use crate::mesh::test_support::RecordingSink;
use crate::repl::mesh::{JoinedNode, capture};
use crate::supervisor::notification::NotificationQueue;

use serial_test::serial;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};

const NOTE_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);

/// A context whose loaded config turns the mesh on, so `mesh_enabled_in_config` holds,
/// with `adjust` applied to its mesh block on top.
fn mesh_ctx(adjust: impl FnOnce(&mut MeshConfig)) -> RequestContext {
    let mut mesh = MeshConfig {
        enabled: true,
        ..MeshConfig::default()
    };
    adjust(&mut mesh);
    let mut app = AppState::test_default();
    app.config = Arc::new(AppConfig {
        mesh,
        function_calling_support: true,
        ..(*app.config).clone()
    });
    RequestContext::new(Arc::new(app), WorkingMode::Cmd)
}

fn with_session(mut ctx: RequestContext) -> RequestContext {
    let mut session = Session::default();
    session.set_name("headless-mesh".to_string());
    ctx.session = Some(session);
    ctx
}

fn joined_node() -> JoinedNode {
    JoinedNode {
        instance_id: None,
        lines: vec!["joined-line".to_string()],
        warnings: Vec::new(),
    }
}

/// A first note from a peer, which flood control admits at once.
fn peer_note(id: &str) -> IdleNotify {
    IdleNotify {
        source: Source::Message,
        text: "peer wrote".into(),
        origin: NoticeOrigin::Peer("abcdef01".into()),
        model_note: Some(Box::new(mesh_notification(
            "mesh_message",
            id,
            "peer",
            true,
            "read it".into(),
        ))),
        progress: false,
    }
}

async fn lands_in(queue: &NotificationQueue, id: &str) -> bool {
    let deadline = Instant::now() + NOTE_WAIT;
    while Instant::now() < deadline {
        if queue.drain().iter().any(|note| note.id() == Some(id)) {
            return true;
        }
        sleep(POLL).await;
    }
    false
}

/// Parks a join held on a gate the returned sender opens; the receiver errors once the
/// join's task is gone.
fn park_gated_join(ctx: &RequestContext) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
    let (open, gate) = oneshot::channel::<()>();
    let (held, dropped) = oneshot::channel::<()>();
    ctx.app.mesh.begin_join(tokio::spawn(async move {
        let _held = held;
        gate.await?;
        Ok(joined_node())
    }));
    (open, dropped)
}

/// Nothing a host installs is left on the slot: no hook sink, no digest hook, no envoy,
/// no parked join, and no idle sink, which shows as a pushed note going straight to
/// the notifier.
fn assert_nothing_installed(ctx: &RequestContext) {
    let slot = &ctx.app.mesh;
    assert!(slot.hooks().current().is_none());
    assert!(slot.digest_hook().is_none());
    #[cfg(unix)]
    assert!(!slot.envoy_attached());
    assert!(slot.take_joined().is_none());
    let notifier = Arc::new(RecordingSink::default());
    slot.set_notifier(Arc::clone(&notifier) as _);
    assert!(slot.push_idle(peer_note("bypass")));
    assert_eq!(notifier.received().len(), 1);
    slot.clear_notifier();
}

#[tokio::test]
#[serial]
async fn begin_without_a_session_installs_nothing() {
    let ctx = mesh_ctx(|_| {});

    assert!(HeadlessMesh::begin(&ctx).is_none());

    assert_nothing_installed(&ctx);
}

/// `--no-mesh` leaves the loaded config's `mesh.enabled` off for the run.
#[tokio::test]
#[serial]
async fn begin_with_the_mesh_off_for_the_run_installs_nothing() {
    let mut ctx = with_session(mesh_ctx(|_| {}));
    ctx.update_app_config(|config| config.mesh.enabled = false);

    assert!(HeadlessMesh::begin(&ctx).is_none());

    assert_nothing_installed(&ctx);
}

#[tokio::test]
#[serial]
async fn a_join_refused_up_front_is_one_stderr_line_and_installs_nothing() {
    let _capture = capture::install();
    let ctx = with_session(mesh_ctx(|mesh| mesh.rnsd.port = Some(0)));

    assert!(HeadlessMesh::begin(&ctx).is_none());

    let stderr = capture::stderr_lines();
    assert_eq!(stderr.len(), 1, "{stderr:?}");
    assert!(
        stderr[0].contains("mesh.rnsd.port 0 is out of range"),
        "{stderr:?}"
    );
    assert!(capture::stdout_lines().is_empty());
    assert_nothing_installed(&ctx);
}

#[tokio::test]
#[serial]
async fn a_join_that_comes_up_prints_its_lines_then_warnings_and_hands_them_over() {
    let _capture = capture::install();

    let node = join_and_report(async {
        Ok(JoinedNode {
            instance_id: Some("joined-id".to_string()),
            lines: vec!["joined-line".to_string(), "self-trust-notice".to_string()],
            warnings: vec!["interface-warning".to_string()],
        })
    })
    .await
    .expect("the join came up");

    assert_eq!(
        capture::stderr_lines(),
        ["joined-line", "self-trust-notice", "interface-warning"]
    );
    assert!(capture::stdout_lines().is_empty());
    assert_eq!(node.instance_id.as_deref(), Some("joined-id"));
    assert!(node.lines.is_empty());
    assert!(node.warnings.is_empty());
}

#[tokio::test]
#[serial]
async fn a_join_that_fails_prints_nothing_and_hands_back_the_error() {
    let _capture = capture::install();

    let err = join_and_report(async { Err(anyhow::anyhow!("refused-join-probe")) })
        .await
        .err()
        .expect("the join failed");

    assert_eq!(err.to_string(), "refused-join-probe");
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());
}

/// The join runs on a task the slot holds, and the stop settles it into the context
/// before the node leaves, so the session keeps the id the node ran under.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn begin_joins_on_a_task_and_finish_lands_the_id_in_the_session() {
    use super::mesh_snapshot::refresh_mesh_snapshot;
    use crate::mesh::test_support::envoy_model::function_calling_model;
    use crate::mesh::test_support::{loopback_relay, rnsd_config};
    use crate::testing::TestConfigDirGuard;

    let _guard = TestConfigDirGuard::new("headless-mesh-begin");
    let _capture = capture::install();
    let (addr, relay, _) = loopback_relay().await;
    let mut ctx = with_session(mesh_ctx(|mesh| {
        *mesh = MeshConfig {
            enabled: true,
            ..rnsd_config(addr.port())
        }
    }));
    ctx.role_like_mut()
        .unwrap()
        .set_model(function_calling_model());
    let joined_lines = || {
        capture::stderr_lines()
            .into_iter()
            .filter(|line| line.starts_with("Joined the mesh as"))
            .count()
    };
    let published_capable = |ctx: &RequestContext| {
        ctx.app
            .mesh
            .snapshot()
            .expect("a snapshot is published")
            .steering
            .capable
    };

    let mesh = HeadlessMesh::begin(&ctx).expect("the mesh starts for the session");
    assert!(ctx.app.mesh.hooks().current().is_some());
    assert!(ctx.app.mesh.digest_hook().is_some());
    assert!(ctx.app.mesh.envoy_attached());
    assert!(published_capable(&ctx), "while the join runs");
    ctx.app.mesh.await_join(Duration::from_secs(30)).await;
    assert_eq!(joined_lines(), 1, "{:?}", capture::lines());
    assert!(!ctx.steering_capable());
    refresh_mesh_snapshot(&ctx);
    assert!(published_capable(&ctx), "once the join has landed");
    let instance_id = ctx
        .app
        .mesh
        .get()
        .expect("the join installed the node")
        .current_instance_id();

    mesh.finish(&mut ctx, StopCause::EndOfRun).await;

    assert_eq!(joined_lines(), 1, "{:?}", capture::lines());
    assert_eq!(
        ctx.session.as_ref().unwrap().mesh_instance_id(),
        Some(instance_id.as_str())
    );
    assert!(ctx.app.mesh.get().is_none());
    assert!(ctx.app.mesh.hooks().current().is_none());
    assert!(ctx.app.mesh.digest_hook().is_none());
    assert!(!ctx.app.mesh.envoy_attached());
    relay.abort();
}

#[tokio::test(start_paused = true)]
#[serial]
async fn a_signal_aborts_the_join_in_flight_without_waiting() {
    let _capture = capture::install();
    let mut ctx = with_session(mesh_ctx(|_| {}));
    let mesh = HeadlessMesh::attach(&ctx);
    let (_open, dropped) = park_gated_join(&ctx);
    let started = Instant::now();

    mesh.finish(&mut ctx, StopCause::Signal).await;

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!(dropped.await.is_err(), "the join was aborted");
    assert!(capture::stderr_lines().is_empty(), "{:?}", capture::lines());
    assert!(ctx.app.mesh.take_joined().is_none());
    assert_nothing_installed(&ctx);
}

#[tokio::test(start_paused = true)]
#[serial]
async fn the_end_of_a_run_gives_the_join_in_flight_one_second_then_aborts_it() {
    let _capture = capture::install();
    let mut ctx = with_session(mesh_ctx(|_| {}));
    let mesh = HeadlessMesh::attach(&ctx);
    let (_open, dropped) = park_gated_join(&ctx);
    let started = Instant::now();

    mesh.finish(&mut ctx, StopCause::EndOfRun).await;

    let took = started.elapsed();
    assert!(took >= Duration::from_secs(1), "{took:?}");
    assert!(took < headless_stop_budget(), "{took:?}");
    assert!(dropped.await.is_err(), "the join was aborted");
    let stderr = capture::stderr_lines();
    assert_eq!(stderr.len(), 1, "{stderr:?}");
    assert!(stderr[0].contains("did not finish within 1s"), "{stderr:?}");
}

/// Whatever is still running at `headless_stop_budget` is dropped, and the hook sink
/// the stuck stop never got to clear is cleared anyway.
#[tokio::test(start_paused = true)]
#[serial]
async fn a_stop_stuck_past_the_budget_is_abandoned_with_the_hook_sink_cleared() {
    let mut ctx = with_session(mesh_ctx(|_| {}));
    let mesh = HeadlessMesh::attach(&ctx).stuck_before_the_last_clear();
    assert!(ctx.app.mesh.hooks().current().is_some());
    let started = Instant::now();

    mesh.finish(&mut ctx, StopCause::EndOfRun).await;

    let took = started.elapsed();
    assert!(took >= headless_stop_budget(), "{took:?}");
    assert!(
        took < headless_stop_budget() + Duration::from_millis(100),
        "{took:?}"
    );
    assert!(ctx.app.mesh.hooks().current().is_none());
}

#[test]
fn the_stop_clears_the_digest_hook_before_the_digest_shuts_down() {
    let source = include_str!("headless_mesh.rs").replace("\r\n", "\n");
    let lines: Vec<&str> = source.lines().collect();
    let only_line = |needle: &str| {
        let found: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(found.len(), 1, "{needle}: {found:?}");
        found[0]
    };
    let stop = only_line("async fn stop(self");
    let clear = only_line(".clear_digest_hook();");
    let shutdown = only_line(".lock().shutdown();");
    assert!(
        stop < clear && clear < shutdown,
        "stop at line {}, the hook cleared at line {}, the digest shut down at line {}",
        stop + 1,
        clear + 1,
        shutdown + 1
    );
}

#[test]
fn the_stop_budget_is_a_second_under_the_kill_grace() {
    assert_eq!(
        headless_stop_budget() + Duration::from_secs(1),
        crate::tui::job_kill_grace()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_peer_note_pushed_during_a_turn_lands_in_the_session_queue() {
    let mut ctx = with_session(mesh_ctx(|_| {}));
    let mesh = HeadlessMesh::attach(&ctx);

    assert!(ctx.app.mesh.push_idle(peer_note("mid-turn")));
    mesh.after_turn(&ctx);

    assert!(lands_in(&ctx.notification_queue, "mid-turn").await);
    mesh.finish(&mut ctx, StopCause::EndOfRun).await;
}

#[cfg(unix)]
mod with_a_node {
    use super::*;
    use crate::hooks::HookEvent;
    use crate::mesh::MeshSlot;
    use crate::mesh::events::MeshHookSink;
    use crate::mesh::mesh_cache_dir;
    use crate::mesh::message::FAREWELL_PATH_READ_SHARE;
    use crate::mesh::test_support::{BesideHungRnsd, TempDir, started_runtime};
    use std::fs::File;
    use std::sync::Weak;

    const HELD_INSTANCE_ID: &str = "00112233445566778899aabbccddeeff";
    const FAREWELL_BOUND: Duration = Duration::from_secs(3);
    const END_OF_RUN_JOIN_WAIT: Duration = Duration::from_secs(1);
    const FAREWELL_START_SLACK: Duration = Duration::from_millis(400);

    /// Records each fire with whether the slot still had its envoy attached then.
    struct EnvoyAtFire {
        slot: Weak<MeshSlot>,
        fired: parking_lot::Mutex<Vec<(HookEvent, bool)>>,
    }

    impl MeshHookSink for EnvoyAtFire {
        fn fire(&self, event: HookEvent, _: Vec<(&'static str, String)>, _: Option<String>) {
            let attached = self
                .slot
                .upgrade()
                .is_some_and(|slot| slot.envoy_attached());
            self.fired.lock().push((event, attached));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn the_node_stops_before_the_envoy() {
        let started = started_runtime("headless-mesh-order").await;
        let mut ctx = with_session(mesh_ctx(|_| {}));
        let mesh = HeadlessMesh::attach(&ctx);
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let sink = Arc::new(EnvoyAtFire {
            slot: Arc::downgrade(&ctx.app.mesh),
            fired: parking_lot::Mutex::new(Vec::new()),
        });
        ctx.app
            .mesh
            .set_hook_sink(Arc::clone(&sink) as Arc<dyn MeshHookSink>);

        mesh.finish(&mut ctx, StopCause::EndOfRun).await;

        let stopped: Vec<(HookEvent, bool)> = sink
            .fired
            .lock()
            .iter()
            .filter(|(event, _)| *event == HookEvent::MeshStopped)
            .cloned()
            .collect();
        assert_eq!(stopped, [(HookEvent::MeshStopped, true)]);
        assert!(!ctx.app.mesh.envoy_attached());
        started.relay_handle.abort();
    }

    /// Finishes with a node installed beside a hung rnsd and a join in flight holding an
    /// instance lock, then returns how long after `finish` began the stub first saw a
    /// message. The peer is told exactly once, and the aborted join lets go of its lock.
    /// The hung rnsd holds every farewell for `FAREWELL_PATH_READ_SHARE` before it goes
    /// out, so the farewell began at least that long before the returned sighting.
    async fn farewell_sighted_after(tag: &str, cause: StopCause) -> Duration {
        let _capture = capture::install();
        let beside = BesideHungRnsd::start(tag).await;
        let mut ctx = with_session(mesh_ctx(|_| {}));
        let mesh = HeadlessMesh::attach(&ctx);
        ctx.app.mesh.install(beside.node.runtime.clone()).unwrap();
        let locks = TempDir::new(&format!("{tag}-locks"));
        let lock_dir = mesh_cache_dir(&locks.path);
        std::fs::create_dir_all(&lock_dir).unwrap();
        let lock_path = lock_dir.join(format!("{HELD_INSTANCE_ID}.lock"));
        let held = File::create(&lock_path).unwrap();
        held.try_lock().unwrap();
        let (_open, gate) = oneshot::channel::<()>();
        ctx.app.mesh.begin_join(tokio::spawn(async move {
            let _held = held;
            gate.await?;
            Ok(joined_node())
        }));
        assert!(File::open(&lock_path).unwrap().try_lock().is_err());

        let stub = &beside.stub;
        let begun = Instant::now();
        let ((), told_after) = tokio::join!(mesh.finish(&mut ctx, cause), async {
            let deadline = begun + Duration::from_secs(10);
            while stub.seen().is_empty() && Instant::now() < deadline {
                sleep(POLL).await;
            }
            begun.elapsed()
        });

        assert_eq!(stub.take_farewells().len(), 1);
        assert!(ctx.app.mesh.take_joined().is_none());
        assert!(File::open(&lock_path).unwrap().try_lock().is_ok());
        beside.stub.stop().await;
        told_after
    }

    /// The trusted peer is told within three seconds of the stop, even with a join still
    /// in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn the_farewell_goes_out_within_three_seconds_with_a_join_in_flight() {
        let told_after =
            farewell_sighted_after("headless-mesh-farewell", StopCause::EndOfRun).await;

        assert!(told_after < FAREWELL_BOUND, "{told_after:?}");
    }

    /// At the end of a run the farewell starts once the join has had its second, and
    /// not much later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn the_end_of_a_run_starts_the_farewell_within_a_second_of_the_stop() {
        let told_after =
            farewell_sighted_after("headless-mesh-farewell-end", StopCause::EndOfRun).await;

        let earliest = END_OF_RUN_JOIN_WAIT + FAREWELL_PATH_READ_SHARE;
        assert!(told_after >= earliest, "{told_after:?}");
        assert!(
            told_after < earliest + FAREWELL_START_SLACK,
            "{told_after:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_signal_starts_the_farewell_at_once() {
        let told_after =
            farewell_sighted_after("headless-mesh-farewell-signal", StopCause::Signal).await;

        assert!(
            told_after < FAREWELL_PATH_READ_SHARE + FAREWELL_START_SLACK,
            "{told_after:?}"
        );
    }
}
