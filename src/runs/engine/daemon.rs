use super::Engine;
use crate::runs::paths::RunsPaths;
use crate::utils::fs::{ExclusiveLock, create_private_dir_all, write_private_atomic};
use anyhow::{Context, Result, anyhow, bail};
use pueue_lib::Settings;
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io;
use std::process;
use std::time::Duration;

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

    pueue::daemon::run(Some(settings_file), None, false)
        .await
        .map_err(|error| anyhow!("The runs daemon stopped: {error:#}"))
}

/// Creates the runs dir owner-only, and tightens one an older or foreign
/// process left with a looser mode.
fn create_runs_dir(paths: &RunsPaths) -> Result<()> {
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

fn build_settings(paths: &RunsPaths) -> Result<Settings> {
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
        shared.unix_socket_path = Some(paths.check_socket_path()?);
    }
    #[cfg(windows)]
    {
        shared.host = "127.0.0.1".to_string();
        shared.port = daemon_port(paths)?;
    }
    Ok(settings)
}

/// Picked at the first start and kept after, so the daemon's address stays
/// the same across restarts.
#[cfg(windows)]
fn daemon_port(paths: &RunsPaths) -> Result<String> {
    if let Ok((saved, true)) = Settings::read(&Some(paths.settings_file())) {
        return Ok(saved.shared.port);
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .context("Failed to pick a port for the runs daemon")?;
    Ok(listener.local_addr()?.port().to_string())
}

/// Points this process's stderr, where pueue's tracing and its shutdown
/// messages go, at the daemon log.
fn log_to_daemon_log(paths: &RunsPaths) -> Result<()> {
    let log = paths.daemon_log();
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&log)
        .with_context(|| format!("Failed to open '{}'", log.display()))?;
    redirect_stderr(file)
        .with_context(|| format!("Failed to send stderr to '{}'", log.display()))?;
    pueue::tracing::install_tracing(0)
        .map_err(|error| anyhow!("Failed to set up the runs daemon log: {error:#}"))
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
