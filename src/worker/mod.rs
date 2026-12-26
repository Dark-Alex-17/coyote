//! `coyote --worker`: a mesh node with no REPL, no full-screen UI and no envoy. With no
//! envoy attached, every peer message and ask lands in the node's inbox unanswered.

mod boxes;
mod fetch_inputs;
mod intake;
pub(crate) mod notices;
pub(crate) mod owner;
mod publish;
mod replies;
mod runs_bridge;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "run_worker does not start the scheduler yet")
)]
mod scheduler;

use crate::config::mesh_config::WorkerConfig;
use crate::config::{MeshConfig, RequestContext, Session};
use crate::mesh::message::FAREWELL_BUDGET;
use crate::mesh::work::profile::ProfileSet;
use crate::mesh::{
    MeshPaths, MeshRuntime, MeshSlot, NodeOptions, POST_STOP_GRACE, SHUTDOWN_GRACE, mesh_cache_dir,
};
use crate::sandbox::{bail_if_nested, ensure_sbx_installed};
use crate::utils::fs::{ExclusiveLock, create_private_dir_all};
use crate::utils::worker_run_exec;
use anyhow::{Context, Result, bail};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The most the stop waits: the farewell to peers, then the runtime's two
/// `SHUTDOWN_GRACE` windows, the second of which can run `POST_STOP_GRACE` past its
/// deadline.
const STOP_BUDGET: Duration = FAREWELL_BUDGET
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

#[cfg(unix)]
const STOP_HINT: &str = "SIGTERM or Ctrl-C stops it";
#[cfg(windows)]
const STOP_HINT: &str = "Ctrl-C stops it";

pub async fn run_worker(ctx: RequestContext) -> Result<()> {
    // Armed before the checks, so no signal is ever met by the default disposition: one
    // sent during the checks ends the worker there, and a later one waits for the serve.
    let mut signals = StopSignals::install()?;
    let config = &ctx.app.config;
    let paths = MeshPaths::from_env();
    let worker = config.mesh.worker.clone();
    let cache_dir = paths.cache_dir.clone();
    let checks = move || check_startup(&worker, &cache_dir, bail_if_nested, ensure_sbx_installed);
    let Some((_lock, profiles)) = checks_unless_stopped(checks, signals.recv()).await? else {
        eprintln!("Worker stopped before its node started.");
        return Ok(());
    };
    ctx.app.mesh.offer_work(Arc::new(profiles));
    let runtime = start(
        &ctx.app.mesh,
        &config.mesh,
        config.function_calling_support,
        paths,
    )
    .await?;
    eprintln!(
        "Worker node up as {} (identity {}); {STOP_HINT}.",
        runtime.current_destination_hash(),
        runtime.fingerprint()
    );
    drop(runtime);
    serve_until(&ctx.app.mesh, signals.recv()).await?;
    eprintln!("Worker node stopped.");
    Ok(())
}

/// Runs the blocking `checks` on their own thread and returns `None` if `shutdown`
/// resolves first. Checks cut off that way are not cancelled: they finish on their
/// thread and their result, a late lock included, is dropped there. Nothing waits for
/// them because the worker's caller ends the process without dropping the runtime.
async fn checks_unless_stopped<T: Send + 'static>(
    checks: impl FnOnce() -> Result<T> + Send + 'static,
    shutdown: impl Future<Output = ()>,
) -> Result<Option<T>> {
    tokio::select! {
        finished = tokio::task::spawn_blocking(checks) => {
            finished.context("The worker's startup checks did not finish")?.map(Some)
        }
        () = shutdown => Ok(None),
    }
}

/// Refuses a worker that must not start, and otherwise returns the lock that keeps a
/// second worker off `cache_dir` for as long as it is held, beside the compiled profiles.
/// Nothing here waits on the user: `sbx` runs with no stdin and every other check is
/// config, env or a file lock.
fn check_startup(
    worker: &WorkerConfig,
    cache_dir: &Path,
    nested: impl FnOnce() -> Result<()>,
    sbx: impl FnOnce() -> Result<()>,
) -> Result<(ExclusiveLock, ProfileSet)> {
    if !worker.enabled {
        bail!(
            "mesh.worker.enabled is false, so the worker does not start; set mesh.worker.enabled: true in config.yaml"
        );
    }
    nested()?;
    let profiles = match ProfileSet::compile(worker) {
        Ok(profiles) => profiles,
        Err(errors) => {
            let lines: Vec<String> = errors.iter().map(|error| format!("  {error}")).collect();
            bail!(
                "The worker does not start until mesh.worker.profiles is fixed in config.yaml:\n{}",
                lines.join("\n")
            );
        }
    };
    if worker.profiles.iter().any(|profile| profile.sandbox) {
        sbx().context(
            "A profile in mesh.worker.profiles runs sandboxed, which needs a current sbx; \
             install or upgrade it, or set sandbox: false on every profile",
        )?;
    }
    let dir = mesh_cache_dir(cache_dir).join("work");
    create_private_dir_all(&dir)
        .with_context(|| format!("Failed to create '{}'", dir.display()))?;
    let lock = ExclusiveLock::acquire(&dir.join("worker.lock"), "worker", Duration::ZERO)
        .context("The worker could not take its lock; if another worker is running on this cache dir, stop it first")?;
    Ok((lock, profiles))
}

/// Starts the node on a session that lives only in memory and installs it in `slot`.
/// The slot's hook handle goes to the node, as the REPL's join passes it. A worker-run
/// exec process keeps off the mesh, so it is refused here before anything starts.
async fn start(
    slot: &Arc<MeshSlot>,
    config: &MeshConfig,
    function_calling_support: bool,
    paths: MeshPaths,
) -> Result<Arc<MeshRuntime>> {
    if worker_run_exec() {
        bail!("A worker run's exec stage never starts a mesh node");
    }
    let mut session = Session::default();
    let runtime = MeshRuntime::start(
        config,
        function_calling_support,
        &mut session,
        paths,
        NodeOptions {
            hooks: slot.hooks(),
            ..NodeOptions::default()
        },
    )
    .await?;
    slot.install(Arc::clone(&runtime))?;
    Ok(runtime)
}

/// Serves until `shutdown` resolves, then stops the node in `slot` within `STOP_BUDGET`.
async fn serve_until(slot: &MeshSlot, shutdown: impl Future<Output = ()>) -> Result<()> {
    shutdown.await;
    match tokio::time::timeout(STOP_BUDGET, slot.stop()).await {
        Ok(stopped) => stopped.map(drop),
        Err(_) => bail!(
            "The worker's mesh node did not stop within {}s; the process exits anyway and \
             the worker can be started again",
            STOP_BUDGET.as_secs()
        ),
    }
}

#[cfg(unix)]
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

#[cfg(windows)]
struct StopSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl StopSignals {
    fn install() -> Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn recv(&mut self) {
        self.ctrl_c.recv().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::mesh_config::ProfileConfig;
    use crate::function::user_interaction::WorkerRunGuard;
    use crate::mesh::message::PeerKind;
    use crate::mesh::test_support::{
        TempDir, loopback_relay, mesh_paths, peer_message, rnsd_config,
    };
    use crate::supervisor::mailbox::EnvelopePayload;
    use indexmap::IndexMap;
    use serial_test::serial;
    use tokio::sync::oneshot;

    fn enabled(profiles: Vec<ProfileConfig>) -> WorkerConfig {
        WorkerConfig {
            enabled: true,
            profiles,
            ..WorkerConfig::default()
        }
    }

    fn profile(name: &str, line: &str, sandbox: bool) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            macro_lines: vec![line.to_string()],
            params: IndexMap::new(),
            run_timeout_secs: None,
            outputs: Vec::new(),
            sandbox,
            restartable: false,
        }
    }

    fn passes() -> Result<()> {
        Ok(())
    }

    fn never_runs() -> Result<()> {
        panic!("a check ran that should have been skipped")
    }

    fn lock_path(tmp: &TempDir) -> std::path::PathBuf {
        mesh_cache_dir(&tmp.path).join("work").join("worker.lock")
    }

    #[test]
    fn a_disabled_worker_refuses_naming_the_setting_before_any_other_check() {
        let tmp = TempDir::new("worker-disabled");
        let mut worker = enabled(vec![profile("bad", "!ls", true)]);
        worker.enabled = false;

        let error = check_startup(&worker, &tmp.path, never_runs, never_runs).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("set mesh.worker.enabled: true in config.yaml"),
            "{error:#}"
        );
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn a_nested_worker_refuses_before_its_profiles_are_compiled() {
        let tmp = TempDir::new("worker-nested");
        let worker = enabled(vec![profile("bad", "!ls", true)]);

        let error = check_startup(
            &worker,
            &tmp.path,
            || -> Result<()> { bail!("Refusing to nest sandboxes") },
            never_runs,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "Refusing to nest sandboxes");
        assert!(!lock_path(&tmp).exists());
    }

    #[test]
    fn bad_profiles_refuse_with_every_error_named_by_profile_and_key() {
        let tmp = TempDir::new("worker-bad-profile");
        let worker = enabled(vec![
            profile("first", "!ls", true),
            profile("second", "!pwd", true),
        ]);

        let error = check_startup(&worker, &tmp.path, passes, never_runs).unwrap_err();

        let rendered = error.to_string();
        for profile in ["first", "second"] {
            assert!(
                rendered.contains(&format!("mesh.worker.profiles[{profile}].macro[")),
                "{rendered}"
            );
        }
        assert!(rendered.contains("is a shell command"), "{rendered}");
        assert!(!lock_path(&tmp).exists());
    }

    #[test]
    fn a_sandboxed_profile_refuses_when_the_sbx_check_fails() {
        let tmp = TempDir::new("worker-no-sbx");
        let worker = enabled(vec![
            profile("open", "hi", false),
            profile("boxed", "hi", true),
        ]);

        let error = check_startup(&worker, &tmp.path, passes, || -> Result<()> {
            bail!("`sbx` binary not found in PATH.")
        })
        .unwrap_err();

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("set sandbox: false on every profile"),
            "{rendered}"
        );
        assert!(
            rendered.contains("`sbx` binary not found in PATH."),
            "{rendered}"
        );
        assert!(!lock_path(&tmp).exists());
    }

    #[test]
    fn no_sbx_check_runs_when_no_profile_is_sandboxed() {
        for profiles in [
            vec![],
            vec![profile("open", "hi", false), profile("also", "hi", false)],
        ] {
            let tmp = TempDir::new("worker-unsandboxed");

            let lock = check_startup(&enabled(profiles), &tmp.path, passes, never_runs).unwrap();

            assert!(lock_path(&tmp).exists());
            drop(lock);
        }
    }

    #[test]
    fn a_second_worker_on_the_cache_dir_refuses_naming_the_lock_until_the_first_drops_it() {
        let tmp = TempDir::new("worker-lock");
        let worker = enabled(Vec::new());
        let first = check_startup(&worker, &tmp.path, passes, never_runs).unwrap();

        let error = check_startup(&worker, &tmp.path, passes, never_runs).unwrap_err();

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("if another worker is running on this cache dir, stop it first"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&lock_path(&tmp).display().to_string()),
            "{rendered}"
        );
        drop(first);
        check_startup(&worker, &tmp.path, passes, never_runs).unwrap();
    }

    #[tokio::test]
    async fn a_shutdown_during_a_stalled_sbx_check_ends_the_startup_and_frees_the_late_lock() {
        let tmp = TempDir::new("worker-stalled-sbx");
        let worker = enabled(vec![profile("boxed", "hi", true)]);
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let (stop, stopped) = oneshot::channel::<()>();
        let checks = {
            let worker = worker.clone();
            let cache_dir = tmp.path.clone();
            move || {
                check_startup(&worker, &cache_dir, passes, move || {
                    let _ = stalled.recv();
                    Ok(())
                })
            }
        };
        let mut startup = tokio::spawn(checks_unless_stopped(checks, async {
            let _ = stopped.await;
        }));

        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut startup)
                .await
                .is_err(),
            "the startup ended while the sbx check was stalled"
        );
        stop.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), startup)
            .await
            .expect("the shutdown ends the startup promptly")
            .unwrap()
            .unwrap();
        assert!(outcome.is_none());

        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while check_startup(&worker, &tmp.path, passes, passes).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock the cut-off checks took was never dropped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn checks_that_finish_first_hand_on_their_lock_or_their_refusal() {
        let tmp = TempDir::new("worker-checks-first");
        let worker = enabled(Vec::new());
        let pending = std::future::pending::<()>;

        let lock = checks_unless_stopped(
            {
                let worker = worker.clone();
                let cache_dir = tmp.path.clone();
                move || check_startup(&worker, &cache_dir, passes, never_runs)
            },
            pending(),
        )
        .await
        .unwrap();
        assert!(lock.is_some());

        let error = checks_unless_stopped(
            || -> Result<()> { bail!("Refusing to nest sandboxes") },
            pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "Refusing to nest sandboxes");
    }

    #[tokio::test]
    async fn a_stop_signal_raised_before_serving_begins_ends_the_serve_promptly() {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let mut signals = StopSignals::install().unwrap();
            // SAFETY: raise takes a signal number and touches no memory; the handler
            // `install` registered catches it, so the test process lives on.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            let (slot, _tmp, relay) = started_slot("worker-early-signal").await;

            tokio::time::timeout(STOP_BUDGET, serve_until(&slot, signals.recv()))
                .await
                .expect("the buffered signal ends the serve")
                .unwrap();
            assert!(slot.get().is_none());
            relay.abort();
        }
    }

    async fn started_slot(tag: &str) -> (Arc<MeshSlot>, TempDir, tokio::task::JoinHandle<()>) {
        let (addr, relay, _) = loopback_relay().await;
        let tmp = TempDir::new(tag);
        let slot = Arc::new(MeshSlot::default());
        start(&slot, &rnsd_config(addr.port()), true, mesh_paths(&tmp))
            .await
            .unwrap();
        (slot, tmp, relay)
    }

    #[tokio::test]
    #[serial]
    async fn a_worker_run_exec_process_never_starts_the_node() {
        let _worker = WorkerRunGuard::set(true);
        let tmp = TempDir::new("worker-exec-no-node");
        let slot = Arc::new(MeshSlot::default());

        let Err(error) = start(&slot, &MeshConfig::default(), true, mesh_paths(&tmp)).await else {
            panic!("a worker-run exec process started a mesh node");
        };

        assert!(
            error.to_string().contains("never starts a mesh node"),
            "{error:#}"
        );
        assert!(slot.get().is_none());
    }

    #[tokio::test]
    async fn the_worker_node_attaches_no_envoy_and_keeps_messages_and_asks_in_its_inbox() {
        let (slot, _tmp, relay) = started_slot("worker-inbox").await;
        assert!(slot.get().is_some());
        assert!(!slot.envoy_attached());

        slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
        slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));

        let (envelopes, _) = slot.peer_inbox().drain();
        let ids: Vec<&str> = envelopes
            .iter()
            .map(|envelope| match &envelope.payload {
                EnvelopePayload::Peer(message) => message.message_id.as_str(),
                other => panic!("not a peer envelope: {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["m-1", "a-1"]);
        slot.stop().await.unwrap();
        relay.abort();
    }

    #[tokio::test]
    async fn serving_waits_for_the_shutdown_and_then_stops_the_node() {
        let (slot, _tmp, relay) = started_slot("worker-serve").await;
        let (stop, stopped) = oneshot::channel::<()>();
        let mut serving = tokio::spawn({
            let slot = Arc::clone(&slot);
            async move {
                serve_until(&slot, async {
                    let _ = stopped.await;
                })
                .await
            }
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut serving)
                .await
                .is_err(),
            "serving ended before the shutdown"
        );
        assert!(slot.get().is_some());

        stop.send(()).unwrap();
        tokio::time::timeout(STOP_BUDGET, serving)
            .await
            .expect("the stop finishes within its budget")
            .unwrap()
            .unwrap();
        assert!(slot.get().is_none());
        relay.abort();
    }
}
