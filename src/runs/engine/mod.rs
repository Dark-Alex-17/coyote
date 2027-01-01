//! The pueue boundary: the only code that names `pueue` or `pueue_lib`, and
//! none of their types leaves it.

mod convert;
pub(crate) mod daemon;

use super::model::{GroupSummary, RunId, RunsSnapshot};
use super::paths::RunsPaths;
use crate::utils::fs::ExclusiveLock;
use crate::utils::get_env_name;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local};
use pueue_lib::log::get_log_path;
use pueue_lib::message::{
    AddRequest, CleanRequest, EnqueueRequest, GroupRequest, KillRequest, ParallelRequest,
    PauseRequest, ShutdownRequest, Signal, StartRequest, StashRequest, TaskSelection,
};
use pueue_lib::network::socket::ConnectionSettings;
use pueue_lib::secret::read_shared_secret;
use pueue_lib::state::PUEUE_DEFAULT_GROUP;
use pueue_lib::{Client, Request, Response, Settings, State};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A listener that accepts and then stays silent must not hang the caller.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a started daemon has to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// pueue's task loop notices a shutdown request within 300 ms; this also
/// covers saving its state on the way out.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Long enough for every waiting client to queue behind one start, or a
/// stop and a start when the daemon is replaced.
const AUTOSTART_LOCK_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(50);
/// A daemon that exits before it answers is restarted, up to this many
/// starts in all, within `START_TIMEOUT`.
const START_ATTEMPTS: usize = 3;
/// A pause before each restart, so whatever made the last daemon exit has
/// time to clear instead of the attempts running out in a few milliseconds.
const RESTART_BACKOFF: Duration = Duration::from_millis(300);
const DAEMON_FLAG: &str = "--runs-daemon";

/// What `daemon.json` records about the daemon that last started.
#[derive(Deserialize)]
struct RecordedDaemon {
    version: String,
}

/// A run to queue. The engine command is not part of it: every run starts
/// as `coyote --runs-exec`, which reads the invocation from the run's
/// record.
pub(crate) struct AddSpec {
    pub(crate) run_id: RunId,
    pub(crate) envs: HashMap<String, String>,
    pub(crate) group: String,
    pub(crate) label: Option<String>,
    pub(crate) priority: Option<i32>,
    /// Holds the run as waiting until this time.
    pub(crate) enqueue_at: Option<DateTime<Local>>,
    pub(crate) stashed: bool,
    /// Starts the run at once, past its group's parallel limit.
    pub(crate) start_immediately: bool,
    /// Engine task ids, as `Engine::add` returns them.
    pub(crate) dependencies: Vec<usize>,
    pub(crate) cwd: PathBuf,
}

/// A signal `Engine::kill` sends in place of the engine's outright kill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunSignal {
    Term,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EngineError {
    DefaultGroup,
    NoGroup(String),
    NoRun(RunId),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DefaultGroup => write!(f, "The '{PUEUE_DEFAULT_GROUP}' group cannot be removed"),
            Self::NoGroup(name) => write!(f, "There is no runs group '{name}'"),
            Self::NoRun(id) => write!(f, "There is no run {id}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// A connection to the runs daemon.
pub(crate) struct Engine {
    client: Client,
    paths: RunsPaths,
}

impl Engine {
    /// Connects to the daemon serving `paths` with the settings it saved.
    /// Never starts a daemon.
    pub(crate) async fn connect(paths: &RunsPaths) -> Result<Self> {
        #[cfg(unix)]
        paths.check_socket_path()?;
        let settings = read_settings(paths)?;
        let secret = read_shared_secret(&settings.shared.shared_secret_path())
            .context("Failed to read the runs daemon's secret")?;
        let connection = ConnectionSettings::try_from(settings.shared)
            .context("Failed to resolve the runs daemon's address")?;
        let client = tokio::time::timeout(CONNECT_TIMEOUT, Client::new(connection, &secret, false))
            .await
            .context("Timed out connecting to the runs daemon")?
            .map_err(|error| anyhow!("Failed to connect to the runs daemon: {error:#}"))?;
        Ok(Self {
            client,
            paths: paths.clone(),
        })
    }

    /// Connects to the daemon serving `paths`, starting one when none
    /// answers and replacing an idle one from another Coyote version.
    /// Clients take turns under the autostart lock, so concurrent callers
    /// start one daemon between them.
    pub(crate) async fn connect_or_start(paths: &RunsPaths) -> Result<Self> {
        let (engine, _autostart) = Self::connect_or_start_locked(paths).await?;
        Ok(engine)
    }

    /// `connect_or_start`, handing back the autostart lock as well. No other
    /// client replaces the daemon while the caller holds it, so a run added
    /// before the lock drops is never killed by a replacement that found the
    /// daemon idle a moment earlier.
    pub(crate) async fn connect_or_start_locked(
        paths: &RunsPaths,
    ) -> Result<(Self, ExclusiveLock)> {
        daemon::create_runs_dir(paths)?;
        let lock_path = paths.autostart_lock();
        let autostart = tokio::task::spawn_blocking(move || {
            ExclusiveLock::acquire(&lock_path, "runs daemon autostart", AUTOSTART_LOCK_WAIT)
        })
        .await
        .context("The runs daemon autostart lock wait failed")??;
        let engine = match Self::connect(paths).await {
            Ok(engine) => engine.replace_if_outdated(paths).await?,
            Err(_) => {
                // A refused socket path would refuse the started daemon too,
                // and would leave the reason in the daemon log instead of here.
                #[cfg(unix)]
                paths.check_socket_path_before_start()?;
                let (engine, pid) = start_daemon(paths).await?;
                eprintln!("Started the runs daemon (pid {pid})");
                engine
            }
        };
        Ok((engine, autostart))
    }

    /// The connection proves the daemon is alive, so `daemon.json` is its
    /// own record. An outdated daemon with active runs keeps serving,
    /// because a shutdown kills running runs and interrupts queued and
    /// delayed ones. A missing or unreadable record leaves the version
    /// unknown, which counts as outdated; the replacement writes a fresh
    /// record.
    async fn replace_if_outdated(mut self, paths: &RunsPaths) -> Result<Self> {
        let recorded = recorded_version(paths);
        if recorded.as_deref() == Some(env!("CARGO_PKG_VERSION")) {
            return Ok(self);
        }
        if self.has_active_runs().await? {
            if let Some(recorded) = recorded {
                eprintln!(
                    "The runs daemon is from Coyote {recorded}; it updates when the active runs finish."
                );
            }
            return Ok(self);
        }
        #[cfg(unix)]
        paths.check_socket_path_before_start()?;
        self.shutdown().await?;
        drop(self);
        wait_until_stopped(paths).await?;
        let (engine, _) = start_daemon(paths).await?;
        Ok(engine)
    }

    /// The number of runs the daemon holds.
    pub(crate) async fn status(&mut self) -> Result<usize> {
        Ok(self.state().await?.tasks.len())
    }

    /// Every group and every Coyote run the daemon holds.
    pub(crate) async fn snapshot(&mut self) -> Result<RunsSnapshot> {
        let state = self.state().await?;
        Ok(convert::snapshot(&state, &self.paths))
    }

    /// Every group, in name order.
    pub(crate) async fn groups(&mut self) -> Result<Vec<GroupSummary>> {
        Ok(self.snapshot().await?.group_summaries())
    }

    /// Asks the daemon to stop. It answers first and then exits, killing
    /// any run still going.
    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.send_for_success(ShutdownRequest::Graceful, "stop")
            .await
    }

    pub(crate) async fn has_active_runs(&mut self) -> Result<bool> {
        Ok(self
            .state()
            .await?
            .tasks
            .values()
            .any(|task| convert::is_active(&task.status)))
    }

    async fn state(&mut self) -> Result<Box<State>> {
        match self.send(Request::Status, "status").await? {
            Response::Status(state) => Ok(state),
            other => bail!("The runs daemon answered the status request with {other:?}"),
        }
    }

    /// Sends `request` and reads the answer, turning a refusal into an
    /// error. `action` names the request in errors.
    async fn send(&mut self, request: impl Into<Request>, action: &str) -> Result<Response> {
        self.client
            .send_request(request.into())
            .await
            .with_context(|| format!("Failed to send the {action} request to the runs daemon"))?;
        let response = self.client.receive_response().await.with_context(|| {
            format!("Failed to read the runs daemon's answer to the {action} request")
        })?;
        if let Response::Failure(message) = response {
            bail!("The runs daemon refused the {action} request: {message}");
        }
        Ok(response)
    }

    async fn send_for_success(&mut self, request: impl Into<Request>, action: &str) -> Result<()> {
        match self.send(request, action).await? {
            Response::Success(_) => Ok(()),
            other => bail!("The runs daemon answered the {action} request with {other:?}"),
        }
    }
}

impl Engine {
    /// Queues a run and returns its engine task id.
    pub(crate) async fn add(&mut self, spec: AddSpec) -> Result<usize> {
        let exe = std::env::current_exe().context("Failed to find the coyote binary")?;
        let exe = exe
            .to_str()
            .with_context(|| format!("The coyote binary path '{}' is not UTF-8", exe.display()))?;
        self.add_task(spec, runs_exec_command(exe)).await
    }

    /// `add` with a plain shell command, for runs the test harness binary
    /// cannot execute.
    #[cfg(test)]
    pub(crate) async fn add_with_command(&mut self, spec: AddSpec, command: &str) -> Result<usize> {
        self.add_task(spec, command.to_string()).await
    }

    async fn add_task(&mut self, spec: AddSpec, command: String) -> Result<usize> {
        self.ensure_group(&spec.group).await?;
        let mut envs = spec.envs;
        // Overwrites the COYOTE_RUN_ID a run submitted from inside another run would carry over.
        envs.insert(convert::RUN_ID_ENV.to_string(), spec.run_id.to_string());
        let request = AddRequest {
            command,
            path: spec.cwd,
            envs,
            start_immediately: spec.start_immediately,
            stashed: spec.stashed,
            group: spec.group,
            enqueue_at: spec.enqueue_at,
            dependencies: spec.dependencies,
            priority: spec.priority,
            label: spec.label,
        };
        match self.send(request, "add").await? {
            Response::AddedTask(added) => Ok(added.task_id),
            other => bail!("The runs daemon answered the add request with {other:?}"),
        }
    }

    /// Starts queued or stashed runs and resumes paused ones.
    pub(crate) async fn start(&mut self, ids: &[RunId]) -> Result<()> {
        let tasks = TaskSelection::TaskIds(self.task_ids(ids).await?);
        self.send_for_success(StartRequest { tasks }, "start").await
    }

    /// Resumes a paused group and its paused runs.
    pub(crate) async fn start_group(&mut self, name: &str) -> Result<()> {
        self.ensure_group(name).await?;
        let tasks = TaskSelection::Group(name.to_string());
        self.send_for_success(StartRequest { tasks }, "start").await
    }

    pub(crate) async fn pause(&mut self, ids: &[RunId]) -> Result<()> {
        let tasks = TaskSelection::TaskIds(self.task_ids(ids).await?);
        self.send_for_success(PauseRequest { tasks, wait: false }, "pause")
            .await
    }

    /// Stops the group starting runs and lets its running runs finish.
    pub(crate) async fn pause_group(&mut self, name: &str) -> Result<()> {
        self.ensure_group(name).await?;
        let tasks = TaskSelection::Group(name.to_string());
        self.send_for_success(PauseRequest { tasks, wait: true }, "pause")
            .await
    }

    /// Kills running runs, or sends them `signal` instead.
    pub(crate) async fn kill(&mut self, ids: &[RunId], signal: Option<RunSignal>) -> Result<()> {
        let tasks = TaskSelection::TaskIds(self.task_ids(ids).await?);
        let signal = signal.map(|signal| match signal {
            RunSignal::Term => Signal::SigTerm,
        });
        self.send_for_success(KillRequest { tasks, signal }, "kill")
            .await
    }

    /// Removes runs that are not running or paused.
    pub(crate) async fn remove(&mut self, ids: &[RunId]) -> Result<()> {
        let tasks = self.task_ids(ids).await?;
        self.send_for_success(Request::Remove(tasks), "remove")
            .await
    }

    /// Moves queued runs to stashed.
    pub(crate) async fn stash(&mut self, ids: &[RunId]) -> Result<()> {
        let tasks = TaskSelection::TaskIds(self.task_ids(ids).await?);
        let request = StashRequest {
            tasks,
            enqueue_at: None,
        };
        self.send_for_success(request, "stash").await
    }

    /// Moves stashed or delayed runs to queued.
    pub(crate) async fn enqueue(&mut self, ids: &[RunId]) -> Result<()> {
        let tasks = TaskSelection::TaskIds(self.task_ids(ids).await?);
        let request = EnqueueRequest {
            tasks,
            enqueue_at: None,
        };
        self.send_for_success(request, "enqueue").await
    }

    /// Removes the group's finished runs.
    pub(crate) async fn clean(&mut self, group: &str) -> Result<()> {
        self.ensure_group(group).await?;
        let request = CleanRequest {
            successful_only: false,
            group: Some(group.to_string()),
        };
        self.send_for_success(request, "clean").await
    }

    pub(crate) async fn group_add(&mut self, name: &str, parallel: usize) -> Result<()> {
        let request = GroupRequest::Add {
            name: name.to_string(),
            parallel_tasks: Some(parallel),
        };
        self.send_for_success(request, "group add").await
    }

    /// Removes a group that holds no runs.
    pub(crate) async fn group_remove(&mut self, name: &str) -> Result<()> {
        if name == PUEUE_DEFAULT_GROUP {
            return Err(EngineError::DefaultGroup.into());
        }
        self.ensure_group(name).await?;
        self.send_for_success(GroupRequest::Remove(name.to_string()), "group remove")
            .await
    }

    pub(crate) async fn set_parallel(&mut self, group: &str, parallel: usize) -> Result<()> {
        self.ensure_group(group).await?;
        let request = ParallelRequest {
            parallel_tasks: parallel,
            group: group.to_string(),
        };
        self.send_for_success(request, "parallel").await
    }

    /// The engine's log file for a run, which grows while the run goes.
    pub(crate) async fn follow_log_path(&mut self, id: RunId) -> Result<PathBuf> {
        let state = self.state().await?;
        let task = task_id(&state, id).ok_or(EngineError::NoRun(id))?;
        Ok(get_log_path(task, &self.paths.engine_dir()))
    }

    async fn ensure_group(&mut self, name: &str) -> Result<()> {
        if self.state().await?.groups.contains_key(name) {
            Ok(())
        } else {
            Err(EngineError::NoGroup(name.to_string()).into())
        }
    }

    /// The engine task ids of `ids`, as `AddSpec::dependencies` takes them.
    pub(crate) async fn task_ids(&mut self, ids: &[RunId]) -> Result<Vec<usize>> {
        let state = self.state().await?;
        ids.iter()
            .map(|&id| task_id(&state, id).ok_or_else(|| EngineError::NoRun(id).into()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) async fn task_envs(&mut self, id: RunId) -> Result<HashMap<String, String>> {
        let mut state = self.state().await?;
        let task = task_id(&state, id).ok_or(EngineError::NoRun(id))?;
        Ok(state
            .tasks
            .remove(&task)
            .map(|task| task.envs)
            .unwrap_or_default())
    }
}

fn task_id(state: &State, id: RunId) -> Option<usize> {
    state
        .tasks
        .values()
        .find(|task| {
            task.envs
                .get(convert::RUN_ID_ENV)
                .and_then(|value| value.parse().ok())
                == Some(id.0)
        })
        .map(|task| task.id)
}

/// The engine command for every run. The engine hands it to `sh -c`, or
/// to PowerShell on Windows.
fn runs_exec_command(exe: &str) -> String {
    if cfg!(windows) {
        powershell_command(exe)
    } else {
        posix_command(exe)
    }
}

fn posix_command(exe: &str) -> String {
    format!("'{}' --runs-exec", exe.replace('\'', r"'\''"))
}

fn powershell_command(exe: &str) -> String {
    format!("& '{}' --runs-exec", exe.replace('\'', "''"))
}

fn read_settings(paths: &RunsPaths) -> Result<Settings> {
    let file = paths.settings_file();
    let (settings, _) = Settings::read(&Some(file.clone()))
        .with_context(|| format!("Failed to read the runs settings '{}'", file.display()))?;
    Ok(settings)
}

fn recorded_version(paths: &RunsPaths) -> Option<String> {
    let text = std::fs::read_to_string(paths.daemon_info()).ok()?;
    let recorded: RecordedDaemon = serde_json::from_str(&text).ok()?;
    Some(recorded.version)
}

/// Starts a daemon on `paths` and connects to it, returning the connection
/// and the daemon's pid. The child handle is dropped once the daemon
/// answers: std neither kills nor waits on drop, and when this short-lived
/// client exits the daemon is reparented and reaped by the system. A child
/// that exits early is reaped by `try_wait`.
async fn start_daemon(paths: &RunsPaths) -> Result<(Engine, u32)> {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut child = spawn_daemon(paths)?;
    let mut attempts = 1;
    loop {
        if let Ok(engine) = Engine::connect(paths).await {
            return Ok((engine, child.id()));
        }
        if let Some(status) = child
            .try_wait()
            .context("Failed to check on the runs daemon")?
        {
            if attempts == START_ATTEMPTS || Instant::now() >= deadline {
                bail!(
                    "The runs daemon exited with {status} before it answered; see '{}'",
                    paths.daemon_log().display()
                );
            }
            tokio::time::sleep(RESTART_BACKOFF).await;
            child = spawn_daemon(paths)?;
            attempts += 1;
        } else if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "The runs daemon did not answer within {START_TIMEOUT:?}; see '{}'",
                paths.daemon_log().display()
            );
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Runs this binary as `coyote --runs-daemon` in its own session (Unix) or
/// detached from the console (Windows), so it outlives the client. Its only
/// stdio is the daemon log, so a caller reading the client's output is never
/// held open by the daemon.
fn spawn_daemon(paths: &RunsPaths) -> Result<Child> {
    let exe = std::env::current_exe().context("Failed to find the coyote binary")?;
    let log = daemon::open_daemon_log(paths)?;
    let mut command = Command::new(exe);
    command
        .arg(DAEMON_FLAG)
        .stdin(Stdio::null())
        .stdout(
            log.try_clone()
                .context("Failed to share the runs daemon log")?,
        )
        .stderr(log);
    if let Some(cache_dir) = paths.dir().parent() {
        command.env(get_env_name("cache_dir"), cache_dir);
    }
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and touches no shared state.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(windows)]
    let _std_handles = StdHandlesNotInherited::new();
    command.spawn().context("Failed to start the runs daemon")
}

/// Clears the inherit flag on this process's std handles until dropped.
/// `Command` creates every child with handle inheritance on, so without this
/// the daemon would hold the client's stdout and stderr open for its whole
/// life. Best effort: a console handle may refuse the change, and the daemon
/// starts regardless.
#[cfg(windows)]
struct StdHandlesNotInherited(Vec<windows_sys::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl StdHandlesNotInherited {
    fn new() -> Self {
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut cleared = Vec::new();
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle takes no pointers and only reads process state.
            let handle = unsafe { GetStdHandle(id) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut flags = 0;
            // SAFETY: `handle` is one of this process's open std handles and
            // `flags` outlives the call.
            if unsafe { GetHandleInformation(handle, &mut flags) } == 0
                || flags & HANDLE_FLAG_INHERIT == 0
            {
                continue;
            }
            // SAFETY: `handle` is one of this process's open std handles.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
                cleared.push(handle);
            }
        }
        Self(cleared)
    }
}

#[cfg(windows)]
impl Drop for StdHandlesNotInherited {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for &handle in &self.0 {
            // SAFETY: `handle` is a std handle of this process that `new`
            // found open, and nothing in this process closes its std handles.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        }
    }
}

/// Waits until the daemon has exited, which is when the OS has released
/// its `daemon.lock`; a new daemon takes that lock without waiting.
async fn wait_until_stopped(paths: &RunsPaths) -> Result<()> {
    let lock_path = paths.daemon_lock();
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        if daemon_lock_released(&lock_path)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("The runs daemon did not stop within {STOP_TIMEOUT:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Tries the lock and lets it go at once. Unlike `ExclusiveLock` this
/// writes no holder pid, which would then name this client in a later
/// daemon's refusal.
fn daemon_lock_released(lock_path: &Path) -> Result<bool> {
    let file = match File::open(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to open '{}'", lock_path.display()));
        }
    };
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error)
            .with_context(|| format!("Failed to check the lock '{}'", lock_path.display())),
    }
}

/// An in-process daemon for unit tests.
#[cfg(test)]
pub(crate) mod test_daemon {
    use super::{Engine, daemon};
    use crate::mesh::test_support::TempDir;
    use crate::runs::paths::RunsPaths;
    use pueue_lib::Response;
    use pueue_lib::message::AddRequest;
    use std::time::{Duration, Instant};
    use tokio::task::JoinHandle;

    const SERVE_TIMEOUT: Duration = Duration::from_secs(10);

    /// A daemon serving a temp runs dir on a task of the calling runtime,
    /// aborted on drop. pueue's `run(.., test = true)` installs no signal
    /// or panic hook and keeps its state per call, so several can serve in
    /// one test process at once. Never send it a shutdown request: pueue
    /// ends a shutdown with `process::exit`.
    pub(crate) struct TestDaemon {
        paths: RunsPaths,
        task: JoinHandle<()>,
        _dir: TempDir,
    }

    impl TestDaemon {
        pub(crate) async fn start() -> Self {
            // `main` installs the provider for the binary; on Windows pueue
            // talks TLS, and with both rustls providers linked it cannot pick one.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let dir = TempDir::new("runs-daemon");
            let paths = RunsPaths::under(&dir.path);
            daemon::create_runs_dir(&paths).unwrap();
            let settings_file = paths.settings_file();
            daemon::build_settings(&paths)
                .unwrap()
                .save(&Some(settings_file.clone()))
                .unwrap();
            let task = tokio::spawn(async move {
                if let Err(error) = pueue::daemon::run(Some(settings_file), None, true).await {
                    panic!("the test runs daemon stopped: {error:#}");
                }
            });
            let daemon = Self {
                paths,
                task,
                _dir: dir,
            };
            let deadline = Instant::now() + SERVE_TIMEOUT;
            while Engine::connect(&daemon.paths).await.is_err() {
                assert!(
                    !daemon.task.is_finished(),
                    "the test runs daemon exited before serving"
                );
                assert!(
                    Instant::now() < deadline,
                    "the test runs daemon did not serve within {SERVE_TIMEOUT:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            daemon
        }

        pub(crate) fn paths(&self) -> &RunsPaths {
            &self.paths
        }

        /// Adds a stashed task, which never starts, with `envs` as its
        /// whole environment.
        pub(crate) async fn add_stashed(&self, envs: &[(&str, &str)]) {
            let mut engine = Engine::connect(&self.paths).await.unwrap();
            let request = AddRequest {
                command: "true".to_string(),
                path: self.paths.dir().to_path_buf(),
                envs: envs
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                start_immediately: false,
                stashed: true,
                group: "default".to_string(),
                enqueue_at: None,
                dependencies: Vec::new(),
                priority: None,
                label: None,
            };
            match engine.send(request, "add").await.unwrap() {
                Response::AddedTask(_) => {}
                other => panic!("the test runs daemon refused a task: {other:?}"),
            }
        }
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            self.task.abort();
            #[cfg(unix)]
            let _ = std::fs::remove_file(self.paths.socket_path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_daemon::TestDaemon;
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::model::{GroupStatus, RunGroup, RunId, RunStatus};
    use chrono::TimeDelta;

    #[cfg(unix)]
    const RUN_DEADLINE: Duration = Duration::from_secs(10);

    fn spec(daemon: &TestDaemon, run: u64) -> AddSpec {
        AddSpec {
            run_id: RunId(run),
            envs: HashMap::new(),
            group: PUEUE_DEFAULT_GROUP.to_string(),
            label: None,
            priority: None,
            enqueue_at: None,
            stashed: false,
            start_immediately: false,
            dependencies: Vec::new(),
            cwd: daemon.paths().dir().to_path_buf(),
        }
    }

    fn statuses(snapshot: &RunsSnapshot) -> Vec<(u64, RunStatus)> {
        snapshot
            .runs
            .iter()
            .map(|run| (run.id.0, run.status))
            .collect()
    }

    #[cfg(unix)]
    async fn wait_until(
        engine: &mut Engine,
        what: &str,
        done: impl Fn(&RunsSnapshot) -> bool,
    ) -> RunsSnapshot {
        let deadline = Instant::now() + RUN_DEADLINE;
        loop {
            let snapshot = engine.snapshot().await.unwrap();
            if done(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "{what} within {RUN_DEADLINE:?}; the runs were {:?}",
                statuses(&snapshot)
            );
            tokio::time::sleep(POLL).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_status(engine: &mut Engine, id: u64, status: RunStatus) {
        wait_until(
            engine,
            &format!("run {id} became {}", status.as_str()),
            |snapshot| {
                snapshot
                    .runs
                    .iter()
                    .any(|run| run.id.0 == id && run.status == status)
            },
        )
        .await;
    }

    fn engine_error(error: &anyhow::Error) -> Option<&EngineError> {
        error.downcast_ref::<EngineError>()
    }

    #[test]
    fn the_posix_command_single_quotes_the_exe() {
        assert_eq!(
            posix_command("/opt/my tools/it's/coyote"),
            r"'/opt/my tools/it'\''s/coyote' --runs-exec"
        );
    }

    #[test]
    fn the_powershell_command_calls_the_exe_with_its_quotes_doubled() {
        assert_eq!(
            powershell_command(r"C:\My Tools\it's\coyote.exe"),
            r"& 'C:\My Tools\it''s\coyote.exe' --runs-exec"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_posix_command_runs_an_exe_whose_path_has_a_space_through_sh() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("runs-exec-quoting");
        let bin = dir.path.join("my tools").join("it's");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("co yote");
        std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A freshly written script can still be open for writing in a forked
        // child elsewhere in the process, making exec fail with ETXTBSY.
        let mut attempts = 0;
        let output = loop {
            let output = Command::new("sh")
                .arg("-c")
                .arg(runs_exec_command(exe.to_str().unwrap()))
                .output()
                .unwrap();
            let busy = String::from_utf8_lossy(&output.stderr).contains("Text file busy");
            if !busy || attempts >= 10 {
                break output;
            }
            attempts += 1;
            std::thread::sleep(POLL);
        };

        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "--runs-exec\n");
    }

    #[cfg(windows)]
    #[test]
    fn the_powershell_command_runs_an_exe_whose_path_has_a_space_through_powershell() {
        let dir = TempDir::new("runs-exec-quoting");
        let bin = dir.path.join("my tools").join("it's");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("co yote.cmd");
        std::fs::write(&exe, "@echo %1\r\n").unwrap();

        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(runs_exec_command(exe.to_str().unwrap()))
            .output()
            .unwrap();

        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("--runs-exec"),
            "{output:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn added_runs_show_as_queued_stashed_or_waiting() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        engine.pause_group(PUEUE_DEFAULT_GROUP).await.unwrap();

        let first = engine
            .add_with_command(spec(&daemon, 1), "true")
            .await
            .unwrap();
        let stashed = AddSpec {
            stashed: true,
            ..spec(&daemon, 2)
        };
        engine.add_with_command(stashed, "true").await.unwrap();
        let delayed = AddSpec {
            enqueue_at: Some(Local::now() + TimeDelta::hours(1)),
            ..spec(&daemon, 3)
        };
        engine.add_with_command(delayed, "true").await.unwrap();
        let dependent = AddSpec {
            dependencies: vec![first],
            ..spec(&daemon, 4)
        };
        engine.add_with_command(dependent, "true").await.unwrap();

        let snapshot = engine.snapshot().await.unwrap();
        assert_eq!(snapshot.groups[0].status, GroupStatus::Paused);
        assert_eq!(
            statuses(&snapshot),
            vec![
                (1, RunStatus::Queued),
                (2, RunStatus::Stashed),
                (3, RunStatus::Waiting),
                (4, RunStatus::Waiting),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_starts_pauses_resumes_and_is_killed() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        let stashed = AddSpec {
            stashed: true,
            ..spec(&daemon, 1)
        };
        engine.add_with_command(stashed, "sleep 30").await.unwrap();

        engine.start(&[RunId(1)]).await.unwrap();
        wait_for_status(&mut engine, 1, RunStatus::Running).await;
        engine.pause(&[RunId(1)]).await.unwrap();
        wait_for_status(&mut engine, 1, RunStatus::Paused).await;
        engine.start(&[RunId(1)]).await.unwrap();
        wait_for_status(&mut engine, 1, RunStatus::Running).await;
        engine.kill(&[RunId(1)], None).await.unwrap();
        wait_for_status(&mut engine, 1, RunStatus::Killed).await;

        engine
            .add_with_command(spec(&daemon, 2), "sleep 30")
            .await
            .unwrap();
        wait_for_status(&mut engine, 2, RunStatus::Running).await;
        engine
            .kill(&[RunId(2)], Some(RunSignal::Term))
            .await
            .unwrap();
        wait_until(&mut engine, "run 2 finished after a TERM", |snapshot| {
            snapshot
                .runs
                .iter()
                .any(|run| run.id.0 == 2 && run.status.is_finished())
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stash_enqueue_remove_start_group_and_clean_move_runs_between_stages() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        engine.pause_group(PUEUE_DEFAULT_GROUP).await.unwrap();
        engine
            .add_with_command(spec(&daemon, 1), "true")
            .await
            .unwrap();
        let stashed = AddSpec {
            stashed: true,
            ..spec(&daemon, 2)
        };
        engine.add_with_command(stashed, "true").await.unwrap();

        engine.stash(&[RunId(1)]).await.unwrap();
        assert_eq!(
            statuses(&engine.snapshot().await.unwrap()),
            vec![(1, RunStatus::Stashed), (2, RunStatus::Stashed)]
        );
        engine.enqueue(&[RunId(1), RunId(2)]).await.unwrap();
        assert_eq!(
            statuses(&engine.snapshot().await.unwrap()),
            vec![(1, RunStatus::Queued), (2, RunStatus::Queued)]
        );
        engine.remove(&[RunId(2)]).await.unwrap();
        assert_eq!(
            statuses(&engine.snapshot().await.unwrap()),
            vec![(1, RunStatus::Queued)]
        );
        engine.start_group(PUEUE_DEFAULT_GROUP).await.unwrap();
        wait_for_status(&mut engine, 1, RunStatus::Success).await;
        engine.clean(PUEUE_DEFAULT_GROUP).await.unwrap();

        let snapshot = engine.snapshot().await.unwrap();
        assert!(snapshot.runs.is_empty(), "{:?}", statuses(&snapshot));
        assert_eq!(snapshot.groups[0].status, GroupStatus::Running);
    }

    #[tokio::test]
    async fn groups_are_added_resized_and_removed() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        let reviews = |parallel| RunGroup {
            name: "reviews".to_string(),
            status: GroupStatus::Running,
            parallel,
        };

        engine.group_add("reviews", 2).await.unwrap();
        assert_eq!(engine.snapshot().await.unwrap().groups[1], reviews(2));
        engine.set_parallel("reviews", 3).await.unwrap();
        assert_eq!(engine.snapshot().await.unwrap().groups[1], reviews(3));
        engine.group_remove("reviews").await.unwrap();

        let names: Vec<String> = engine
            .snapshot()
            .await
            .unwrap()
            .groups
            .into_iter()
            .map(|group| group.name)
            .collect();
        assert_eq!(names, [PUEUE_DEFAULT_GROUP]);
    }

    #[tokio::test]
    async fn group_and_run_mistakes_come_back_as_typed_errors() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        let missing = || EngineError::NoGroup("missing".to_string());

        let error = engine.group_remove(PUEUE_DEFAULT_GROUP).await.unwrap_err();
        assert_eq!(engine_error(&error), Some(&EngineError::DefaultGroup));
        let misplaced = AddSpec {
            group: "missing".to_string(),
            ..spec(&daemon, 1)
        };
        let error = engine
            .add_with_command(misplaced, "true")
            .await
            .unwrap_err();
        assert_eq!(engine_error(&error), Some(&missing()));
        let error = engine.set_parallel("missing", 2).await.unwrap_err();
        assert_eq!(engine_error(&error), Some(&missing()));
        let error = engine.start(&[RunId(9)]).await.unwrap_err();
        assert_eq!(engine_error(&error), Some(&EngineError::NoRun(RunId(9))));

        assert_eq!(engine.status().await.unwrap(), 0);
        assert_eq!(engine.groups().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_added_run_carries_its_own_id_and_the_snapshot_log_path() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        let inherited = AddSpec {
            stashed: true,
            envs: HashMap::from([(convert::RUN_ID_ENV.to_string(), "99".to_string())]),
            ..spec(&daemon, 5)
        };

        let task = engine.add_with_command(inherited, "true").await.unwrap();
        let log_path = engine.follow_log_path(RunId(5)).await.unwrap();

        let snapshot = engine.snapshot().await.unwrap();
        assert_eq!(statuses(&snapshot), vec![(5, RunStatus::Stashed)]);
        assert_eq!(snapshot.runs[0].log_path, log_path);
        assert_eq!(
            log_path,
            daemon
                .paths()
                .engine_dir()
                .join("task_logs")
                .join(format!("{task}.log"))
        );
    }

    #[tokio::test]
    async fn add_stores_the_runs_exec_command_for_this_binary() {
        let daemon = TestDaemon::start().await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();
        let stashed = AddSpec {
            stashed: true,
            ..spec(&daemon, 1)
        };

        let task = engine.add(stashed).await.unwrap();

        let exe = std::env::current_exe().unwrap();
        let state = engine.state().await.unwrap();
        assert_eq!(
            state.tasks[&task].original_command,
            runs_exec_command(exe.to_str().unwrap())
        );
        assert_eq!(
            statuses(&engine.snapshot().await.unwrap()),
            vec![(1, RunStatus::Stashed)]
        );
    }

    #[tokio::test]
    async fn connect_without_a_daemon_fails_and_writes_nothing() {
        let dir = TempDir::new("runs-connect-none");
        let paths = RunsPaths::under(&dir.path);

        assert!(Engine::connect(&paths).await.is_err());

        assert!(!paths.daemon_info().exists());
        assert!(!paths.dir().exists());
    }

    #[tokio::test]
    async fn a_test_daemon_answers_a_status_request() {
        let daemon = TestDaemon::start().await;

        let mut engine = Engine::connect(daemon.paths()).await.unwrap();

        assert_eq!(engine.status().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_test_daemon_lists_the_default_group() {
        let daemon = TestDaemon::start().await;

        let mut engine = Engine::connect(daemon.paths()).await.unwrap();

        assert_eq!(engine.status().await.unwrap(), 0);
        assert_eq!(
            engine.groups().await.unwrap(),
            vec![GroupSummary {
                name: "default".to_string(),
                status: GroupStatus::Running,
                parallel: 1,
                running: 0,
                queued: 0,
                finished: 0,
            }]
        );
    }

    #[tokio::test]
    async fn the_snapshot_leaves_out_tasks_coyote_did_not_submit() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[]).await;
        daemon.add_stashed(&[(convert::RUN_ID_ENV, "7")]).await;
        let mut engine = Engine::connect(daemon.paths()).await.unwrap();

        let snapshot = engine.snapshot().await.unwrap();

        assert_eq!(engine.status().await.unwrap(), 2);
        let runs: Vec<(RunId, RunStatus)> = snapshot
            .runs
            .iter()
            .map(|run| (run.id, run.status))
            .collect();
        assert_eq!(runs, vec![(RunId(7), RunStatus::Stashed)]);
        assert_eq!(engine.groups().await.unwrap()[0].queued, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_test_daemons_serve_side_by_side_in_one_process() {
        let (first, second) = tokio::join!(TestDaemon::start(), TestDaemon::start());

        let mut first_engine = Engine::connect(first.paths()).await.unwrap();
        let mut second_engine = Engine::connect(second.paths()).await.unwrap();

        assert_ne!(first.paths().dir(), second.paths().dir());
        assert_eq!(first_engine.status().await.unwrap(), 0);
        assert_eq!(second_engine.status().await.unwrap(), 0);
        drop(first);
        assert_eq!(second_engine.status().await.unwrap(), 0);
    }

    /// The early-exit retry in `start_daemon` relies on this: pueue's
    /// `get_listener` returns the bind error and `run` propagates it.
    #[tokio::test]
    async fn a_daemon_whose_port_is_taken_stops_with_a_bind_error() {
        let occupant = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = occupant.local_addr().unwrap().port();
        let dir = TempDir::new("runs-port-taken");
        let paths = RunsPaths::under(&dir.path);
        daemon::create_runs_dir(&paths).unwrap();
        let mut settings = daemon::build_settings(&paths).unwrap();
        #[cfg(unix)]
        {
            settings.shared.use_unix_socket = false;
        }
        settings.shared.host = "127.0.0.1".to_string();
        settings.shared.port = port.to_string();
        let settings_file = paths.settings_file();
        settings.save(&Some(settings_file.clone())).unwrap();

        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            pueue::daemon::run(Some(settings_file), None, true),
        )
        .await
        .expect("the daemon kept running on a taken port");

        let error = outcome.expect_err("the daemon served on a taken port");
        let message = format!("{error:#}");
        // pueue words the bind failure differently on its unix and windows listeners.
        assert!(
            message.contains("binding tcp listener to address")
                || message.contains(&format!("Failed to listen on address 127.0.0.1:{port}")),
            "unexpected error: {message}"
        );
        drop(occupant);
    }
}
