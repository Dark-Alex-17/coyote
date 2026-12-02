use super::*;

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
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
/// stay in order; once the line's processes have all closed it, the text
/// (cut at `CAPTURE_LIMIT`, with a note of what was dropped) goes to this
/// process's stdout in one write, which during a TUI turn lands it in the
/// turn's cell as a single block. On unix the shell starts a new session
/// with no controlling terminal, so the line can neither paint over the
/// TUI through /dev/tty nor stop on a read from it, and a caller that
/// drops this future ends everything the line started. On Windows the
/// child stays attached to the console, so an interactive program there
/// can disturb the UI, and a drop kills only the shell itself.
pub async fn run_shell_captured(cmd: &str) -> Result<i32> {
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
    let output = std::thread::spawn(move || read_capped(reader));
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        if let Some(status) = status
            && output.is_finished()
        {
            let (mut text, dropped) = output
                .join()
                .map_err(|_| anyhow!("The shell output reader panicked"))??;
            if dropped > 0 {
                text.extend_from_slice(format!("\n... {dropped} bytes dropped\n").as_bytes());
            }
            let mut stdout = io::stdout().lock();
            stdout.write_all(&text)?;
            stdout.flush()?;
            return Ok(exit_code(status));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Reads `reader` to EOF, keeping the first `CAPTURE_LIMIT` bytes and
/// counting the rest.
fn read_capped(mut reader: impl io::Read) -> io::Result<(Vec<u8>, usize)> {
    let mut kept = Vec::new();
    let mut dropped = 0;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok((kept, dropped)),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let room = crate::tui::CAPTURE_LIMIT.saturating_sub(kept.len());
        let keep = n.min(room);
        kept.extend_from_slice(&chunk[..keep]);
        dropped += n - keep;
    }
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
/// future waiting on it: on unix the drop sends the whole group SIGTERM,
/// so a make or a cargo can clean up, and SIGKILL once the shell has
/// exited or `TERM_GRACE` is up; on Windows it kills only the shell. The
/// child is taken out once reaped, since from then on its pid, and so the
/// group id, may belong to another process.
struct GroupKillOnDrop(Option<Child>);

#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_millis(200);

impl GroupKillOnDrop {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.0.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.0 = None;
        }
        Ok(status)
    }
}

impl Drop for GroupKillOnDrop {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        {
            let group = child.id() as libc::pid_t;
            // SAFETY: killpg has no memory-safety preconditions. The
            // shell stays unreaped until the wait below, so its pid still
            // names its group.
            let _ = unsafe { libc::killpg(group, libc::SIGTERM) };
            let deadline = std::time::Instant::now() + TERM_GRACE;
            while std::time::Instant::now() < deadline && !exited_unreaped(group) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // SAFETY: as above.
            let _ = unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Whether the child `pid` has exited, leaving it unreaped so its pid
/// cannot be reused yet.
#[cfg(unix)]
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: siginfo_t is plain data, valid when zeroed.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live siginfo_t for waitid to fill, and WNOWAIT
    // leaves the child waitable.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: waitid filled `info` or left it zeroed, so si_pid is set.
    rc == 0 && unsafe { info.si_pid() } != 0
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
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            run_shell_captured("cat > /dev/null; exit 3"),
        )
        .await
        .expect("the shell line waited on stdin")
        .unwrap();
        assert_eq!(status, 3);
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
            let status = tokio::time::timeout(Duration::from_secs(5), run_shell_captured(line))
                .await
                .unwrap_or_else(|_| panic!("`{line}` hung on the terminal"))
                .unwrap();
            assert_ne!(status, 0, "`{line}` reached the terminal");
        }
    }

    /// Dropping the wait on a shell line kills everything the line
    /// started, not just the shell: a background child of it is gone too.
    #[tokio::test]
    async fn a_dropped_shell_line_takes_its_background_children_with_it() {
        if !posix_shell() {
            return;
        }
        let started = temp_file("-bang-started-", "");
        let survived = temp_file("-bang-survived-", "");
        let line = format!(
            "(sleep 1; touch '{}') & echo started > '{}'; wait",
            survived.display(),
            started.display()
        );
        tokio::select! {
            _ = run_shell_captured(&line) => panic!("the shell line ended on its own"),
            () = async {
                while !matches!(std::fs::metadata(&started), Ok(meta) if meta.len() > 0) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        std::fs::remove_file(&started).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let outlived = survived.exists();
        let _ = std::fs::remove_file(&survived);
        assert!(!outlived, "the line's background child outlived it");
    }

    /// Whether the user's shell, which `run_shell_captured` runs, reads
    /// the POSIX syntax the cases above spell.
    fn posix_shell() -> bool {
        matches!(SHELL.name.as_str(), "sh" | "bash" | "zsh" | "dash")
    }
}
