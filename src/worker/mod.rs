//! `coyote --worker`: a mesh node with no REPL, no full-screen UI and no envoy. With no
//! envoy attached, every peer message and ask lands in the node's inbox unanswered.

mod artifact_sweep;
mod boxes;
mod fetch_inputs;
mod grant_endings;
mod intake;
pub(crate) mod notices;
pub(crate) mod owner;
mod publish;
mod replies;
mod runs_bridge;
mod scheduler;

use self::artifact_sweep::sweeping;
use self::boxes::Boxes;
use self::intake::WorkIntake;
use self::notices::TaskReports;
use self::runs_bridge::RunsPaths;
use self::scheduler::{Scheduler, SchedulerSetup, WORK_PUBLISH_TIMEOUT};
use crate::config::mesh_config::WorkerConfig;
use crate::config::{MeshConfig, RequestContext, Session};
use crate::mesh::file_share::InputFetcher;
use crate::mesh::message::{FAREWELL_BUDGET, ReplySender};
use crate::mesh::work::artifacts::ArtifactIndex;
use crate::mesh::work::profile::ProfileSet;
use crate::mesh::work::queue::{QueueUnreadable, WorkQueue};
use crate::mesh::work::store::UnreadableKind;
use crate::mesh::{
    MeshPaths, MeshRuntime, MeshSlot, NodeOptions, POST_STOP_GRACE, SHUTDOWN_GRACE, mesh_cache_dir,
};
use crate::sandbox::bail_if_nested;
use crate::sandbox::worker_box::ensure_sbx_ready;
use crate::utils::fs::{ExclusiveLock, create_private_dir_all};
use crate::utils::worker_run_exec;
use anyhow::{Context, Result, anyhow, bail};
use log::warn;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// The most the stop waits: the farewell to peers, then the runtime's two
/// `SHUTDOWN_GRACE` windows, the second of which can run `POST_STOP_GRACE` past its
/// deadline.
const STOP_BUDGET: Duration = FAREWELL_BUDGET
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

/// How long the stop waits for the scheduler's tick in progress to end before it
/// drops the tick at its next await.
const SCHEDULER_STOP_BUDGET: Duration = Duration::from_secs(10);

#[cfg(unix)]
const STOP_HINT: &str = "SIGTERM or Ctrl-C stops it";
#[cfg(windows)]
const STOP_HINT: &str = "Ctrl-C stops it";

pub async fn run_worker(ctx: RequestContext) -> Result<()> {
    // Armed before the checks, so no signal is ever met by the default disposition: one
    // sent during the checks ends the worker there, and a later one waits for the serve.
    let mut signals = StopSignals::install()?;
    let config = &ctx.app.config;
    let worker = config.mesh.worker.clone();
    let (paths, work_root) = absolute_dirs(MeshPaths::from_env(), &worker)?;
    let cache_dir = paths.cache_dir.clone();
    let checks = {
        let (worker, cache_dir) = (worker.clone(), cache_dir.clone());
        move || check_startup(&worker, &cache_dir, bail_if_nested, ensure_sbx_ready)
    };
    let Some((_lock, profiles)) = checks_unless_stopped(checks, signals.recv()).await? else {
        eprintln!("Worker stopped before its node started.");
        return Ok(());
    };
    enter_work_root(&work_root)?;
    let queue = WorkQueue::open(&cache_dir).map_err(queue_refusal)?;
    let boxes = Arc::new(Boxes::default());
    let sessions_lock = Arc::new(Mutex::new(()));
    ctx.app.mesh.offer_work(Arc::new(profiles.clone()));
    let slot = &ctx.app.mesh;
    let reports = TaskReports::worker(slot);
    let config_dir = paths.config_dir.clone();
    let runtime = start(
        slot,
        &config.mesh,
        config.function_calling_support,
        paths,
        &work_root,
        |runtime| {
            slot.set_work_inbox(Arc::new(
                WorkIntake::new(
                    &worker,
                    runtime.trust(),
                    profiles.clone(),
                    queue,
                    cache_dir.clone(),
                    reports.clone(),
                )
                .with_sessions_lock(Arc::clone(&sessions_lock)),
            ));
        },
    )
    .await?;
    let runs = RunsPaths::under(&cache_dir).with_config_dir(&config_dir);
    let index = Arc::new(
        ArtifactIndex::new(&cache_dir, &work_root).with_observer(reports.eviction_observer()),
    );
    let grants = runtime.serving().grants();
    let built = Scheduler::new(SchedulerSetup {
        index: Arc::clone(&index),
        work_root,
        cache_dir,
        config_dir,
        run_timeout_secs: worker.run_timeout_secs,
        runs,
        trust: runtime.trust(),
        profiles,
        boxes,
        sessions_lock,
        replies: Arc::clone(slot) as Arc<dyn ReplySender>,
        inputs: Arc::clone(slot) as Arc<dyn InputFetcher>,
        grants: Arc::clone(&grants),
        worker,
        fetch: config.mesh.fetch.clone(),
        publish_timeout: WORK_PUBLISH_TIMEOUT,
        reports,
    });
    let scheduler = match built {
        Ok(scheduler) => scheduler,
        Err(unreadable) => {
            drop(runtime);
            if let Err(error) = stop_node(slot).await {
                warn!("{error:#}");
            }
            return Err(queue_refusal(unreadable));
        }
    };
    eprintln!(
        "Worker node up as {} (identity {}); {STOP_HINT}.",
        runtime.current_destination_hash(),
        runtime.fingerprint()
    );
    drop(runtime);
    let scheduling = |stop: oneshot::Receiver<()>| {
        sweeping(
            index,
            grants,
            scheduler.run(async {
                let _ = stop.await;
            }),
        )
    };
    serve_until(slot, scheduling, signals.recv()).await?;
    eprintln!("Worker node stopped.");
    Ok(())
}

/// `paths` and the work root made absolute against the launch dir, so every user after
/// `enter_work_root` moves the cwd sees the same dirs.
fn absolute_dirs(paths: MeshPaths, worker: &WorkerConfig) -> Result<(MeshPaths, PathBuf)> {
    let absolute = |path: PathBuf| {
        std::path::absolute(&path)
            .with_context(|| format!("Failed to resolve the path '{}'", path.display()))
    };
    let paths = MeshPaths {
        identity_path: absolute(paths.identity_path)?,
        cache_dir: absolute(paths.cache_dir)?,
        config_dir: absolute(paths.config_dir)?,
    };
    let work_root = absolute(worker.work_root_in(&paths.cache_dir))?;
    Ok((paths, work_root))
}

/// The worker runs in `work_root`, so nothing it resolves against its cwd lands
/// anywhere else.
fn enter_work_root(work_root: &Path) -> Result<()> {
    create_work_root(work_root)?;
    std::env::set_current_dir(work_root)
        .with_context(|| format!("Failed to enter the work root '{}'", work_root.display()))
}

fn create_work_root(work_root: &Path) -> Result<()> {
    create_private_dir_all(work_root)
        .with_context(|| format!("Failed to create the work root '{}'", work_root.display()))
}

fn queue_refusal(unreadable: QueueUnreadable) -> anyhow::Error {
    let what = match unreadable.kind() {
        UnreadableKind::Read(_) => "a work queue it cannot read",
        UnreadableKind::Unversioned(_) | UnreadableKind::Malformed(_) => {
            "a work queue it cannot parse"
        }
        UnreadableKind::Version(_) => "a work queue another version of Coyote wrote",
    };
    anyhow!("The worker does not start on {what}. {unreadable}")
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
    sbx().context(
        "Every work run uses an sbx box, so the worker needs a current sbx; \
         install or upgrade sbx and sign in to it",
    )?;
    let dir = mesh_cache_dir(cache_dir).join("work");
    create_private_dir_all(&dir)
        .with_context(|| format!("Failed to create '{}'", dir.display()))?;
    let lock = ExclusiveLock::acquire(&dir.join("worker.lock"), "worker", Duration::ZERO)
        .context("The worker could not take its lock; if another worker is running on this cache dir, stop it first")?;
    Ok((lock, profiles))
}

/// Starts the node on a session that lives only in memory and installs it in `slot`,
/// calling `before_install` in between: the node takes no peer traffic until it is
/// installed. The slot's hook handle goes to the node, as the REPL's join passes it. A
/// worker-run exec process keeps off the mesh, so it is refused here before anything
/// starts. The node serves `work_root`'s areas to their owners alone, and `work_root` is
/// created before the node starts so it never serves a missing root.
async fn start(
    slot: &Arc<MeshSlot>,
    config: &MeshConfig,
    function_calling_support: bool,
    paths: MeshPaths,
    work_root: &Path,
    before_install: impl FnOnce(&Arc<MeshRuntime>),
) -> Result<Arc<MeshRuntime>> {
    if worker_run_exec() {
        bail!("A worker run's exec stage never starts a mesh node");
    }
    create_work_root(work_root)?;
    let mut session = Session::default();
    let runtime = MeshRuntime::start(
        config,
        function_calling_support,
        &mut session,
        paths,
        NodeOptions {
            hooks: slot.hooks(),
            work_root: Some(work_root.to_path_buf()),
            ..NodeOptions::default()
        },
    )
    .await?;
    before_install(&runtime);
    slot.install(Arc::clone(&runtime))?;
    Ok(runtime)
}

/// Runs the scheduler `scheduling` builds until `shutdown` resolves, then stops it and
/// waits for its tick in progress, dropping that tick at its next await past
/// `SCHEDULER_STOP_BUDGET`, so no tick acts on the node while it goes. Then stops the
/// node in `slot` within `STOP_BUDGET`. The scheduler runs on this task rather than a
/// spawned one because the runs queue calls it makes are not `Send`.
async fn serve_until<F: Future<Output = ()>>(
    slot: &MeshSlot,
    scheduling: impl FnOnce(oneshot::Receiver<()>) -> F,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let (stop, requested) = oneshot::channel();
    let mut scheduler = Box::pin(scheduling(requested));
    let ended = tokio::select! {
        () = &mut scheduler => true,
        () = shutdown => false,
    };
    let _ = stop.send(());
    if !ended
        && tokio::time::timeout(SCHEDULER_STOP_BUDGET, &mut scheduler)
            .await
            .is_err()
    {
        warn!(
            "The work scheduler did not stop within {}s, so its tick is dropped",
            SCHEDULER_STOP_BUDGET.as_secs()
        );
    }
    drop(scheduler);
    stop_node(slot).await
}

async fn stop_node(slot: &MeshSlot) -> Result<()> {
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
    use std::sync::Mutex;

    fn enabled(profiles: Vec<ProfileConfig>) -> WorkerConfig {
        WorkerConfig {
            enabled: true,
            profiles,
            ..WorkerConfig::default()
        }
    }

    fn profile(name: &str, line: &str) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            macro_lines: vec![line.to_string()],
            params: IndexMap::new(),
            run_timeout_secs: None,
            outputs: Vec::new(),
            restartable: false,
            has_sandbox_key: false,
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

    async fn idle_scheduler(stop: oneshot::Receiver<()>) {
        let _ = stop.await;
    }

    #[test]
    fn an_unreadable_queue_refuses_the_start_telling_the_owner_what_is_wrong() {
        let cases: [(&str, &[u8], &str); 4] = [
            ("read", b"", "a work queue it cannot read"),
            ("unversioned", b"[1]", "a work queue it cannot parse"),
            (
                "malformed",
                br#"{"v": 1, "tasks": 3}"#,
                "a work queue it cannot parse",
            ),
            (
                "version",
                br#"{"v": 2, "tasks": []}"#,
                "a work queue another version of Coyote wrote",
            ),
        ];
        for (case, content, what) in cases {
            let tmp = TempDir::new("worker-queue-refusal");
            let path = tmp.path.join("queue.json");
            if case == "read" {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, content).unwrap();
            }
            let Err(unreadable) = WorkQueue::open_in(&tmp.path) else {
                panic!("{case}: the queue opened");
            };
            let kind_matches = match unreadable.kind() {
                UnreadableKind::Read(_) => case == "read",
                UnreadableKind::Unversioned(_) => case == "unversioned",
                UnreadableKind::Malformed(_) => case == "malformed",
                UnreadableKind::Version(_) => case == "version",
            };
            assert!(kind_matches, "{case}: {unreadable}");
            let detail = unreadable.to_string();
            let refusal = queue_refusal(unreadable).to_string();
            assert!(
                refusal.starts_with(&format!("The worker does not start on {what}. ")),
                "{case}: {refusal}"
            );
            assert!(refusal.ends_with(&detail), "{case}: {refusal}");
        }
    }

    #[test]
    fn a_missing_nested_work_root_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("worker-work-root");
        let parent = tmp.path.join("mesh");
        let work_root = parent.join("work");

        create_work_root(&work_root).unwrap();

        assert!(work_root.is_dir());
        for dir in [&work_root, &parent] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
    }

    /// Puts the process back in the dir it was in when dropped. The cwd is process-global,
    /// so a test moving it must be `#[serial]`.
    struct RestoreCwd(PathBuf);

    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[test]
    #[serial]
    fn the_worker_runs_in_its_work_root_creating_it_first() {
        let tmp = TempDir::new("worker-enter-root");
        let work_root = tmp.path.join("mesh").join("work");
        let _restore = RestoreCwd(std::env::current_dir().unwrap());

        enter_work_root(&work_root).unwrap();

        assert_eq!(
            std::env::current_dir().unwrap().canonicalize().unwrap(),
            work_root.canonicalize().unwrap()
        );
    }

    #[test]
    fn a_disabled_worker_refuses_naming_the_setting_before_any_other_check() {
        let tmp = TempDir::new("worker-disabled");
        let mut worker = enabled(vec![profile("bad", "!ls")]);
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
        let worker = enabled(vec![profile("bad", "!ls")]);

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
            profile("first", "!ls"),
            profile("second", "!pwd"),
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
    fn a_worker_refuses_naming_the_fix_when_the_sbx_check_fails() {
        let tmp = TempDir::new("worker-no-sbx");
        let worker = enabled(vec![profile("boxed", "hi")]);

        let error = check_startup(&worker, &tmp.path, passes, || -> Result<()> {
            bail!("`sbx` binary not found in PATH.")
        })
        .unwrap_err();

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("install or upgrade sbx and sign in to it"),
            "{rendered}"
        );
        assert!(!rendered.contains("sandbox: false"), "{rendered}");
        assert!(
            rendered.contains("`sbx` binary not found in PATH."),
            "{rendered}"
        );
        assert!(!lock_path(&tmp).exists());
    }

    #[test]
    fn the_sbx_check_runs_for_every_config_before_the_lock() {
        for profiles in [vec![], vec![profile("one", "hi"), profile("two", "hi")]] {
            let tmp = TempDir::new("worker-sbx-always");
            let checked = std::cell::Cell::new(false);

            let lock = check_startup(&enabled(profiles.clone()), &tmp.path, passes, || {
                assert!(!lock_path(&tmp).exists());
                checked.set(true);
                Ok(())
            })
            .unwrap();

            assert!(checked.get(), "{profiles:?}");
            assert!(lock_path(&tmp).exists());
            drop(lock);

            let error = check_startup(&enabled(profiles), &tmp.path, passes, || -> Result<()> {
                bail!("sbx is not signed in")
            })
            .unwrap_err();
            assert!(format!("{error:#}").contains("sbx is not signed in"));
        }
    }

    #[test]
    fn a_second_worker_on_the_cache_dir_refuses_naming_the_lock_until_the_first_drops_it() {
        let tmp = TempDir::new("worker-lock");
        let worker = enabled(Vec::new());
        let first = check_startup(&worker, &tmp.path, passes, passes).unwrap();

        let error = check_startup(&worker, &tmp.path, passes, passes).unwrap_err();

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
        check_startup(&worker, &tmp.path, passes, passes).unwrap();
    }

    #[test]
    fn relative_dirs_and_work_root_resolve_once_against_the_launch_dir() {
        let launch = std::env::current_dir().unwrap();
        let paths = MeshPaths {
            identity_path: PathBuf::from("config/mesh/identity.key"),
            cache_dir: PathBuf::from("cache"),
            config_dir: PathBuf::from("config"),
        };
        let configured = WorkerConfig {
            work_root: Some(PathBuf::from("srv/jobs")),
            ..enabled(Vec::new())
        };

        let (paths, work_root) = absolute_dirs(paths, &configured).unwrap();

        assert_eq!(paths.identity_path, launch.join("config/mesh/identity.key"));
        assert_eq!(paths.cache_dir, launch.join("cache"));
        assert_eq!(paths.config_dir, launch.join("config"));
        assert_eq!(work_root, launch.join("srv/jobs"));
        let (paths, defaulted) = absolute_dirs(paths, &enabled(Vec::new())).unwrap();
        assert_eq!(defaulted, mesh_cache_dir(&paths.cache_dir).join("work"));
        assert!(defaulted.is_absolute());
    }

    #[tokio::test]
    async fn a_shutdown_during_a_stalled_sbx_check_ends_the_startup_and_frees_the_late_lock() {
        let tmp = TempDir::new("worker-stalled-sbx");
        let worker = enabled(vec![profile("boxed", "hi")]);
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
                move || check_startup(&worker, &cache_dir, passes, passes)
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
    #[serial]
    async fn a_stop_signal_raised_before_serving_begins_ends_the_serve_promptly() {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let mut signals = StopSignals::install().unwrap();
            // SAFETY: raise takes a signal number and touches no memory; the handler
            // `install` registered catches it, so the test process lives on.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            let (slot, _tmp, relay) = started_slot("worker-early-signal").await;

            tokio::time::timeout(
                STOP_BUDGET,
                serve_until(&slot, idle_scheduler, signals.recv()),
            )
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
        let work_root = tmp.path.join("work");
        start(
            &slot,
            &rnsd_config(addr.port()),
            true,
            mesh_paths(&tmp),
            &work_root,
            |_| {},
        )
        .await
        .unwrap();
        assert!(work_root.is_dir());
        (slot, tmp, relay)
    }

    #[tokio::test]
    #[serial]
    async fn the_before_install_hook_runs_on_the_started_node_before_the_slot_holds_it() {
        let (addr, relay, _) = loopback_relay().await;
        let tmp = TempDir::new("worker-before-install");
        let slot = Arc::new(MeshSlot::default());
        let work_root = tmp.path.join("work");
        let mut seen = None;

        let runtime = start(
            &slot,
            &rnsd_config(addr.port()),
            true,
            mesh_paths(&tmp),
            &work_root,
            |runtime| {
                seen = Some((
                    runtime.fingerprint().to_string(),
                    slot.get().is_some(),
                    work_root.is_dir(),
                ));
            },
        )
        .await
        .unwrap();

        assert_eq!(seen, Some((runtime.fingerprint().to_string(), false, true)));
        assert!(slot.get().is_some());
        slot.stop().await.unwrap();
        relay.abort();
    }

    #[tokio::test]
    #[serial]
    async fn a_worker_run_exec_process_never_starts_the_node() {
        let _worker = WorkerRunGuard::set(true);
        let tmp = TempDir::new("worker-exec-no-node");
        let slot = Arc::new(MeshSlot::default());
        let config = MeshConfig::default();
        let work_root = tmp.path.join("work");

        let started = start(&slot, &config, true, mesh_paths(&tmp), &work_root, |_| {
            panic!("the hook ran for a node that must not start")
        });
        let Err(error) = started.await else {
            panic!("a worker-run exec process started a mesh node");
        };

        assert!(
            error.to_string().contains("never starts a mesh node"),
            "{error:#}"
        );
        assert!(slot.get().is_none());
        assert!(!work_root.exists());
    }

    #[tokio::test]
    #[serial]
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
    #[serial]
    async fn serving_waits_for_the_shutdown_and_then_stops_the_node() {
        let (slot, _tmp, relay) = started_slot("worker-serve").await;
        let (stop, stopped) = oneshot::channel::<()>();
        let mut serving = tokio::spawn({
            let slot = Arc::clone(&slot);
            async move {
                serve_until(&slot, idle_scheduler, async {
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

    #[tokio::test]
    #[serial]
    async fn stopping_the_node_empties_the_slot() {
        let (slot, _tmp, relay) = started_slot("worker-stop-node").await;

        stop_node(&slot).await.unwrap();

        assert!(slot.get().is_none());
        relay.abort();
    }

    #[tokio::test]
    #[serial]
    async fn the_schedulers_tick_in_progress_ends_before_the_node_stops() {
        let (slot, _tmp, relay) = started_slot("worker-scheduler-first").await;
        let ticks = Arc::new(Mutex::new(Vec::new()));
        let scheduling = |stop: oneshot::Receiver<()>| {
            let (slot, ticks) = (Arc::clone(&slot), Arc::clone(&ticks));
            async move {
                let _ = stop.await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                ticks.lock().unwrap().push(slot.get().is_some());
            }
        };

        tokio::time::timeout(
            STOP_BUDGET,
            serve_until(&slot, scheduling, std::future::ready(())),
        )
        .await
        .expect("the stop finishes within its budget")
        .unwrap();

        assert_eq!(*ticks.lock().unwrap(), [true]);
        assert!(slot.get().is_none());
        relay.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_scheduler_that_will_not_stop_is_dropped_past_its_budget_before_the_node_stops() {
        struct SetOnDrop(Arc<Mutex<bool>>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = true;
            }
        }
        let dropped = Arc::new(Mutex::new(false));
        let guard = SetOnDrop(Arc::clone(&dropped));
        let slot = MeshSlot::default();
        let started = tokio::time::Instant::now();

        serve_until(
            &slot,
            |_stop| async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            },
            std::future::ready(()),
        )
        .await
        .unwrap();

        assert!(*dropped.lock().unwrap());
        assert!(started.elapsed() >= SCHEDULER_STOP_BUDGET);
    }
}
