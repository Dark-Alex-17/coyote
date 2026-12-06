use super::*;
use crate::config::mesh_config::MeshConfig;
use crate::config::mesh_digest::MeshDigestDriver;
use crate::config::{Role, publish_mesh_snapshot};
use crate::hooks::{HookDef, HooksMap, test_sink};
use crate::mesh::snapshot::TurnState;
use crate::mesh::test_support::snapshot_fixture;
#[cfg(unix)]
use crate::testing::write_fd1;
use crate::tui::mesh_host::{JoinNotices, MeshHost};
use crate::tui::mesh_log::MeshNoticeLog;
use crate::tui::redirect::FdRedirect;
use std::time::Instant;

const DIGEST_WAIT: Duration = Duration::from_secs(5);
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Hands what a finished capture took from the harness back to the real stdout.
#[cfg(unix)]
pub(super) fn pass_through(captured: &str) {
    write_fd1(captured.as_bytes());
}

/// Hands what a finished capture took from the harness back to the real stdout.
/// The std handle is restored once the guard finishes, so `io::stdout` reaches it.
#[cfg(not(unix))]
pub(super) fn pass_through(captured: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(captured.as_bytes());
    let _ = out.flush();
}

fn mesh_enabled_ctx() -> RequestContext {
    let mut ctx = chat_ctx();
    let mut app = (*ctx.app).clone();
    app.config = Arc::new(AppConfig {
        mesh: MeshConfig {
            enabled: true,
            ..Default::default()
        },
        ..(*app.config).clone()
    });
    ctx.app = Arc::new(app);
    ctx
}

/// A mesh-enabled session with enough exchanges for the boundary to digest.
fn digest_ctx() -> RequestContext {
    let mut ctx = mesh_enabled_ctx();
    ctx.session = Some(Session::default());
    for text in ["one", "two", "three", "four"] {
        let input = Input::from_str(&ctx, text, Some(Role::new("", ""))).unwrap();
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&input, "reply")
            .unwrap();
    }
    publish_mesh_snapshot(&ctx, TurnState::idle_now());
    ctx
}

/// A digest host whose driver runs without a node, as the digest's own tests do.
fn digest_host(ctx: &RequestContext) -> Arc<MeshHost> {
    let mesh = MeshHost::start(ctx);
    mesh.use_digest_driver(MeshDigestDriver::without_node_gate());
    mesh
}

/// A model call that never answers; `alive` loses a count once the call is dropped.
fn never_answers(
    alive: &Arc<()>,
) -> impl Fn(Input) -> std::future::Pending<anyhow::Result<String>> + Send + Sync + 'static {
    let alive = Arc::clone(alive);
    move |_| {
        let _ = &alive;
        std::future::pending()
    }
}

#[tokio::test]
#[serial]
async fn start_installs_the_hook_sink_the_digest_hook_and_the_envoy() {
    let ctx = chat_ctx();
    let slot = Arc::clone(&ctx.app.mesh);

    let _mesh = MeshHost::start(&ctx);

    assert!(slot.hooks().current().is_some());
    assert!(slot.digest_hook().is_some());
    #[cfg(unix)]
    assert!(slot.envoy_attached());
}

/// The envoy follows an app state the line replaced, and the digest observes the
/// session, which opens a new epoch the first time it sees one and only then.
#[tokio::test]
#[serial]
async fn after_line_points_the_envoy_at_the_returned_app_and_observes_the_session() {
    let mut ctx = chat_ctx();
    let mesh = MeshHost::start(&ctx);
    let epoch = ctx.app.mesh.digest_epoch();
    ctx.app = Arc::new((*ctx.app).clone());

    mesh.after_line(&ctx, false);
    let observed = ctx.app.mesh.digest_epoch();
    mesh.after_line(&ctx, false);

    assert!(Arc::ptr_eq(&mesh.envoy_app(), &ctx.app));
    assert!(observed > epoch);
    assert_eq!(ctx.app.mesh.digest_epoch(), observed);
}

/// A hook the returned app state configures fires for the next mesh event.
#[test]
#[serial]
fn after_line_points_the_hook_bridge_at_the_returned_app() {
    let _guard = TestConfigDirGuard::new("tui-mesh-host-hooks");
    let _sink = test_sink::install();
    run_async(async {
        let mut ctx = chat_ctx();
        let slot = Arc::clone(&ctx.app.mesh);
        let mesh = MeshHost::start(&ctx);
        let mut app = (*ctx.app).clone();
        app.config = Arc::new(AppConfig {
            hooks: HooksMap::from([(
                "mesh.brief.updated".to_string(),
                vec![HookDef {
                    name: "t_tui_mesh_host_brief".to_string(),
                    command: "true".to_string(),
                }],
            )]),
            ..(*app.config).clone()
        });
        ctx.app = Arc::new(app);

        mesh.after_line(&ctx, true);
        slot.publish(snapshot_fixture());
        slot.set_user_brief(Some("Ask before merging".to_string()));

        let fired = test_sink::drain()
            .into_iter()
            .filter(|capture| capture.hook_name == "t_tui_mesh_host_brief")
            .count();
        assert_eq!(fired, 1);
    });
}

/// A line that grew the session past the threshold starts a generation at its
/// boundary; the same line exiting starts none.
#[test]
#[serial]
fn after_line_digests_at_the_boundary_unless_the_line_exits() {
    run_async(async {
        let ctx = digest_ctx();
        let mesh = digest_host(&ctx);
        let alive = Arc::new(());

        mesh.after_line_with(&ctx, true, Instant::now(), never_answers(&alive));
        assert!(!mesh.digest_driver().lock().has_generation());

        mesh.after_line_with(&ctx, false, Instant::now(), never_answers(&alive));
        assert!(mesh.digest_driver().lock().has_generation());
    });
}

/// A rewind takes exchanges back; its boundary drops the digest that covered them.
#[test]
#[serial]
fn the_boundary_after_a_rewind_drops_the_digest_of_the_removed_exchanges() {
    run_async(async {
        let mut ctx = digest_ctx();
        let mesh = digest_host(&ctx);
        let now = Instant::now();
        mesh.after_line_with(&ctx, false, now, |_| async {
            Ok("- Working on the widget".to_string())
        });
        tokio::time::timeout(DIGEST_WAIT, async {
            while ctx.app.mesh.digest().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the digest was never served");

        ctx.undo_last_exchange().unwrap();
        mesh.after_line_with(&ctx, false, now, never_answers(&Arc::new(())));

        assert!(ctx.app.mesh.digest().is_none());
    });
}

/// The ordered stop leaves the slot with no notifier, no digest hook, no hook sink and
/// no envoy, and with no node to refuse it prints no error. The capture is
/// process-wide, so the harness's own reports land in it too; they are passed through
/// afterwards.
#[test]
#[serial]
fn shutdown_clears_the_slot_and_prints_nothing() {
    run_async(async {
        let ctx = chat_ctx();
        let slot = Arc::clone(&ctx.app.mesh);
        let (tx, _rx) = unbounded_channel();
        let _log = MeshNoticeLog::install(&slot, tx);
        let mesh = MeshHost::start(&ctx);

        let guard = FdRedirect::begin(|_| {}).unwrap();
        mesh.shutdown(&ctx).await;
        let captured = guard.finish();
        pass_through(&captured);

        assert!(!captured.contains("Error:"), "{captured}");
        assert!(!slot.notifier_installed());
        assert!(slot.digest_hook().is_none());
        assert!(slot.hooks().current().is_none());
        #[cfg(unix)]
        assert!(!slot.envoy_attached());
    });
}

#[tokio::test]
#[serial]
async fn leaving_the_task_behind_clears_the_hooks_and_detaches_the_envoy() {
    let ctx = chat_ctx();
    let slot = Arc::clone(&ctx.app.mesh);
    let mesh = MeshHost::start(&ctx);

    mesh.leave_behind();

    assert!(slot.digest_hook().is_none());
    assert!(slot.hooks().current().is_none());
    #[cfg(unix)]
    assert!(!slot.envoy_attached());
}

/// The task left behind may hold the driver; letting go must not wait for it.
#[tokio::test]
#[serial]
async fn leaving_behind_a_task_that_holds_the_driver_does_not_wait_for_it() {
    let ctx = chat_ctx();
    let slot = Arc::clone(&ctx.app.mesh);
    let mesh = MeshHost::start(&ctx);
    let held = mesh.digest_driver().lock();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let leaving = Arc::clone(&mesh);
    std::thread::spawn(move || {
        leaving.leave_behind();
        let _ = done_tx.send(());
    });

    assert!(
        done_rx.recv_timeout(LOCK_WAIT).is_ok(),
        "leave_behind waited on the driver's lock"
    );
    drop(held);
    assert!(slot.digest_hook().is_none());
    assert!(slot.hooks().current().is_none());
    #[cfg(unix)]
    assert!(!slot.envoy_attached());
}

#[test]
#[serial]
fn leaving_the_task_behind_aborts_a_generation_in_flight() {
    run_async(async {
        let ctx = digest_ctx();
        let mesh = digest_host(&ctx);
        let alive = Arc::new(());
        mesh.after_line_with(&ctx, false, Instant::now(), never_answers(&alive));
        assert!(mesh.digest_driver().lock().has_generation());

        mesh.leave_behind();

        assert!(!mesh.digest_driver().lock().has_generation());
        tokio::time::timeout(DIGEST_WAIT, async {
            while Arc::strong_count(&alive) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the generation's task was never aborted");
    });
}

const SESSION_NOTE: &str = "The mesh starts with a session; start or resume one with .session to join. (mesh.enabled is on in your config.)";

/// Runs the host's start-up join on `ctx` under an outer capture, which also takes the
/// harness's own reports; they are passed through afterwards and the capture returned.
async fn autostart_captured(
    ctx: RequestContext,
) -> (Arc<MeshHost>, RequestContext, JoinNotices, String) {
    let mesh = MeshHost::start(&ctx);
    let (tx, _rx) = unbounded_channel();
    let outer = FdRedirect::begin(|_| {}).unwrap();
    let (returned, notices) = mesh.autostart(ctx, tx).await.unwrap();
    let leaked = outer.finish();
    pass_through(&leaked);
    (mesh, returned, notices, leaked)
}

/// A join config.yaml asks for without a session is refused quietly: nothing on the
/// terminal, no notice for the transcript, the mesh still off, and the note held for
/// the first finished line.
#[test]
#[serial]
fn a_refused_autostart_without_a_session_holds_the_note_back() {
    run_async(async {
        let (mesh, returned, notices, leaked) = autostart_captured(mesh_enabled_ctx()).await;

        assert!(!leaked.contains("Mesh needs a session"), "{leaked}");
        assert!(!leaked.contains("Error:"), "{leaked}");
        assert!(notices.is_empty(), "{notices:?}");
        assert!(returned.app.mesh.get().is_none());
        assert_eq!(
            mesh.take_session_note(&returned).as_deref(),
            Some(SESSION_NOTE)
        );
    });
}

/// Any other refusal still comes back as one warning notice rather than on the
/// terminal, and holds no note.
#[test]
#[serial]
fn an_autostart_refused_for_another_reason_comes_back_as_a_notice() {
    run_async(async {
        let mut ctx = mesh_enabled_ctx();
        ctx.update_app_config(|config| config.mesh.interfaces.clear());

        let (mesh, returned, notices, leaked) = autostart_captured(ctx).await;

        assert!(!leaked.contains("mesh.interfaces is empty"), "{leaked}");
        assert!(!leaked.contains("Error:"), "{leaked}");
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].0, NoticeKind::ToolWarning);
        assert!(
            notices[0].1.contains("mesh.interfaces is empty"),
            "{notices:?}"
        );
        assert!(returned.app.mesh.get().is_none());
        assert_eq!(mesh.take_session_note(&returned), None);
    });
}

/// The note is given once per run: later lines, and a session entered and left
/// again, never bring it back.
#[test]
#[serial]
fn the_session_note_is_taken_once() {
    run_async(async {
        let (mesh, mut returned, _, _) = autostart_captured(mesh_enabled_ctx()).await;

        assert!(mesh.take_session_note(&returned).is_some());
        assert_eq!(mesh.take_session_note(&returned), None);
        assert_eq!(mesh.take_session_note(&returned), None);
        returned.session = Some(Session::default());
        assert_eq!(mesh.take_session_note(&returned), None);
        returned.session = None;
        assert_eq!(mesh.take_session_note(&returned), None);
    });
}

/// The note names the session command in the prefix in force when it is shown.
#[test]
#[serial]
fn the_session_note_follows_the_live_prefix() {
    run_async(async {
        let (mesh, mut returned, _, _) = autostart_captured(mesh_enabled_ctx()).await;
        returned.update_app_config(|config| {
            config.command_prefix = crate::config::CommandPrefix::Slash;
        });

        assert_eq!(
            mesh.take_session_note(&returned).as_deref(),
            Some(SESSION_NOTE.replace(".session", "/session").as_str())
        );
    });
}

/// A node already up when the first line finishes (that line entered a session and
/// joined) makes the note moot; the one chance is spent all the same.
#[cfg(unix)]
#[test]
#[serial]
fn a_node_up_by_the_first_take_spends_the_note_silently() {
    let _guard = TestConfigDirGuard::new("tui-mesh-host-note-node");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (mesh, returned, _, _) = autostart_captured(mesh_enabled_ctx()).await;
        let started = crate::mesh::test_support::started_runtime("tui-note").await;
        returned.app.mesh.install(started.runtime.clone()).unwrap();

        assert_eq!(mesh.take_session_note(&returned), None);
        assert!(returned.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
        assert_eq!(mesh.take_session_note(&returned), None);
    });
}

/// `run_loop.rs` with comment lines dropped and whitespace squeezed out.
fn run_loop_code() -> String {
    include_str!("../run_loop.rs")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect()
}

fn squeezed_code(text: &str) -> String {
    text.split_whitespace().collect()
}

/// Every context a line hands back reaches the host: the turn a quit abandoned, as
/// exiting; the finished turn, exiting when a quit was asked for, which that turn's
/// own exit counts toward; and the rewind, which is never an exit.
#[test]
fn run_loop_hands_every_returned_context_to_the_host() {
    let code = run_loop_code();
    let call = ["mesh.after_", "line("].concat();
    assert_eq!(code.matches(&call).count(), 3, "after_line call sites");
    let unique = |needle: &str| {
        let needle = squeezed_code(needle);
        let first = code
            .find(&needle)
            .unwrap_or_else(|| panic!("{needle} missing from run_loop.rs"));
        assert_eq!(code.rfind(&needle), Some(first), "{needle} not unique");
        first
    };
    unique(
        &[
            "Join::Finished((returned, _)) => { mesh.after_",
            "line(&returned, true); Leave::Abandoned(",
        ]
        .concat(),
    );
    let quit_counted = unique(&["quit_requested |= ", "outcome.exit;"].concat());
    let finished = unique(&["mesh.after_", "line(line_ctx, quit_requested);"].concat());
    assert!(quit_counted < finished);
    unique(
        &[
            "apply_rewind(app, ctx, target); mesh.after_",
            "line(ctx, false);",
        ]
        .concat(),
    );
}

/// The note is taken at one site, right after the finished line's `after_line`, only
/// when no quit is pending, and pushed as a Checkpoint notice.
#[test]
fn the_session_note_follows_only_a_finished_line_that_does_not_quit() {
    let code = run_loop_code();
    let take = ["mesh.take_session_", "note("].concat();
    assert_eq!(
        code.matches(&take).count(),
        1,
        "take_session_note call sites"
    );
    let finished = squeezed_code(&["mesh.after_", "line(line_ctx, quit_requested);"].concat());
    let shown = squeezed_code(
        &[
            "if !quit_requested && let Some(note) = mesh.take_session_",
            "note(line_ctx) { app.transcript.push_notice( app.notice_merge_from(), NoticeKind::Checkpoint, note, ); }",
        ]
        .concat(),
    );
    assert_eq!(code.matches(&[finished, shown].concat()).count(), 1);
}

/// Without a session the start-up join only refuses, so no frame announces it and the
/// splash stays up.
#[test]
fn only_a_join_with_a_session_announces_itself() {
    let code = run_loop_code();
    let announced = squeezed_code(
        &[
            "if ctx.session.is_some() { app.transcript.push_notice( app.notice_merge_from(), ",
            "NoticeKind::Routing, render::plain_text(\"Joining the mesh...\"), );",
        ]
        .concat(),
    );
    assert_eq!(code.matches(&announced).count(), 1);
}

/// A lost task, or a join that panicked, leaves the process without the exit work,
/// so the host lets go of what it can first.
#[test]
fn a_lost_task_lets_go_of_the_mesh() {
    let code = run_loop_code();
    let lost_arm =
        squeezed_code(&["Leave::Lost(err, mut late) => { mesh.leave_", "behind();"].concat());
    assert_eq!(code.matches(&lost_arm).count(), 1);
    let panicked_exit =
        squeezed_code(&["Join::Panicked(err) => { mesh.leave_", "behind();"].concat());
    assert_eq!(code.matches(&panicked_exit).count(), 1);
    let exit_leaving = code
        .find("fnexit_leaving_the_task_behind(")
        .expect("exit_leaving_the_task_behind");
    let exit_end = exit_leaving
        + code[exit_leaving..]
            .find("std::process::exit(0)")
            .expect("exit_leaving_the_task_behind's exit");
    let exit_body = &code[exit_leaving..exit_end];
    let call = ["mesh.leave_", "behind();"].concat();
    assert_eq!(exit_body.matches(&call).count(), 1, "{exit_body}");
    assert_eq!(code.matches(&call).count(), 3, "leave_behind call sites");
}

/// Letting go never waits, so it never stops the node; it does detach the envoy.
#[test]
fn leave_behind_detaches_the_envoy_and_never_waits() {
    let host = include_str!("../mesh_host.rs");
    let start = host
        .find(&["pub(super) fn leave_", "behind(&self) {"].concat())
        .expect("leave_behind");
    let end = start + host[start..].find("\n    }\n").expect("leave_behind's end");
    let body = &host[start..end];
    assert!(body.contains(&["self.envoy.", "detach();"].concat()));
    assert!(!body.contains(".await"), "{body}");
    assert!(!body.contains("stop("), "{body}");
    let doc_start = host[..start].rfind("\n\n").expect("leave_behind's doc");
    assert!(
        host[doc_start..start].contains("The node itself is not stopped"),
        "leave_behind says why it leaves the node running"
    );
}
