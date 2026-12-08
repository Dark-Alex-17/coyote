use super::*;

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use dirs::home_dir;
use std::sync::LazyLock;

pub static SHELL: LazyLock<Shell> = LazyLock::new(detect_shell);

pub struct Shell {
    pub name: String,
    pub cmd: String,
    pub arg: String,
}

impl Shell {
    pub fn new(name: &str, cmd: &str, arg: &str) -> Self {
        Self {
            name: name.to_string(),
            cmd: cmd.to_string(),
            arg: arg.to_string(),
        }
    }
}

pub fn detect_shell() -> Shell {
    let cmd = env::var(get_env_name("shell")).ok().or_else(|| {
        if cfg!(windows) {
            if let Ok(ps_module_path) = env::var("PSModulePath") {
                let ps_module_path = ps_module_path.to_lowercase();
                if ps_module_path.starts_with(r"c:\users") {
                    return if ps_module_path.contains(r"\powershell\7\") {
                        Some("pwsh.exe".to_string())
                    } else {
                        Some("powershell.exe".to_string())
                    };
                }
            }
            None
        } else {
            env::var("SHELL").ok()
        }
    });
    let name = cmd
        .as_ref()
        .and_then(|v| Path::new(v).file_stem().and_then(|v| v.to_str()))
        .map(|v| {
            if v == "nu" {
                "nushell".into()
            } else {
                v.to_lowercase()
            }
        });
    let (cmd, name) = match (cmd.as_deref(), name.as_deref()) {
        (Some(cmd), Some(name)) => (cmd, name),
        _ => {
            if cfg!(windows) {
                ("cmd.exe", "cmd")
            } else {
                ("/bin/sh", "sh")
            }
        }
    };
    let shell_arg = match name {
        "powershell" => "-Command",
        "cmd" => "/C",
        _ => "-c",
    };
    Shell::new(name, cmd, shell_arg)
}

/// Runs `cmd` on the inherited descriptors and returns its exit code. The
/// shell passthrough and `-e` come through here, so under the TUI, where
/// the child would otherwise inherit a raw tty and the capture pipe, it
/// runs with the terminal lent to it.
#[expect(
    clippy::disallowed_methods,
    reason = "under the TUI the child runs with the terminal lent to it (crate::tui::active())"
)]
pub fn run_command<T: AsRef<OsStr>>(
    cmd: &str,
    args: &[T],
    envs: Option<HashMap<String, String>>,
) -> Result<i32> {
    if crate::tui::active() {
        let cmd = cmd.to_string();
        let args: Vec<OsString> = args.iter().map(|arg| arg.as_ref().to_owned()).collect();
        return crate::tui::lend_terminal(move |tty| {
            let status = Command::new(&cmd)
                .args(&args)
                .envs(envs.unwrap_or_default())
                .stdin(Stdio::inherit())
                .stdout(tty.stdio()?)
                .stderr(tty.stdio()?)
                .status()?;
            Ok(exit_code(status))
        })?;
    }
    wait_for_status(cmd, args, envs, Stdio::inherit())
}

/// Runs `cmd` in the user's shell with stdin at /dev/null and returns its
/// exit code. Its stdout and stderr share one pipe of its own, so the two
/// stay in order. Once the shell has exited and the pipe is closed, or
/// `EXIT_SETTLE` after the exit when a background child keeps it open,
/// the text (cut at `SHELL_CAPTURE_LIMIT`, with a note of what was dropped)
/// goes to this process's stdout in one write, which during a TUI turn
/// lands it in the turn's cell as a single block. An abort writes what
/// was read so far the same way and fails with "Aborted.".
///
/// On unix the shell starts a new session with no controlling terminal,
/// so the line can neither paint over the TUI through /dev/tty nor stop
/// on a read from it, and everything the line started is ended with it,
/// whether it finishes, is aborted, or the caller drops this future. On
/// Windows the child stays attached to the console, so an interactive
/// program there can disturb the UI, and only the shell itself is killed.
pub async fn run_shell_captured(cmd: &str, abort_signal: &AbortSignal) -> Result<i32> {
    let (status, text) = run_shell_collected(cmd, abort_signal).await?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&text)?;
    stdout.flush()?;
    status.ok_or_else(|| anyhow!("Aborted."))
}

/// How long a shell line's output may keep arriving after the shell
/// exits; past it a background child still holding the pipe is cut off.
const EXIT_SETTLE: Duration = Duration::from_millis(100);

/// How much of a shell line's output is kept. It stays well under the
/// TUI turn capture's own cap so that the text, the dropped-bytes note and
/// the `[exit N]` line after it always reach the cell whole.
pub(crate) const SHELL_CAPTURE_LIMIT: usize = 512 * 1024;

/// Room left under the turn capture's cap for what follows the kept text.
const SHELL_NOTE_MARGIN: usize = 4 * 1024;

const _: () = assert!(SHELL_CAPTURE_LIMIT + SHELL_NOTE_MARGIN <= crate::tui::CAPTURE_LIMIT);

/// The work of `run_shell_captured`: the exit code, or `None` on an
/// abort, with the text read by then. The shell is reaped, and its group
/// killed, before this returns.
async fn run_shell_collected(
    cmd: &str,
    abort_signal: &AbortSignal,
) -> Result<(Option<i32>, Vec<u8>)> {
    let (reader, writer) = io::pipe()?;
    let mut command = Command::new(&SHELL.cmd);
    command
        .args([SHELL.arg.as_str(), cmd])
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and touches no shared state.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = GroupKillOnDrop(Some(command.spawn()?));
    // The command holds this process's copies of the write end; without
    // them the reader sees EOF as soon as the line's processes are done.
    drop(command);
    let capture = Arc::new(Mutex::new(Capture::default()));
    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn({
        let capture = Arc::clone(&capture);
        move || {
            let _ = eof_tx.send(read_capped(reader, &capture));
        }
    });
    while !child.exited()? {
        if abort_signal.aborted() {
            // The group kill ends every writer, so the reader reaches EOF
            // promptly unless a straggler survived it.
            if let Err(err) = child.end().await {
                debug!("Ending an aborted shell line failed: {err}");
            }
            settle_reader(eof_rx).await;
            return Ok((None, take_capture(&capture)));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    settle_reader(eof_rx).await;
    let status = child.end().await?;
    Ok((Some(exit_code(status)), take_capture(&capture)))
}

/// Waits up to `EXIT_SETTLE` for a shell line's reader to finish. A
/// timeout, a lost sender and a read error all leave the text read so
/// far, since the shell's outcome is known by then.
async fn settle_reader(eof_rx: tokio::sync::oneshot::Receiver<io::Result<()>>) {
    if let Ok(Ok(Err(err))) = tokio::time::timeout(EXIT_SETTLE, eof_rx).await {
        debug!("Reading a shell line's output failed: {err}");
    }
}

/// What a shell line's reader has kept so far, and how many bytes past
/// `SHELL_CAPTURE_LIMIT` it has dropped.
#[derive(Default)]
struct Capture {
    kept: Vec<u8>,
    dropped: usize,
}

/// Reads `reader` to EOF into `capture`, keeping the first
/// `SHELL_CAPTURE_LIMIT` bytes and counting the rest.
fn read_capped(mut reader: impl io::Read, capture: &Mutex<Capture>) -> io::Result<()> {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let mut capture = capture.lock().unwrap_or_else(|p| p.into_inner());
        let room = SHELL_CAPTURE_LIMIT.saturating_sub(capture.kept.len());
        let keep = n.min(room);
        capture.kept.extend_from_slice(&chunk[..keep]);
        capture.dropped += n - keep;
    }
}

/// The text `capture` holds, with a note of any dropped bytes.
fn take_capture(capture: &Mutex<Capture>) -> Vec<u8> {
    let mut capture = capture.lock().unwrap_or_else(|p| p.into_inner());
    let mut text = std::mem::take(&mut capture.kept);
    if capture.dropped > 0 {
        text.extend_from_slice(format!("\n... {} bytes dropped\n", capture.dropped).as_bytes());
    }
    text
}

fn wait_for_status<T: AsRef<OsStr>>(
    cmd: &str,
    args: &[T],
    envs: Option<HashMap<String, String>>,
    stdin: Stdio,
) -> Result<i32> {
    let status = Command::new(cmd)
        .args(args.iter())
        .envs(envs.unwrap_or_default())
        .stdin(stdin)
        .status()?;
    Ok(exit_code(status))
}

/// Like `wait_for_status`, but the wait is a poll the runtime can
/// interrupt: a caller that drops this future (an abort racing it in a
/// `select!`) kills and reaps the child instead of blocking on it.
async fn wait_for_status_interruptible<T: AsRef<OsStr>>(
    cmd: &str,
    args: &[T],
    stdin: Stdio,
) -> Result<i32> {
    let mut child = KillOnDrop(Command::new(cmd).args(args.iter()).stdin(stdin).spawn()?);
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    Ok(exit_code(status))
}

/// Like `run_command_with_output`, but the wait is one the runtime can
/// interrupt: a caller that drops this future kills the child instead of
/// blocking on it. Returns the exit code (see `exit_code`) with what the
/// child wrote to stdout and stderr.
async fn run_command_with_output_interruptible<T: AsRef<OsStr>>(
    cmd: &str,
    args: &[T],
    stdin: Stdio,
) -> Result<(i32, String, String)> {
    let output = tokio::process::Command::new(cmd)
        .args(args.iter())
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await?;
    let stdout = String::from_utf8(output.stdout).context("Invalid UTF-8 in stdout")?;
    let stderr = String::from_utf8(output.stderr).context("Invalid UTF-8 in stderr")?;
    Ok((exit_code(output.status), stdout, stderr))
}

/// A child that does not outlive the future waiting on it. Only the
/// direct child is killed: a loader that forks its own helpers and exits
/// leaves them to finish on their own, as the stdout branch does too.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // Both fail only when the child is already reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A shell that leads its own process group and does not outlive the
/// future waiting on it. On unix the awaited `end` sends the whole group
/// SIGTERM, so a make or a cargo can clean up, and SIGKILL once the shell
/// has exited or `TERM_GRACE` is up. A drop without `end` gets no grace:
/// the group has SIGTERM and SIGKILL at once. On Windows both kill only
/// the shell. The shell is reaped only after the SIGKILL, since until
/// then its pid, and so the group id, cannot belong to another process.
struct GroupKillOnDrop(Option<Child>);

#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_millis(200);

impl GroupKillOnDrop {
    /// Whether the shell has exited; on unix it is left unreaped.
    fn exited(&mut self) -> io::Result<bool> {
        let Some(child) = self.0.as_mut() else {
            return Ok(true);
        };
        #[cfg(unix)]
        {
            exited_unreaped(child.id() as libc::pid_t)
        }
        #[cfg(not(unix))]
        {
            Ok(child.try_wait()?.is_some())
        }
    }

    /// Ends the shell's group and reaps the shell, returning its status.
    /// The grace waits on the runtime's timer and the reap runs on the
    /// blocking pool, so no worker thread sleeps. The shell stays in
    /// `self` through the grace, so a caller dropped mid-wait still
    /// leaves the kill to the drop.
    async fn end(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        if let Some(child) = self.0.as_ref() {
            let group = child.id() as libc::pid_t;
            signal_group(group, libc::SIGTERM);
            let deadline = tokio::time::Instant::now() + TERM_GRACE;
            while tokio::time::Instant::now() < deadline
                && matches!(exited_unreaped(group), Ok(false))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            signal_group(group, libc::SIGKILL);
        }
        let Some(child) = self.0.take() else {
            return Err(io::Error::other("the shell was already reaped"));
        };
        tokio::task::spawn_blocking(move || reap(child))
            .await
            .map_err(io::Error::other)?
    }
}

impl Drop for GroupKillOnDrop {
    fn drop(&mut self) {
        let Some(child) = self.0.take() else {
            return;
        };
        // A dropped future means nobody waits for the line any more, and
        // coyote may exit right after this, so the group is killed here
        // rather than left to a grace nothing would finish.
        #[cfg(unix)]
        {
            let group = child.id() as libc::pid_t;
            signal_group(group, libc::SIGTERM);
            signal_group(group, libc::SIGKILL);
        }
        // The reap is quick after SIGKILL but still blocks, so on a
        // runtime worker it moves to its own thread when one can start.
        if tokio::runtime::Handle::try_current().is_err() {
            log_reap(child);
            return;
        }
        let slot = Arc::new(Mutex::new(Some(child)));
        let spawned = std::thread::Builder::new()
            .name("shell-reaper".into())
            .spawn({
                let slot = Arc::clone(&slot);
                move || take_and_reap(&slot)
            });
        if let Err(err) = spawned {
            debug!("Starting a shell reaper thread failed, reaping inline: {err}");
            take_and_reap(&slot);
        }
    }
}

fn take_and_reap(slot: &Mutex<Option<Child>>) {
    let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(child) = child {
        log_reap(child);
    }
}

fn log_reap(child: Child) {
    if let Err(err) = reap(child) {
        debug!("Reaping a dropped shell line failed: {err}");
    }
}

fn reap(mut child: Child) -> io::Result<ExitStatus> {
    if let Err(err) = child.kill() {
        debug!("Killing a shell line failed: {err}");
    }
    child.wait()
}

/// Sends `signal` to the process group `group`. The caller keeps the
/// group's leader unreaped, so its pid still names the group.
#[cfg(unix)]
fn signal_group(group: libc::pid_t, signal: libc::c_int) {
    // SAFETY: killpg has no memory-safety preconditions.
    if unsafe { libc::killpg(group, signal) } < 0 {
        debug!(
            "Sending signal {signal} to shell group {group} failed: {}",
            io::Error::last_os_error()
        );
    }
}

/// Whether the child `pid` has exited, leaving it unreaped so its pid
/// cannot be reused yet.
#[cfg(unix)]
fn exited_unreaped(pid: libc::pid_t) -> io::Result<bool> {
    // SAFETY: siginfo_t is plain data, valid when zeroed.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a live siginfo_t for waitid to fill, and
        // WNOWAIT leaves the child waitable.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            // SAFETY: waitid filled `info` or left it zeroed, so si_pid
            // is set.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// The exit code to report for `status`; a child ended by a signal gets
/// the shell's `128 + signal` so it never reads as success.
fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

pub fn run_command_with_output<T: AsRef<OsStr>>(
    cmd: &str,
    args: &[T],
    envs: Option<HashMap<String, String>>,
) -> Result<(bool, String, String)> {
    let output = Command::new(cmd)
        .args(args.iter())
        .envs(envs.unwrap_or_default())
        .output()?;
    let status = output.status;
    let stdout = std::str::from_utf8(&output.stdout).context("Invalid UTF-8 in stdout")?;
    let stderr = std::str::from_utf8(&output.stderr).context("Invalid UTF-8 in stderr")?;

    if !status.success() {
        debug!("Command `{cmd}` exited with non-zero: {status}");
    }

    if !stdout.is_empty() {
        debug!("Command `{cmd}` exited with non-zero. stderr: {stderr}");
    }

    if !stderr.is_empty() {
        debug!("Command `{cmd}` executed successfully. stdout: {stdout}");
    }

    Ok((status.success(), stdout.to_string(), stderr.to_string()))
}

#[expect(
    clippy::disallowed_methods,
    reason = "a document loader; its child runs with stdin at /dev/null on every path"
)]
pub async fn run_loader_command(
    path: &str,
    extension: &str,
    loader_command: &str,
) -> Result<String> {
    let cmd_args = shell_words::split(loader_command)
        .with_context(|| anyhow!("Invalid document loader '{extension}': `{loader_command}`"))?;
    let mut use_stdout = true;
    let outpath = temp_file("-output-", "").display().to_string();
    let cmd_args: Vec<_> = cmd_args
        .into_iter()
        .map(|mut v| {
            if v.contains("$1") {
                v = v.replace("$1", path);
            }
            if v.contains("$2") {
                use_stdout = false;
                v = v.replace("$2", &outpath);
            }
            v
        })
        .collect();
    let cmd_eval = shell_words::join(&cmd_args);
    debug!("run `{cmd_eval}`");
    let (cmd, args) = cmd_args.split_at(1);
    let cmd = &cmd[0];
    if use_stdout {
        // A loader read through its stdout needs nothing from the
        // keyboard: stdin is closed, as `Command::output` always did.
        let (status, stdout, stderr) =
            run_command_with_output_interruptible(cmd, args, Stdio::null())
                .await
                .with_context(|| {
                    format!("Unable to run `{cmd_eval}`, Perhaps '{cmd}' is not installed?")
                })?;
        if status != 0 {
            let err = if !stderr.is_empty() {
                stderr
            } else {
                format!("The command `{cmd_eval}` exited with non-zero.")
            };
            bail!("{err}")
        }
        Ok(stdout)
    } else {
        // A file-writing loader's input is the file in `$1`; its stdin is
        // closed on every path. In the REPL the spinner drains the
        // terminal while the wait yields, so an inherited stdin would be
        // contended, and under the UI it would be the raw tty the event
        // stream reads.
        let status = wait_for_status_interruptible(cmd, args, Stdio::null())
            .await
            .with_context(|| {
                format!("Unable to run `{cmd_eval}`, Perhaps '{cmd}' is not installed?")
            })?;
        if status != 0 {
            bail!("The command `{cmd_eval}` exited with non-zero.")
        }
        let contents = std::fs::read_to_string(&outpath)
            .context("Failed to read file generated by the loader")?;
        Ok(contents)
    }
}

/// Opens `path` in `editor` and waits for it; under the TUI the editor
/// gets the terminal lent to it. An editor that exits non-zero is
/// reported, not failed on: the file may well have been written.
pub fn edit_file(editor: &str, path: &Path) -> Result<()> {
    let status = if crate::tui::active() {
        let editor = editor.to_string();
        let path = path.to_path_buf();
        crate::tui::lend_terminal(move |tty| -> io::Result<ExitStatus> {
            Command::new(&editor)
                .arg(&path)
                .stdin(Stdio::inherit())
                .stdout(tty.stdio()?)
                .stderr(tty.stdio()?)
                .status()
        })??
    } else {
        Command::new(editor).arg(path).status()?
    };
    report_editor_exit(status);
    Ok(())
}

/// Says that an editor exited non-zero, in the transcript when a UI is
/// running and as a warning line otherwise. A clean exit says nothing.
pub(crate) fn report_editor_exit(status: ExitStatus) {
    if status.success() {
        return;
    }
    let text = format!("The editor exited with {status}");
    if !crate::tui::notice(crate::events::NoticeKind::ToolWarning, text.clone()) {
        println!("{}", warning_text(&text));
    }
}

pub fn append_to_shell_history(shell: &str, command: &str, exit_code: i32) -> io::Result<()> {
    if let Some(history_file) = get_history_file(shell) {
        let command = command.replace('\n', " ");
        let now = now_timestamp();
        let history_txt = if shell == "fish" {
            format!("- cmd: {command}\n  when: {now}")
        } else if shell == "zsh" {
            format!(": {now}:{exit_code};{command}",)
        } else {
            command
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&history_file)?;
        writeln!(file, "{history_txt}")?;
    }
    Ok(())
}

fn get_history_file(shell: &str) -> Option<PathBuf> {
    match shell {
        "bash" | "sh" => env::var("HISTFILE")
            .ok()
            .map(PathBuf::from)
            .or(Some(home_dir()?.join(".bash_history"))),
        "zsh" => env::var("HISTFILE")
            .ok()
            .map(PathBuf::from)
            .or(Some(home_dir()?.join(".zsh_history"))),
        "nushell" => Some(dirs::config_dir()?.join("nushell").join("history.txt")),
        "fish" => Some(
            home_dir()?
                .join(".local")
                .join("share")
                .join("fish")
                .join("fish_history"),
        ),
        "powershell" | "pwsh" => {
            #[cfg(not(windows))]
            {
                Some(
                    home_dir()?
                        .join(".local")
                        .join("share")
                        .join("powershell")
                        .join("PSReadLine")
                        .join("ConsoleHost_history.txt"),
                )
            }
            #[cfg(windows)]
            {
                Some(
                    dirs::data_dir()?
                        .join("Microsoft")
                        .join("Windows")
                        .join("PowerShell")
                        .join("PSReadLine")
                        .join("ConsoleHost_history.txt"),
                )
            }
        }
        "ksh" => Some(home_dir()?.join(".ksh_history")),
        "tcsh" => Some(home_dir()?.join(".history")),
        _ => None,
    }
}

// Every case spawns a unix shell; the module is unix-only so its imports
// do not go unused under another target.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testing::posix_shell;
    use serial_test::serial;

    /// The ban on the private waits, checked the way the TUI tests
    /// check the public paths: each binding's expectation fails clippy
    /// if `clippy.toml` stops banning its path. Nothing here is called.
    #[test]
    fn the_private_waits_stay_banned() {
        #[expect(clippy::disallowed_methods, reason = "canary: wait_for_status")]
        let _wait = wait_for_status::<&str>;
        #[expect(
            clippy::disallowed_methods,
            reason = "canary: wait_for_status_interruptible"
        )]
        let _wait_interruptible = wait_for_status_interruptible::<&str>;
    }

    /// A loader killed by a signal reports a non-zero status, so its
    /// partial output is never read as success.
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a unit test; the child it waits on has stdin at /dev/null"
    )]
    async fn a_signal_killed_loader_is_not_a_success() {
        let status = wait_for_status_interruptible("sh", &["-c", "kill -9 $$"], Stdio::null())
            .await
            .unwrap();
        assert_eq!(status, 128 + libc::SIGKILL);
        let status = wait_for_status("sh", &["-c", "kill -9 $$"], None, Stdio::null()).unwrap();
        assert_eq!(status, 128 + libc::SIGKILL);
    }

    /// Runs `loader` (a shell line that records its pid in `pid_file`
    /// and then sleeps for half a minute) under the TUI, aborts once the
    /// pid is on disk, and checks the caller gets the abort promptly and
    /// the loader process is gone, not left behind to finish on its own.
    async fn assert_aborted_loader_is_reaped(loader: &str, pid_file: &Path) {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let abort_signal = create_abort_signal();
        let aborter = abort_signal.clone();
        let pid_path = pid_file.to_path_buf();
        let aborted_at = tokio::spawn(async move {
            while !matches!(std::fs::metadata(&pid_path), Ok(meta) if meta.len() > 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            aborter.set_ctrlc();
            std::time::Instant::now()
        });
        let (_, spinner_rx) = Spinner::create("Loading");
        let err = abortable_run_with_spinner_rx(
            run_loader_command("unused", "txt", loader),
            spinner_rx,
            abort_signal,
            UserInterrupt::NotOwned,
        )
        .await
        .unwrap_err();
        let took = aborted_at.await.unwrap().elapsed();
        assert!(err.to_string().contains("Aborted"), "{err}");
        assert!(took < Duration::from_secs(2), "the abort took {took:?}");

        let pid: i32 = std::fs::read_to_string(pid_file)
            .expect("the loader never wrote its pid")
            .trim()
            .parse()
            .unwrap();
        std::fs::remove_file(pid_file).unwrap();
        let mut gone = false;
        for _ in 0..20 {
            // A reaped pid answers ESRCH to a null signal; a zombie or a
            // still-running child answers 0. The wait yields to the
            // runtime because a `kill_on_drop` child is reaped by it.
            if unsafe { libc::kill(pid, 0) } == -1 {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            gone,
            "the loader (pid {pid}) is still alive after the abort"
        );
    }

    /// A file-writing loader (`$2`) is polled, so an abort kills it.
    #[tokio::test]
    #[serial]
    async fn an_aborted_loader_returns_promptly_and_its_child_is_reaped() {
        let pid_file = temp_file("-loader-pid-", "");
        let loader = format!(
            "sh -c \"echo $$ > '{}'; exec sleep 30 # $2\"",
            pid_file.display()
        );
        assert_aborted_loader_is_reaped(&loader, &pid_file).await;
    }

    /// A stdout loader (no `$2`) waits on the runtime too, so an abort
    /// kills it instead of blocking on its output.
    #[tokio::test]
    #[serial]
    async fn an_aborted_stdout_loader_returns_promptly_and_its_child_is_reaped() {
        let pid_file = temp_file("-loader-pid-", "");
        let loader = format!(
            "sh -c \"echo $$ > '{}'; exec sleep 30\"",
            pid_file.display()
        );
        assert_aborted_loader_is_reaped(&loader, &pid_file).await;
    }

    /// A stdout loader never inherits the terminal's stdin, in the REPL
    /// as well as under the UI: a loader that reads `-` after its file
    /// sees EOF at once instead of waiting on the keyboard.
    #[tokio::test]
    async fn a_stdout_loader_reads_eof_from_stdin() {
        let input = temp_file("-loader-input-", ".txt");
        std::fs::write(&input, "from the file q2m\n").unwrap();
        let loaded = tokio::time::timeout(
            Duration::from_secs(5),
            run_loader_command(
                input.to_str().unwrap(),
                "txt",
                "sh -c 'cat \"$1\" -' loader",
            ),
        )
        .await
        .expect("the loader waited on stdin")
        .unwrap();
        let _ = std::fs::remove_file(&input);
        assert_eq!(loaded, "from the file q2m\n");
    }

    /// The file-writing branch closes stdin too, in the REPL and under the
    /// UI alike: a loader that copies stdin into `$2` writes an empty file
    /// at once instead of waiting on the keyboard.
    #[tokio::test]
    #[serial]
    async fn a_file_loader_reads_eof_from_stdin_under_every_ui() {
        for tui in [false, true] {
            let _tui = if tui {
                crate::tui::OwnerGuard::tui_for_test()
            } else {
                crate::tui::OwnerGuard::shell_for_test()
            };
            let loaded = tokio::time::timeout(
                Duration::from_secs(5),
                run_loader_command("unused", "txt", "sh -c 'cat - > \"$2\"' loader"),
            )
            .await
            .unwrap_or_else(|_| panic!("the loader waited on stdin (tui={tui})"))
            .unwrap();
            assert_eq!(loaded, "", "tui={tui}");
        }
    }

    #[test]
    fn a_status_with_a_code_keeps_it() {
        let status = Command::new("sh").args(["-c", "exit 3"]).status().unwrap();
        assert_eq!(exit_code(status), 3);
    }

    /// A shell line reports its exit code, and reads EOF from stdin
    /// rather than waiting on the keyboard.
    #[tokio::test]
    async fn a_shell_line_reports_its_code_and_reads_eof_from_stdin() {
        if !posix_shell() {
            return;
        }
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            run_shell_captured("cat > /dev/null; exit 3", &create_abort_signal()),
        )
        .await
        .expect("the shell line waited on stdin")
        .unwrap();
        assert_eq!(status, 3);
    }

    /// A background child that keeps the pipe open does not hold the
    /// line up past its shell: what was printed by then is returned.
    #[tokio::test]
    async fn a_shell_line_returns_once_its_shell_exits_despite_a_background_child() {
        if !posix_shell() {
            return;
        }
        let (status, text) = tokio::time::timeout(
            Duration::from_secs(2),
            run_shell_collected("sh -c 'sleep 30 & echo started'", &create_abort_signal()),
        )
        .await
        .expect("the shell line waited on its background child")
        .unwrap();
        assert_eq!(status, Some(0));
        assert_eq!(String::from_utf8_lossy(&text), "started\n");
    }

    /// Output past `SHELL_CAPTURE_LIMIT` is cut there and noted once,
    /// with the count of bytes that did not fit.
    #[tokio::test]
    async fn a_shell_line_past_the_limit_is_cut_with_one_dropped_note() {
        if !posix_shell() {
            return;
        }
        let total = SHELL_CAPTURE_LIMIT + 1000;
        let line = format!("head -c {total} /dev/zero | tr '\\0' a");
        let (status, text) = tokio::time::timeout(
            Duration::from_secs(5),
            run_shell_collected(&line, &create_abort_signal()),
        )
        .await
        .expect("the shell line did not finish")
        .unwrap();
        assert_eq!(status, Some(0));
        let text = String::from_utf8_lossy(&text);
        let note = format!("\n... {} bytes dropped\n", total - SHELL_CAPTURE_LIMIT);
        assert_eq!(text.matches("bytes dropped").count(), 1);
        assert_eq!(text.get(SHELL_CAPTURE_LIMIT..), Some(note.as_str()));
        assert!(text[..SHELL_CAPTURE_LIMIT].bytes().all(|b| b == b'a'));
    }

    /// An aborted shell line hands back what it printed before the abort.
    #[tokio::test]
    async fn an_aborted_shell_line_keeps_what_it_printed() {
        if !posix_shell() {
            return;
        }
        let abort_signal = create_abort_signal();
        let aborter = abort_signal.clone();
        let line = "echo before-abort; sleep 30";
        let (status, text) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(run_shell_collected(line, &abort_signal), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                aborter.set_ctrlc();
            })
            .0
        })
        .await
        .expect("the abort did not end the shell line")
        .unwrap();
        assert_eq!(status, None);
        assert_eq!(String::from_utf8_lossy(&text), "before-abort\n");
    }

    /// The group-kill grace after an abort waits on the runtime's timer:
    /// on the single-threaded test runtime, a task beside the shell line
    /// keeps ticking while a group that ignores SIGTERM is given its grace.
    #[tokio::test]
    async fn an_aborted_shell_line_leaves_the_runtime_free_during_the_grace() {
        if !posix_shell() {
            return;
        }
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticker = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        let abort_signal = create_abort_signal();
        let aborter = abort_signal.clone();
        // `exec` makes the TERM-ignoring sleep the group leader itself, so
        // the grace watches the process that ignores SIGTERM and no shell
        // is left behind to reap it.
        let line = "trap '' TERM; echo ready $$; exec sleep 30";
        let (outcome, (aborted_at, ticks_at_abort)) =
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(run_shell_collected(line, &abort_signal), async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    aborter.set_ctrlc();
                    (
                        std::time::Instant::now(),
                        ticks.load(std::sync::atomic::Ordering::Relaxed),
                    )
                })
            })
            .await
            .expect("the abort did not end the shell line");
        let elapsed = aborted_at.elapsed();
        let ticked = ticks.load(std::sync::atomic::Ordering::Relaxed) - ticks_at_abort;
        ticker.abort();
        let (status, text) = outcome.unwrap();
        assert_eq!(status, None);
        let text = String::from_utf8_lossy(&text);
        let group: libc::pid_t = text
            .trim()
            .strip_prefix("ready ")
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("no group id in the line's output: {text:?}"));
        // SAFETY: killpg has no memory-safety preconditions.
        let alive = unsafe { libc::killpg(group, 0) } == 0;
        assert!(!alive, "the group {group} outlived the aborted shell line");
        assert!(
            elapsed >= TERM_GRACE,
            "the group ignoring SIGTERM was not given its grace: {elapsed:?}"
        );
        assert!(
            ticked >= 2,
            "only {ticked} ticks ran in the {elapsed:?} after the abort"
        );
    }

    /// A shell line has no controlling terminal: opening /dev/tty fails
    /// at once, rather than writing over the TUI or stopping on a read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_line_cannot_reach_the_terminal() {
        if !posix_shell() {
            return;
        }
        for line in [
            "exec 2>/dev/null; echo x > /dev/tty",
            "exec 2>/dev/null; read -r x < /dev/tty",
        ] {
            let status = tokio::time::timeout(
                Duration::from_secs(5),
                run_shell_captured(line, &create_abort_signal()),
            )
            .await
            .unwrap_or_else(|_| panic!("`{line}` hung on the terminal"))
            .unwrap();
            assert_ne!(status, 0, "`{line}` reached the terminal");
        }
    }

    /// Dropping the wait on a shell line kills everything the line
    /// started, not just the shell: a background child of it is gone too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_shell_line_takes_its_background_children_with_it() {
        assert_background_child_is_killed("wait", false).await;
    }

    /// The twin with no `wait`: the shell exits at once, and the
    /// background child still goes, whether the drop or the line's own
    /// end gets to it first.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_line_takes_its_background_children_with_it_after_its_shell_exits() {
        assert_background_child_is_killed("true", true).await;
    }

    /// Runs a line that starts a background child, which would touch a
    /// file after a second, and then runs `tail`. The wait is dropped
    /// once the line has started, unless it ends first, which only an
    /// `ends_on_its_own` line may; either way the child must not live on.
    async fn assert_background_child_is_killed(tail: &str, ends_on_its_own: bool) {
        if !posix_shell() {
            return;
        }
        let started = temp_file("-bang-started-", "");
        let survived = temp_file("-bang-survived-", "");
        let line = format!(
            "(sleep 1; touch '{}') & echo started > '{}'; {tail}",
            survived.display(),
            started.display()
        );
        let abort_signal = create_abort_signal();
        tokio::select! {
            _ = run_shell_collected(&line, &abort_signal) => {
                assert!(ends_on_its_own, "the shell line ended on its own");
            }
            () = async {
                while !matches!(std::fs::metadata(&started), Ok(meta) if meta.len() > 0) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        let _ = std::fs::remove_file(&started);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let outlived = survived.exists();
        let _ = std::fs::remove_file(&survived);
        assert!(!outlived, "the line's background child outlived it");
    }
}
