use super::{Engine, convert};
use crate::runs::model::RunsSnapshot;
use crate::runs::paths::RunsPaths;
use crate::runs::watcher::{RunsSource, Watcher, log_line};
use crate::utils::fs::{ExclusiveLock, create_private_dir_all, write_private_atomic};
use anyhow::{Context, Result, anyhow, bail};
use pueue_lib::{Settings, State};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io;
use std::process;
use std::time::Duration;

/// pueue's state file in the engine dir. `build_settings` leaves
/// `compress_state_file` off, which would rename it.
const STATE_FILE: &str = "state.json";

/// The daemon that last started on the runs dir. The file outlives it, so
/// it is only current while that daemon still answers.
#[derive(Serialize)]
struct DaemonInfo {
    pid: u32,
    version: &'static str,
}

/// The `--runs-daemon` process. It serves the runs queue until SIGTERM,
/// SIGINT or a shutdown request; pueue then removes the socket and the pid
/// file and exits the process itself, so this returns only on an error.
pub(crate) async fn run_daemon() -> Result<()> {
    let paths = RunsPaths::resolve();
    create_runs_dir(&paths)?;
    if let Ok(mut engine) = Engine::connect(&paths).await
        && let Ok(runs) = engine.status().await
    {
        bail!(
            "A runs daemon is already serving '{}' ({runs} runs)",
            paths.dir().display()
        );
    }
    // Never released: pueue exits the process, and the OS drops the lock.
    let _serving = ExclusiveLock::acquire(&paths.daemon_lock(), "runs daemon", Duration::ZERO)
        .with_context(|| {
            format!(
                "A runs daemon is already serving '{}'",
                paths.dir().display()
            )
        })?;
    let settings = build_settings(&paths)?;
    log_to_daemon_log(&paths)?;
    #[cfg(windows)]
    leave_own_console();
    let mut log = start_daemon_log(&paths, &settings)?;
    let before_restart = match runs_before_restore(&paths) {
        Ok(runs) => Some(runs),
        Err(error) => {
            log_line(
                &mut log,
                &format!("{error:#}; run hooks start from the runs as restored"),
            );
            None
        }
    };

    let settings_file = paths.settings_file();
    settings
        .save(&Some(settings_file.clone()))
        .with_context(|| format!("Failed to write '{}'", settings_file.display()))?;
    let info = DaemonInfo {
        pid: process::id(),
        version: env!("CARGO_PKG_VERSION"),
    };
    write_private_atomic(&paths.daemon_info(), serde_json::to_vec_pretty(&info)?)
        .with_context(|| format!("Failed to write '{}'", paths.daemon_info().display()))?;

    // Spawned first: `run` serves until the process exits.
    let mut supervisor_log = log
        .try_clone()
        .with_context(|| format!("Failed to open '{}'", paths.daemon_log().display()))?;
    let watching =
        tokio::spawn(Watcher::new(before_restart, log).run(DaemonRuns::new(paths.clone())));
    tokio::spawn(async move {
        let ended = match watching.await {
            Ok(()) => "returned".to_string(),
            Err(error) => format!("failed: {error}"),
        };
        log_line(
            &mut supervisor_log,
            &format!("The run watcher {ended}; run hooks no longer fire"),
        );
    });
    pueue::daemon::run(Some(settings_file), None, false)
        .await
        .map_err(|error| anyhow!("The runs daemon stopped: {error:#}"))
}

/// Started at logon from the Run key, the daemon gets a console window of
/// its own; with no other process attached it lets the console go, which
/// closes the window. Started from a shell it shares the shell's console and
/// keeps it, and `spawn_daemon` starts it with no console at all.
/// Called once stderr points at the daemon log, so a startup error before
/// then still reaches the console.
#[cfg(windows)]
fn leave_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut attached = [0u32; 2];
    // SAFETY: the buffer outlives the call and its length is the one passed.
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), attached.len() as u32) };
    if count == 1 {
        // SAFETY: FreeConsole takes no arguments, and stderr already points
        // at the daemon log.
        unsafe { FreeConsole() };
    }
}

/// Opens the daemon log for the watcher, after a line naming the daemon
/// that is starting.
fn start_daemon_log(paths: &RunsPaths, settings: &Settings) -> Result<File> {
    let mut log = open_daemon_log(paths)?;
    log_line(
        &mut log,
        &format!(
            "Coyote {} runs daemon starting (pid {}) on {}",
            env!("CARGO_PKG_VERSION"),
            process::id(),
            daemon_address(settings)
        ),
    );
    Ok(log)
}

fn daemon_address(settings: &Settings) -> String {
    #[cfg(unix)]
    if let Some(socket) = &settings.shared.unix_socket_path {
        return socket.display().to_string();
    }
    format!("{}:{}", settings.shared.host, settings.shared.port)
}

/// The runs as the last daemon left them. pueue's restore then marks the
/// runs it cut off as killed and pauses every group holding a queued run,
/// so comparing the two tells the watcher what the restart did.
fn runs_before_restore(paths: &RunsPaths) -> Result<RunsSnapshot> {
    let file = paths.engine_dir().join(STATE_FILE);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RunsSnapshot::default());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read '{}'", file.display()));
        }
    };
    let state: State = serde_json::from_str(&text)
        .with_context(|| format!("Failed to parse '{}'", file.display()))?;
    Ok(convert::snapshot(&state, paths))
}

/// The watcher's connection to the daemon it runs in, made on first use
/// and again after any failure.
struct DaemonRuns {
    paths: RunsPaths,
    engine: Option<Engine>,
}

impl DaemonRuns {
    fn new(paths: RunsPaths) -> Self {
        Self {
            paths,
            engine: None,
        }
    }

    async fn connection(&mut self) -> Result<Engine> {
        match self.engine.take() {
            Some(engine) => Ok(engine),
            None => Engine::connect(&self.paths).await,
        }
    }
}

impl RunsSource for DaemonRuns {
    async fn snapshot(&mut self) -> Result<RunsSnapshot> {
        let mut engine = self.connection().await?;
        let snapshot = snapshot_off_runtime(&mut engine).await;
        if snapshot.is_ok() {
            self.engine = Some(engine);
        }
        snapshot
    }

    async fn resume_group(&mut self, name: &str) -> Result<()> {
        let mut engine = self.connection().await?;
        engine.start_group(name).await?;
        self.engine = Some(engine);
        Ok(())
    }
}

/// `Engine::snapshot` with the run records read on the blocking pool, so a
/// slow disk never holds up the daemon serving clients on this runtime.
async fn snapshot_off_runtime(engine: &mut Engine) -> Result<RunsSnapshot> {
    let state = engine.state().await?;
    let paths = engine.paths.clone();
    tokio::task::spawn_blocking(move || convert::snapshot(&state, &paths))
        .await
        .context("Reading the run records failed")
}

/// Creates the runs dir owner-only, and tightens one an older or foreign
/// process left with a looser mode.
pub(super) fn create_runs_dir(paths: &RunsPaths) -> Result<()> {
    let dir = paths.dir();
    create_private_dir_all(dir).with_context(|| format!("Failed to create '{}'", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to make '{}' owner-only", dir.display()))?;
    }
    Ok(())
}

pub(super) fn build_settings(paths: &RunsPaths) -> Result<Settings> {
    let mut settings = Settings::default();
    let shared = &mut settings.shared;
    shared.pueue_directory = Some(paths.engine_dir());
    shared.runtime_directory = Some(paths.dir().to_path_buf());
    shared.alias_file = Some(paths.alias_file());
    shared.pid_path = Some(paths.pid_file());
    shared.shared_secret_path = Some(paths.shared_secret());
    shared.daemon_cert = Some(paths.daemon_cert());
    shared.daemon_key = Some(paths.daemon_key());
    #[cfg(unix)]
    {
        shared.use_unix_socket = true;
        shared.unix_socket_path = Some(paths.prepare_socket_path()?);
    }
    #[cfg(windows)]
    {
        shared.host = "127.0.0.1".to_string();
        shared.port = daemon_port(paths)?;
    }
    Ok(settings)
}

/// Kept across restarts while it is free, so the daemon's address stays
/// the same. pueue binds the configured port itself and never reports the
/// one it got, so a port of 0 is unusable and the pick happens here. A port
/// taken between this pick and pueue's bind makes the daemon exit, and the
/// client that started it starts another, which picks again.
#[cfg(windows)]
fn daemon_port(paths: &RunsPaths) -> Result<String> {
    if let Ok((saved, true)) = Settings::read(&Some(paths.settings_file()))
        && let Ok(port) = saved.shared.port.parse::<u16>()
        && port != 0
        && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    {
        return Ok(saved.shared.port);
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .context("Failed to pick a port for the runs daemon")?;
    Ok(listener.local_addr()?.port().to_string())
}

/// Points this process's stderr, where pueue's tracing and its shutdown
/// messages go, at the daemon log.
fn log_to_daemon_log(paths: &RunsPaths) -> Result<()> {
    let file = open_daemon_log(paths)?;
    redirect_stderr(file).with_context(|| {
        format!(
            "Failed to send stderr to '{}'",
            paths.daemon_log().display()
        )
    })?;
    pueue::tracing::install_tracing(0)
        .map_err(|error| anyhow!("Failed to set up the runs daemon log: {error:#}"))
}

/// `runs/daemon.log`, owner-only, opened for appending.
pub(super) fn open_daemon_log(paths: &RunsPaths) -> Result<File> {
    let log = paths.daemon_log();
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&log)
        .with_context(|| format!("Failed to open '{}'", log.display()))
}

#[cfg(unix)]
fn redirect_stderr(file: File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: both descriptors are open; dup2 takes no pointers.
    if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn redirect_stderr(file: File) -> io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, SetStdHandle};
    // The handle stays open as stderr for the life of the process.
    let handle = file.into_raw_handle();
    // SAFETY: `handle` is an open file handle this process owns.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::model::{GroupStatus, RunGroup, RunId, RunStatus};
    use chrono::Local;
    use pueue_lib::{Group, Task, TaskStatus};
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[test]
    fn the_daemon_log_opens_with_the_version_pid_and_socket() {
        let dir = TempDir::new("runs-daemon-startup");
        let paths = RunsPaths::under(&dir.path);
        create_runs_dir(&paths).unwrap();
        let settings = build_settings(&paths).unwrap();

        drop(start_daemon_log(&paths, &settings).unwrap());

        let log = std::fs::read_to_string(paths.daemon_log()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains(env!("CARGO_PKG_VERSION")), "{log}");
        assert!(log.contains(&format!("(pid {})", process::id())), "{log}");
        #[cfg(unix)]
        assert!(
            log.contains(&paths.socket_path().display().to_string()),
            "{log}"
        );
        #[cfg(windows)]
        assert!(
            log.contains(&format!("127.0.0.1:{}", settings.shared.port)),
            "{log}"
        );
    }

    #[test]
    fn the_runs_before_the_restore_are_read_from_the_saved_state() {
        let dir = TempDir::new("runs-daemon-before-restore");
        let paths = RunsPaths::under(&dir.path);
        assert_eq!(
            runs_before_restore(&paths).unwrap(),
            RunsSnapshot::default()
        );

        let now = Local::now();
        let mut task = Task::new(
            "true".to_string(),
            PathBuf::from("/work"),
            HashMap::from([(convert::RUN_ID_ENV.to_string(), "3".to_string())]),
            "reviews".to_string(),
            TaskStatus::Running {
                enqueued_at: now,
                start: now,
            },
            Vec::new(),
            0,
            None,
        );
        task.id = 4;
        let state = State {
            tasks: [(4, task)].into(),
            groups: [(
                "reviews".to_string(),
                Group {
                    status: pueue_lib::GroupStatus::Running,
                    parallel_tasks: 2,
                },
            )]
            .into(),
        };
        let state_file = paths.engine_dir().join(STATE_FILE);
        std::fs::create_dir_all(paths.engine_dir()).unwrap();
        std::fs::write(&state_file, serde_json::to_string(&state).unwrap()).unwrap();

        let runs = runs_before_restore(&paths).unwrap();

        assert_eq!(
            runs.groups,
            [RunGroup {
                name: "reviews".to_string(),
                status: GroupStatus::Running,
                parallel: 2,
            }]
        );
        let statuses: Vec<(RunId, RunStatus)> =
            runs.runs.iter().map(|run| (run.id, run.status)).collect();
        assert_eq!(statuses, [(RunId(3), RunStatus::Running)]);

        std::fs::write(&state_file, "{").unwrap();
        assert!(runs_before_restore(&paths).is_err());
    }

    #[cfg(unix)]
    mod watcher {
        use super::super::*;
        use crate::config::paths as config_paths;
        use crate::runs::engine::AddSpec;
        use crate::runs::engine::test_daemon::TestDaemon;
        use crate::runs::model::RunId;
        use crate::runs::records::{self, RunMeta};
        use crate::testing::TestConfigDirGuard;
        use serial_test::serial;
        use std::collections::HashMap;
        use std::time::Instant;

        const HOOK_DEADLINE: Duration = Duration::from_secs(20);

        fn spec(paths: &RunsPaths) -> AddSpec {
            AddSpec {
                run_id: RunId(1),
                envs: HashMap::new(),
                group: "default".to_string(),
                label: Some("nightly".to_string()),
                priority: None,
                enqueue_at: None,
                stashed: false,
                start_immediately: false,
                dependencies: Vec::new(),
                cwd: paths.dir().to_path_buf(),
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_completed_run_fires_the_global_hook_with_the_run_env_and_record() {
            let config = TestConfigDirGuard::new("runs-watcher-hook");
            let env_out = config.path.join("hook-env");
            let payload_out = config.path.join("hook-payload");
            let command = format!(
                "cp \"$COYOTE_HOOK_PAYLOAD_FILE\" '{payload}.tmp' && mv '{payload}.tmp' '{payload}'; \
                 env > '{env}.tmp' && mv '{env}.tmp' '{env}'",
                payload = payload_out.display(),
                env = env_out.display()
            );
            std::fs::write(
                config_paths::config_file(),
                format!(
                    "hooks:\n  run.completed:\n    - name: env-dump\n      command: {}\n",
                    serde_json::to_string(&command).unwrap()
                ),
            )
            .unwrap();
            let daemon = TestDaemon::start().await;
            let paths = daemon.paths().clone();
            let meta = RunMeta {
                agent: Some("reviewer".to_string()),
                label: Some("nightly".to_string()),
                cwd: paths.dir().to_path_buf(),
                ..RunMeta::default()
            };
            records::write_meta(&paths, RunId(1), &meta).unwrap();
            let watcher = Watcher::new(
                Some(RunsSnapshot::default()),
                open_daemon_log(&paths).unwrap(),
            );
            let watching = tokio::spawn(watcher.run(DaemonRuns::new(paths.clone())));
            let mut engine = Engine::connect(&paths).await.unwrap();

            engine.add_with_command(spec(&paths), "true").await.unwrap();

            let deadline = Instant::now() + HOOK_DEADLINE;
            while !env_out.exists() {
                assert!(
                    Instant::now() < deadline,
                    "the run.completed hook did not run within {HOOK_DEADLINE:?}; daemon log:\n{}",
                    std::fs::read_to_string(paths.daemon_log()).unwrap_or_default()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            watching.abort();

            let record = engine.snapshot().await.unwrap().runs.remove(0);
            let env_dump = std::fs::read_to_string(&env_out).unwrap();
            let envs: HashMap<&str, &str> = env_dump
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            let log_path = record.log_path.display().to_string();
            for (name, value) in [
                ("COYOTE_EVENT", "run.completed"),
                ("COYOTE_RUN_ID", "1"),
                ("COYOTE_RUN_GROUP", "default"),
                ("COYOTE_RUN_LABEL", "nightly"),
                ("COYOTE_RUN_STATUS", "success"),
                ("COYOTE_RUN_PREVIOUS_STATUS", "running"),
                ("COYOTE_RUN_EXIT_CODE", "0"),
                ("COYOTE_RUN_AGENT", "reviewer"),
                ("COYOTE_RUN_LOG_PATH", log_path.as_str()),
            ] {
                assert_eq!(envs.get(name), Some(&value), "{name} in:\n{env_dump}");
            }
            let duration = envs.get("COYOTE_RUN_DURATION_MS").copied();
            assert!(
                duration.is_some_and(|ms| ms.parse::<u64>().is_ok()),
                "COYOTE_RUN_DURATION_MS={duration:?}"
            );
            let payload: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&payload_out).unwrap()).unwrap();
            assert_eq!(payload, serde_json::to_value(&record).unwrap());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_failing_run_hook_is_written_to_the_daemon_log() {
            let _config = TestConfigDirGuard::new("runs-watcher-failing-hook");
            std::fs::write(
                config_paths::config_file(),
                "hooks:\n  run.completed:\n    - name: exit-three\n      command: 'exit 3'\n",
            )
            .unwrap();
            let daemon = TestDaemon::start().await;
            let paths = daemon.paths().clone();
            let watcher = Watcher::new(
                Some(RunsSnapshot::default()),
                open_daemon_log(&paths).unwrap(),
            );
            let watching = tokio::spawn(watcher.run(DaemonRuns::new(paths.clone())));
            let mut engine = Engine::connect(&paths).await.unwrap();

            engine.add_with_command(spec(&paths), "true").await.unwrap();

            let expected = "run.completed for run 1: Hook 'run.completed.exit-three' in";
            let deadline = Instant::now() + HOOK_DEADLINE;
            let line = loop {
                let log = std::fs::read_to_string(paths.daemon_log()).unwrap_or_default();
                if let Some(line) = log.lines().find(|line| line.contains(expected)) {
                    break line.to_string();
                }
                assert!(
                    Instant::now() < deadline,
                    "no hook failure in the daemon log within {HOOK_DEADLINE:?}:\n{log}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            watching.abort();

            assert!(line.ends_with(" ended with exit status: 3"), "{line}");
        }
    }
}
