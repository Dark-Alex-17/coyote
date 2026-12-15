//! The pueue boundary: the only code that names `pueue` or `pueue_lib`, and
//! none of their types leaves it.

mod convert;
pub(crate) mod daemon;

use super::model::{GroupSummary, RunsSnapshot};
use super::paths::RunsPaths;
use crate::utils::fs::ExclusiveLock;
use crate::utils::get_env_name;
use anyhow::{Context, Result, anyhow, bail};
use pueue_lib::message::ShutdownRequest;
use pueue_lib::network::socket::ConnectionSettings;
use pueue_lib::secret::read_shared_secret;
use pueue_lib::{Client, Request, Response, Settings, State, TaskStatus};
use serde::Deserialize;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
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
/// A daemon that exits before it answers is started again, up to this
/// many times in all, within `START_TIMEOUT`.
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
        daemon::create_runs_dir(paths)?;
        let lock_path = paths.autostart_lock();
        let _autostart = tokio::task::spawn_blocking(move || {
            ExclusiveLock::acquire(&lock_path, "runs daemon autostart", AUTOSTART_LOCK_WAIT)
        })
        .await
        .context("The runs daemon autostart lock wait failed")??;
        match Self::connect(paths).await {
            Ok(engine) => engine.replace_if_outdated(paths).await,
            Err(_) => {
                let (engine, pid) = start_daemon(paths).await?;
                eprintln!("Started the runs daemon (pid {pid})");
                Ok(engine)
            }
        }
    }

    /// The connection proves the daemon is alive, so `daemon.json` is its
    /// own record. An outdated daemon with active runs keeps serving,
    /// because a shutdown kills its runs.
    async fn replace_if_outdated(mut self, paths: &RunsPaths) -> Result<Self> {
        let Some(recorded) = recorded_version(paths) else {
            return Ok(self);
        };
        if recorded == env!("CARGO_PKG_VERSION") {
            return Ok(self);
        }
        if self.has_active_runs().await? {
            eprintln!(
                "The runs daemon is from Coyote {recorded}; it updates when the active runs finish."
            );
            return Ok(self);
        }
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
        self.client
            .send_request(ShutdownRequest::Graceful)
            .await
            .context("Failed to ask the runs daemon to stop")?;
        let response = self
            .client
            .receive_response()
            .await
            .context("Failed to read the runs daemon's answer to a stop request")?;
        match response {
            Response::Success(_) => Ok(()),
            Response::Failure(message) => {
                bail!("The runs daemon refused a stop request: {message}")
            }
            other => bail!("The runs daemon answered a stop request with {other:?}"),
        }
    }

    async fn has_active_runs(&mut self) -> Result<bool> {
        Ok(self.state().await?.tasks.values().any(|task| {
            matches!(
                task.status,
                TaskStatus::Running { .. } | TaskStatus::Paused { .. }
            )
        }))
    }

    async fn state(&mut self) -> Result<Box<State>> {
        self.client
            .send_request(Request::Status)
            .await
            .context("Failed to ask the runs daemon for its status")?;
        let response = self
            .client
            .receive_response()
            .await
            .context("Failed to read the runs daemon's status")?;
        match response {
            Response::Status(state) => Ok(state),
            Response::Failure(message) => {
                bail!("The runs daemon refused a status request: {message}")
            }
            other => bail!("The runs daemon answered a status request with {other:?}"),
        }
    }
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
/// detached from the console (Windows), so it outlives the client, with its
/// output appended to the daemon log.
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
    command.spawn().context("Failed to start the runs daemon")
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
    use pueue_lib::message::AddRequest;
    use pueue_lib::{Request, Response};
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
            engine
                .client
                .send_request(Request::Add(request))
                .await
                .unwrap();
            match engine.client.receive_response().await.unwrap() {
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
    use crate::runs::model::{GroupStatus, RunId, RunStatus};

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
