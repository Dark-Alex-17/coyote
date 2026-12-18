//! The pty harness the full-screen UI suites share: temp config dirs,
//! the dry-run and scripted-model configs, the bash wrappers that run the
//! binary and report its exit code and the tty flags afterwards, and the
//! scanners that read the raw escape stream back. Unix-only, as the pty
//! it drives is.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, iter, process};

use super::fake_llm::{FakeLlm, Reply};
use super::pty::{Pty, detached, spawn_child, strip_ansi};

/// The default bound for a pty wait, sized for a loaded host. One case it
/// covers is the keyboard-enhancement probe's two-second wait in a test
/// that leaves it unanswered (`Pty::leave_keyboard_probe_unanswered`).
pub const PTY_DEADLINE: Duration = Duration::from_secs(20);
/// The key of the last row `.info` prints: the end of the `mesh:` section. A
/// probe that waits for it knows the whole table was drawn, since the TUI shows
/// a long command cell from its tail.
pub const INFO_LAST_ROW: &str = "envoy_memory.prune_unused_after_days";
/// The plain REPL sends three cursor-position queries before each prompt
/// reads a key (its own row resync, then reedline's anchor and drift
/// checks). [`Pty`] answers them, and [`base_env`] pins the theme so the
/// background-colour probe never runs, so a prompt waits on nothing the
/// terminal owes it. Keys typed before it is drawn still meet a cooked
/// terminal, which turns their Enter into a line feed that reedline takes
/// as a newline in the buffer, so a test types only once the prompt is
/// drawn (see [`wait_for_repl_prompt`]).
pub const REPL_PROMPT_DEADLINE: Duration = PTY_DEADLINE;
/// Hotkeys on a modal count only once both the last keystroke and the
/// modal's appearance are at least the hotkey gate old. Every spawn of a
/// debug binary runs with the gate shortened to [`TEST_HOTKEY_IDLE_MS`],
/// and a release binary ignores the hook and keeps the full second; this
/// settles both with a 200 ms margin. The test binary is built under the
/// same profile as the one it drives, so its own debug assertions say
/// which gate applies.
pub const HOTKEY_GAP: Duration = if cfg!(debug_assertions) {
    Duration::from_millis(400)
} else {
    FULL_HOTKEY_GAP
};
/// A debug binary's hook for the hotkey gate, in milliseconds.
const HOTKEY_IDLE_ENV: &str = "COYOTE_TUI_HOTKEY_IDLE_MS";
const TEST_HOTKEY_IDLE_MS: &str = "200";
/// The product's one-second hotkey gate, for a test that pins the gate
/// itself: passed through `extra_env`, it undoes the shortened one.
pub const FULL_HOTKEY_IDLE: (&str, &str) = (HOTKEY_IDLE_ENV, "1000");
/// The settle after the full gate, for the tests that pass
/// [`FULL_HOTKEY_IDLE`].
pub const FULL_HOTKEY_GAP: Duration = Duration::from_millis(1200);
/// A debug binary's hook adding whole seconds to the elapsed times redrawn
/// on every frame (running rows, the Working and Thinking status, the
/// roster; not a settled row's duration), so a test can read minutes
/// without waiting one out.
pub const ELAPSED_OFFSET_ENV: &str = "COYOTE_TUI_ELAPSED_OFFSET_SECS";
/// A debug binary's hook shortening, in milliseconds, how long a cancelled
/// job may take to exit after each signal before the next one; the
/// product waits five seconds.
pub const JOB_KILL_GRACE_ENV: &str = "COYOTE_JOB_KILL_GRACE_MS";

pub struct TempDirGuard(pub PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn fresh_config_dir(scenario: &str) -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!(
        "coyote-tui-binary-{scenario}-{}-{unique}-{sequence}",
        process::id()
    ));
    fs::create_dir_all(dir.join("home")).unwrap();
    fs::create_dir_all(dir.join("sessions")).unwrap();
    dir
}

/// A dry-run config that never asks to save a session, so every exit path
/// is prompt-free. Paths land in single-quoted YAML scalars.
pub fn write_dry_run_config(dir: &Path) {
    write_config(dir, "save_session: false\n");
}

/// The same config with `extra` top-level YAML appended by the caller;
/// with `save_session` left unset a dirty session asks "Save session?"
/// on `.exit session`.
pub fn write_config(dir: &Path, extra: &str) {
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             stream: true\n\
             vault_password_file: '{vault_pass}'\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             {extra}\
             workspace_instructions: false\n\
             memory: false\n",
            vault_pass = vault_pass.display(),
        ),
    )
    .unwrap();
}

/// Runs the binary in the background of a bash wrapper on a fresh pty with
/// the tty on stdin, in the full-screen UI. The wrapper names the child's
/// pid, waits for it, and then reports its exit code and the tty flags so
/// a test can check both after any exit path.
pub fn spawn_tui(dir: &Path, extra_env: &[(&str, &str)]) -> Pty {
    spawn_tui_under(dir, extra_env, WAIT_WRAPPER, "/dev/tty")
}

/// [`spawn_tui`] with command-line flags after `--tui`; `args` are plain
/// ASCII flags, so they go into the wrapper unquoted.
pub fn spawn_tui_with_args(dir: &Path, extra_env: &[(&str, &str)], args: &[&str]) -> Pty {
    spawn_with_args(dir, extra_env, &[&["--tui"], args].concat())
}

/// [`spawn_tui_with_args`] without `--tui`: a shell flag in `args`, the
/// config's `ui:` key, or else the default for a tty (the full-screen UI)
/// decides the shell, and a prompt in `args` makes a one-shot run.
pub fn spawn_with_args(dir: &Path, extra_env: &[(&str, &str)], args: &[&str]) -> Pty {
    let args: String = args.iter().map(|arg| format!(" {arg}")).collect();
    spawn_binary_under(
        built_binary(),
        dir,
        extra_env,
        WAIT_WRAPPER,
        "/dev/tty",
        &args,
    )
}

/// Report line emitted by both wrappers once the binary has exited. The
/// alternate screen leaves no newline behind once escapes are stripped,
/// so the report starts a fresh line first.
pub const TTY_REPORT: &str = "echo; echo \"exit=$rc\"; \
     echo \"tty-flags: $(stty -a </dev/tty | tr -s '\\n\\t' '  ')\"; echo tty-probe-done";

/// The plain wrapper: one process group, `wait` for the child. Being a
/// `setsid` leader whose parent sits in another session makes that group
/// orphaned, and the kernel discards SIGTSTP for orphaned groups, so this
/// wrapper cannot observe a suspend.
pub const WAIT_WRAPPER: &str =
    "'{coyote}'{args} <{stdin} & cpid=$!; echo \"cpid=$cpid\"; wait $cpid; rc=$?; {report}";

/// [`WAIT_WRAPPER`] with the binary's stdout sent to `path` while stdin
/// keeps the `{stdin}` slot: the shape of `coyote --install x > log`
/// typed at a terminal. The wrapper's own report still reaches the pty.
pub fn wait_wrapper_with_stdout_to(path: &Path) -> String {
    WAIT_WRAPPER.replace("<{stdin}", &format!("<{{stdin}} >'{}'", path.display()))
}

/// A job-control wrapper that behaves like the user's shell: the binary
/// runs as the foreground job in its own process group; when it stops the
/// wrapper regains the terminal, says so, reports the tty flags it sees,
/// and resumes the job with `fg` as a user would once the test calls
/// [`open_resume_gate`], or after 20 s so a test that never does still
/// ends. The gate stays open, so later stops resume at once. (`fg` must
/// keep its own stdout: redirecting it stops bash handing the tty over.)
/// A non-interactive bash 3.2 (macOS's `/bin/bash`) never sees its
/// foreground job stop and waits on it for good, so under bash 3 the
/// wrapper first re-runs itself as an interactive shell.
pub const JOB_CONTROL_WRAPPER: &str = "if [ \"${BASH_VERSINFO[0]}\" -lt 4 ] && [ -z \"${_JOB_CONTROL_SHELL:-}\" ]; then \
     export _JOB_CONTROL_SHELL=1; exec bash --norc --noprofile -i -c \"$BASH_EXECUTION_STRING\"; fi; \
     set -m; '{coyote}'{args} <{stdin}; rc=$?; \
     while [ -n \"$(jobs -s)\" ]; do echo; echo job-stopped; \
     echo \"stopped-tty-flags: $(stty -a </dev/tty | tr -s '\\n\\t' '  ')\"; echo stopped-probe-done; \
     n=0; while [ ! -e \"$JOB_CONTROL_RESUME_GATE\" ] && [ $n -lt 400 ]; do sleep 0.05; n=$((n+1)); done; \
     fg %1; rc=$?; done; {report}";

/// The variable naming the file whose existence lets
/// [`JOB_CONTROL_WRAPPER`] resume a stopped job.
const RESUME_GATE_ENV: &str = "JOB_CONTROL_RESUME_GATE";

fn resume_gate(dir: &Path) -> PathBuf {
    dir.join("job-control-resume-gate")
}

/// Lets [`JOB_CONTROL_WRAPPER`] under `dir` run `fg` on a stopped job.
/// A test that acts while the job is stopped opens it after acting; any
/// other test opens it right after the spawn.
pub fn open_resume_gate(dir: &Path) {
    fs::write(resume_gate(dir), b"").unwrap();
}

/// The build's own binary; every spawn goes through [`spawn_binary_under`]
/// (on a pty) or [`ttyless_command`] (with no terminal at all).
pub fn built_binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_coyote"))
}

/// [`spawn_binary_under`] for the build's own binary: `wrapper` is one of
/// the bash scripts above and `stdin` the path the binary's stdin is
/// redirected from. `--tui` selects the full-screen UI.
pub fn spawn_tui_under(dir: &Path, extra_env: &[(&str, &str)], wrapper: &str, stdin: &str) -> Pty {
    spawn_binary_under(built_binary(), dir, extra_env, wrapper, stdin, " --tui")
}

/// [`spawn_tui_under`] with `--repl`: the plain REPL on the same pty.
pub fn spawn_repl_under(dir: &Path, extra_env: &[(&str, &str)], wrapper: &str, stdin: &str) -> Pty {
    spawn_binary_under(built_binary(), dir, extra_env, wrapper, stdin, " --repl")
}

/// Waits for the plain REPL to draw `prompt` at or after raw offset
/// `since`, then lets the output go quiet so reedline is reading keys in
/// raw mode, and returns the raw offset after that. `since` must be no
/// later than the start of the output that precedes the prompt, or a
/// prompt read in the same chunk as that output is skipped; it must also be
/// past the echo of the typed line, which repaints the prompt with every key.
pub fn wait_for_repl_prompt(pty: &mut Pty, prompt: &str, since: usize) -> usize {
    pty.wait_for_after(prompt, since, REPL_PROMPT_DEADLINE)
        .unwrap_or_else(|err| panic!("the REPL prompt {prompt:?} was not drawn: {err}"));
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(300));
    pty.raw().len()
}

/// [`spawn_tui_under`] for a copy of the binary living elsewhere (the
/// self-update path classifies the install by where the executable is);
/// `args` fills the wrapper's `{args}` slot right after the binary. No
/// shell flag is added: `args` carries `--tui` or `--repl` when the run
/// needs one, and without either the config's `ui:` key or the default
/// for the run's terminals decides.
pub fn spawn_binary_under(
    binary: &Path,
    dir: &Path,
    extra_env: &[(&str, &str)],
    wrapper: &str,
    stdin: &str,
    args: &str,
) -> Pty {
    Pty::spawn(binary_command_under(
        binary, dir, extra_env, wrapper, stdin, args,
    ))
    .unwrap()
}

/// [`spawn_with_args`] without [`THEME_ENV`], for a test of the binary's
/// own theme detection; `extra_env` may still set the variable.
pub fn spawn_with_args_detecting_theme(
    dir: &Path,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> Pty {
    let args: String = args.iter().map(|arg| format!(" {arg}")).collect();
    let mut cmd = binary_command_under(built_binary(), dir, &[], WAIT_WRAPPER, "/dev/tty", &args);
    cmd.env_remove(THEME_ENV.0);
    assert_env_stays_under_dir(extra_env);
    cmd.envs(extra_env.iter().copied());
    Pty::spawn(cmd).unwrap()
}

fn binary_command_under(
    binary: &Path,
    dir: &Path,
    extra_env: &[(&str, &str)],
    wrapper: &str,
    stdin: &str,
    args: &str,
) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(
        wrapper
            .replace("{coyote}", binary.to_str().unwrap())
            .replace("{args}", args)
            .replace("{stdin}", stdin)
            .replace("{report}", TTY_REPORT),
    );
    base_env(&mut cmd, dir);
    cmd.env(RESUME_GATE_ENV, resume_gate(dir));
    assert_env_stays_under_dir(extra_env);
    cmd.envs(extra_env.iter().copied());
    cmd
}

/// `extra_env` may add to the shared environment but never move the
/// binary out of the test's own dir: a test that overrode one of these
/// would run against the developer's real config, cache, sessions,
/// home or vault.
fn assert_env_stays_under_dir(extra_env: &[(&str, &str)]) {
    assert!(
        !extra_env.iter().any(|(k, _)| matches!(
            *k,
            "COYOTE_CONFIG_DIR"
                | "COYOTE_CACHE_DIR"
                | "COYOTE_SESSIONS_DIR"
                | "HOME"
                | "XDG_CONFIG_HOME"
        )),
        "extra_env must not override COYOTE_CONFIG_DIR, COYOTE_CACHE_DIR, COYOTE_SESSIONS_DIR, \
         HOME or XDG_CONFIG_HOME: {extra_env:?}"
    );
}

/// The theme variable [`base_env`] sets. With highlighting on and no theme
/// configured, the binary otherwise asks the terminal for its background
/// colour and waits out a reply the pty never sends; a test of that
/// detection removes it.
pub const THEME_ENV: (&str, &str) = ("COYOTE_THEME", "dark");

/// The environment every spawn of the binary shares: working dir, config
/// and cache dirs, `HOME` and `XDG_CONFIG_HOME` all under `dir`, the
/// fixture bin first on `PATH`, the hotkey gate shortened, the theme
/// pinned by [`THEME_ENV`], and no other inherited `COYOTE_*` or color
/// variables.
pub fn base_env(cmd: &mut Command, dir: &Path) {
    let fixture_bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin");
    let path = env::join_paths(
        iter::once(fixture_bin).chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())),
    )
    .unwrap();
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("COYOTE_") {
            cmd.env_remove(&key);
        }
    }
    cmd.current_dir(dir)
        .env("COYOTE_CONFIG_DIR", dir)
        .env("COYOTE_CACHE_DIR", dir.join("cache"))
        .env("HOME", dir.join("home"))
        // The local vault lives under XDG_CONFIG_HOME when it is set, and
        // Linux CI runners export it, so an inherited value would share one
        // vault file across every test.
        .env("XDG_CONFIG_HOME", dir.join("home").join(".config"))
        .env(HOTKEY_IDLE_ENV, TEST_HOTKEY_IDLE_MS)
        .env(THEME_ENV.0, THEME_ENV.1)
        .env("TERM", "xterm-256color")
        .env("PATH", path)
        .env_remove("IS_SANDBOX")
        .env_remove("COLORTERM")
        .env_remove("NO_COLOR");
    // `!` lines run in $SHELL, and the tests spell them in POSIX syntax.
    #[cfg(unix)]
    cmd.env("SHELL", "/bin/sh");
}

/// The binary at `binary` set up to run with no terminal at all: the
/// shared environment under `dir`, detached from the test runner's
/// controlling tty and stdin at /dev/null. The caller adds its arguments
/// (with `--repl` or `--tui` when the shell matters) and chooses what to
/// do with stdout and stderr.
pub fn ttyless_command(binary: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(binary);
    base_env(&mut cmd, dir);
    detached(&mut cmd).stdin(Stdio::null());
    cmd
}

/// Runs the binary with no terminal at all and its output discarded,
/// returning how it exited: for a run whose only job is its side effect
/// (seeding the built-in assets before a file walk).
pub fn run_ttyless_status(binary: &Path, dir: &Path, args: &[&str]) -> ExitStatus {
    spawn_child(
        ttyless_command(binary, dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .and_then(|mut child| child.wait())
    .unwrap()
}

/// [`run_ttyless_binary`] returning the exit status itself, for a check
/// that needs the exact exit code (a clap usage error is 2) rather than
/// success or failure.
pub fn run_ttyless_output(
    binary: &Path,
    dir: &Path,
    args: &[&str],
    what: &str,
) -> (ExitStatus, String) {
    run_ttyless_until_exit(binary, dir, args, &[], what)
}

/// Runs the binary with no terminal at all (detached, stdin /dev/null,
/// pipes for stdout/stderr) and returns `(success, stdout+stderr)`,
/// failing the test if it has not exited by `PTY_DEADLINE`.
pub fn run_ttyless(dir: &Path, args: &[&str], what: &str) -> (bool, String) {
    run_ttyless_binary(built_binary(), dir, args, what)
}

/// [`run_ttyless`] for a copy of the binary living elsewhere (the
/// self-update path classifies the install by where the executable is).
pub fn run_ttyless_binary(binary: &Path, dir: &Path, args: &[&str], what: &str) -> (bool, String) {
    run_ttyless_with_env(binary, dir, args, &[], what)
}

/// [`run_ttyless_binary`] with `extra_env` added to the shared
/// environment (a log path, a level) for a test that reads back what a
/// silent run recorded.
pub fn run_ttyless_with_env(
    binary: &Path,
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    what: &str,
) -> (bool, String) {
    let (status, out) = run_ttyless_until_exit(binary, dir, args, extra_env, what);
    (status.success(), out)
}

/// Both pipes are drained on their own threads while the child runs, so
/// a chatty child cannot block on a full pipe and be mistaken for a hang;
/// a child that is still running at the deadline is killed, reaped and
/// reported with whatever it had written by then. Either way anything
/// the child spawned is killed with it, so a detached grandchild cannot
/// hold the pipes open and stall the readers; the group is killed before
/// the child is reaped, while its pid still names that group.
fn run_ttyless_until_exit(
    binary: &Path,
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    what: &str,
) -> (ExitStatus, String) {
    assert_env_stays_under_dir(extra_env);
    let mut cmd = ttyless_command(binary, dir);
    cmd.args(args)
        .envs(extra_env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_child(&mut cmd).unwrap();
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let deadline = std::time::Instant::now() + PTY_DEADLINE;
    loop {
        if exited_unreaped(child.id() as libc::pid_t) {
            break;
        }
        if std::time::Instant::now() > deadline {
            kill_process_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{what}: `coyote {}` with no terminal did not exit within {PTY_DEADLINE:?}; \
                 captured so far:\n{}",
                args.join(" "),
                both_streams_within(stdout, stderr, Duration::from_secs(2))
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    kill_process_group(child.id());
    let status = child.wait().unwrap();
    (status, both_streams_within(stdout, stderr, PTY_DEADLINE))
}

/// Whether our child `pid` has exited and is still waiting to be reaped.
/// A pid that is no child of ours any more counts as exited; any other
/// failure of `waitid` is a harness bug and fails the test outright.
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: all-zero bytes are a valid `siginfo_t`, and `waitid` only
    // writes into it; with WNOHANG a pid that has not exited leaves
    // `si_pid` at zero.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `info` is a live, writable `siginfo_t`.
        if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) } == 0 {
            // SAFETY: `si_pid` is valid for a child-state report.
            return unsafe { info.si_pid() } != 0;
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::ECHILD) => return true,
            _ => panic!("waitid({pid}) failed: {err}"),
        }
    }
}

/// SIGKILLs the process group whose id is `pid`, the one the child leads
/// after `detached` made it a session leader: the child itself if still
/// running and every grandchild still in the group. A group that is
/// already gone is not an error worth reporting.
fn kill_process_group(pid: u32) {
    // SAFETY: kill takes no pointers; a stale pid is reported as an
    // error, not UB.
    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
}

fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Both captured streams: waits up to `patience` for the readers to see
/// end-of-file and reports a stream that is still open as such, so
/// neither the result nor the deadline panic can hang on a pipe an
/// orphan still holds.
fn both_streams_within(
    stdout: std::thread::JoinHandle<Vec<u8>>,
    stderr: std::thread::JoinHandle<Vec<u8>>,
    patience: Duration,
) -> String {
    let until = std::time::Instant::now() + patience;
    while !(stdout.is_finished() && stderr.is_finished()) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let finished = |reader: std::thread::JoinHandle<Vec<u8>>| {
        if reader.is_finished() {
            String::from_utf8_lossy(&reader.join().unwrap()).into_owned()
        } else {
            format!("<still open {patience:?} after the kill>")
        }
    };
    format!(
        "--- stdout ---\n{}\n--- stderr ---\n{}",
        finished(stdout),
        finished(stderr)
    )
}

/// The rest of the first wrapper report line carrying `key`. The key may
/// sit anywhere on its line, since a restored tty echoes the keys typed
/// last (`^D` and its backspaces) ahead of the report; an occurrence
/// right after a `-` is the job-control wrapper's `stopped-` report and
/// is skipped.
fn report_field<'a>(transcript: &'a str, key: &str) -> Option<&'a str> {
    transcript.lines().find_map(|line| {
        line.match_indices(key)
            .find(|(at, _)| !line[..*at].ends_with('-'))
            .map(|(at, _)| &line[at + key.len()..])
    })
}

pub fn tty_flag_tokens(transcript: &str) -> Vec<&str> {
    let flags = report_field(transcript, "tty-flags: ")
        .unwrap_or_else(|| panic!("no tty-flags line in the transcript:\n{transcript}"));
    flags
        .split(|c: char| c.is_whitespace() || c == ';')
        .collect()
}

/// Raw mode clears echo, icanon, isig and opost; the UI must have put all
/// four back.
pub fn assert_tty_restored(transcript: &str) {
    let tokens = tty_flag_tokens(transcript);
    // Raw mode clears all four; a restored line discipline has them back.
    for flag in ["echo", "icanon", "isig", "opost"] {
        assert!(
            tokens.contains(&flag),
            "stty did not report {flag} after the UI left:\n{transcript}"
        );
        let off = format!("-{flag}");
        assert!(
            !tokens.contains(&off.as_str()),
            "the terminal was left with {flag} off:\n{transcript}"
        );
    }
}

pub fn exit_code(transcript: &str) -> i32 {
    report_field(transcript, "exit=")
        .unwrap_or_else(|| panic!("no exit= line in the transcript:\n{transcript}"))
        .trim()
        .parse()
        .unwrap()
}

pub fn child_pid(transcript: &str) -> i32 {
    report_field(transcript, "cpid=")
        .unwrap_or_else(|| panic!("no cpid= line in the transcript:\n{transcript}"))
        .trim()
        .parse()
        .unwrap()
}

/// Types `text` into a field modal and sends it. Enter on a field modal
/// only counts once the modal has been up for a second; the gate runs
/// from its appearance, not from typing.
pub fn answer_field_modal(pty: &mut Pty, text: &str) {
    pty.read_for(HOTKEY_GAP);
    pty.send(format!("{text}\r").as_bytes()).unwrap();
}

pub const ENTER_ALT: &[u8] = b"\x1b[?1049h";
pub const LEAVE_ALT: &[u8] = b"\x1b[?1049l";
pub const PASTE_ON: &[u8] = b"\x1b[?2004h";
pub const PASTE_OFF: &[u8] = b"\x1b[?2004l";
pub const CURSOR_HIDE: &[u8] = b"\x1b[?25l";
pub const CURSOR_SHOW: &[u8] = b"\x1b[?25h";
/// The tasks roster's chord.
pub const ALT_T: &[u8] = b"\x1bt";
/// The todo panel's chord.
pub const CTRL_X: &[u8] = b"\x18";

/// The UI hides the cursor on every frame and never positions one, so
/// the only `show` is the leave sequence's: it must come after the last
/// `hide` and before `before`, the offset at which the shell or the
/// wrapper's report took over the terminal.
pub fn assert_cursor_shown_before(raw: &[u8], before: usize, what: &str) {
    let window = &raw[..before];
    let shown = rfind(window, CURSOR_SHOW)
        .unwrap_or_else(|| panic!("the cursor was never shown before {what}"));
    let hidden = rfind(window, CURSOR_HIDE);
    assert!(
        hidden.is_none_or(|hidden| hidden < shown),
        "the cursor was hidden again after it was shown, before {what} \
         (hide={hidden:?}, show={shown})"
    );
}

/// Kitty keyboard push (`ESC [ > <flags> u`) or pop (`ESC [ < <count> u`),
/// by its introducer byte.
fn find_keyboard_stack_op(haystack: &[u8], introducer: u8, from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(start) = find(haystack, &[0x1b, b'[', introducer], at) {
        let rest = &haystack[start + 3..];
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && rest.get(digits) == Some(&b'u') {
            return Some(start);
        }
        at = start + 1;
    }
    None
}

pub fn find_keyboard_push(haystack: &[u8], from: usize) -> Option<usize> {
    find_keyboard_stack_op(haystack, b'>', from)
}

pub fn rfind_keyboard_pop(haystack: &[u8]) -> Option<usize> {
    let mut last = None;
    let mut from = 0;
    while let Some(at) = find_keyboard_stack_op(haystack, b'<', from) {
        last = Some(at);
        from = at + 1;
    }
    last
}

/// Waits for the alternate screen to be re-entered after `from` and gives
/// raw mode the moment it needs to be re-applied before any key is sent.
/// Returns the re-entry offset.
pub fn wait_for_re_entry(pty: &mut Pty, from: usize) -> usize {
    let re_entered = pty
        .wait_for_raw(ENTER_ALT, from, PTY_DEADLINE)
        .expect("the alternate screen was not re-entered");
    pty.wait_for_raw(PASTE_ON, re_entered, PTY_DEADLINE)
        .expect("bracketed paste was not re-enabled on re-entry");
    // Raw mode is re-applied a few syscalls after the mode sequences are
    // written; keys sent inside that window are still cooked (echoed,
    // CR->NL). That writes nothing, so a quiet spell cannot show it is
    // done; a person cannot type that fast, so wait the window out.
    pty.read_for(Duration::from_millis(300));
    re_entered
}

/// The screen the UI comes back to must show its chrome again without
/// waiting for something else to change: the hint, the model and the
/// session tokens.
pub fn assert_repainted_after(pty: &mut Pty, re_entered: usize, what: &str) {
    const CHROME: [&str; 3] = ["Type a prompt", "dryrun:dry-model", "no session"];
    pty.read_until(re_entered, Duration::from_secs(5), |raw| {
        let repainted = stripped(raw);
        CHROME.iter().all(|token| repainted.contains(token))
    });
    let repainted = since(pty, re_entered);
    let missing: Vec<&str> = CHROME
        .into_iter()
        .filter(|token| !repainted.contains(token))
        .collect();
    assert!(
        missing.is_empty(),
        "after {what} the screen was not repainted; still missing {missing:?}. \
         Printable bytes since re-entry: {repainted:?}"
    );
}

pub fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from.min(haystack.len())..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|at| from + at)
}

pub fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

pub fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

/// The 1-based (row, col) of the cursor-position sequence (`CSI r;c H`)
/// that placed each occurrence of `needle` from `from` on: the painter
/// positions the cursor before the first changed cell of a row, so this
/// is the screen row a piece of text was drawn on.
pub fn painted_at(haystack: &[u8], needle: &[u8], from: usize) -> Vec<(u16, u16)> {
    let mut positions = Vec::new();
    let mut at = from;
    while let Some(hit) = find(haystack, needle, at) {
        let mut end = hit;
        while let Some(start) = rfind(&haystack[..end], b"\x1b[") {
            let params: Vec<u8> = haystack[start + 2..hit]
                .iter()
                .copied()
                .take_while(|b| b.is_ascii_digit() || *b == b';')
                .collect();
            if haystack.get(start + 2 + params.len()) == Some(&b'H')
                && let Some((row, col)) = std::str::from_utf8(&params)
                    .ok()
                    .and_then(|p| p.split_once(';'))
                && let (Ok(row), Ok(col)) = (row.parse(), col.parse())
            {
                positions.push((row, col));
                break;
            }
            end = start;
        }
        at = hit + 1;
    }
    positions
}

/// Every SGR parameter list (`ESC [ ... m`) in the raw output, split into
/// its numeric parameters.
pub fn sgr_params(raw: &[u8]) -> Vec<Vec<u16>> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    let mut rest: &str = &text;
    while let Some(start) = rest.find("\x1b[") {
        rest = &rest[start + 2..];
        let end = rest
            .find(|c: char| !(('\x30'..='\x3f').contains(&c) || ('\x20'..='\x2f').contains(&c)));
        let Some(end) = end else { break };
        if rest.as_bytes()[end] == b'm' {
            let params = &rest[..end];
            if params.is_empty() {
                out.push(vec![0]);
            } else {
                out.push(
                    params
                        .split([';', ':'])
                        .map(|p| p.parse::<u16>().unwrap_or(u16::MAX))
                        .collect(),
                );
            }
        }
        let final_byte = rest[end..].chars().next().map_or(1, char::len_utf8);
        rest = &rest[end + final_byte..];
    }
    out
}

/// Whether some occurrence of `needle` at or after `from` is painted
/// under the DIM attribute: the SGR sequences within the 64 bytes before
/// it, read in order, leave DIM on (a `2` parameter standing on its own,
/// with no `22` or `0` after it). The arguments of an extended colour are
/// stepped over, so the `2` of a `38;2;r;g;b` truecolour is not mistaken
/// for the attribute.
pub fn painted_dim(raw: &[u8], from: usize, needle: &[u8]) -> bool {
    let mut at = from;
    while let Some(found) = find(raw, needle, at) {
        let start = found.saturating_sub(64);
        let dim = sgr_params(&raw[start..found])
            .iter()
            .fold(false, |dim, params| dim_after(params).unwrap_or(dim));
        if dim {
            return true;
        }
        at = found + needle.len();
    }
    false
}

/// What one SGR parameter list does to DIM: `Some(true)` when it switches
/// it on, `Some(false)` when it resets it (`22`, or `0` for everything),
/// `None` when it leaves it alone; the last word in the list wins.
pub fn dim_after(params: &[u16]) -> Option<bool> {
    let mut dim = None;
    let mut i = 0;
    while i < params.len() {
        match params[i] {
            38 | 48 | 58 => {
                i += match params.get(i + 1) {
                    Some(5) => 3,
                    Some(2) => 5,
                    _ => 1,
                };
                continue;
            }
            2 => dim = Some(true),
            0 | 22 => dim = Some(false),
            _ => {}
        }
        i += 1;
    }
    dim
}

/// Whether an SGR parameter list switches conceal on: an `8` standing on
/// its own. The arguments of an extended colour are stepped over, so a
/// palette index or channel value of 8 (`38;5;8`, `48;2;8;8;8`) is not
/// mistaken for the attribute.
pub fn is_conceal_sgr(params: &[u16]) -> bool {
    let mut i = 0;
    while i < params.len() {
        match params[i] {
            38 | 48 | 58 => {
                i += match params.get(i + 1) {
                    Some(5) => 3,
                    Some(2) => 5,
                    _ => 1,
                };
            }
            8 => return true,
            _ => i += 1,
        }
    }
    false
}

pub fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// Dirties a temp session the way the save-modal cases do: a dry-run turn
/// records nothing, so a session setting is what flips the dirty bit.
pub fn open_and_dirty_a_session(pty: &mut Pty) {
    start_temporary_session(pty, ".session");
    pty.send(b".set skills_enabled false\r").unwrap();
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
}

/// The first row of the Sessions pop-up, short enough to survive the
/// list column's truncation at 100 columns.
const TEMP_SESSION_ROW: &str = "+ Start a temporary";

/// Submits the bare `command` (`.session`, or `/session`), which opens the
/// Sessions pop-up, and picks its first row with Enter once the row is
/// drawn: the pop-up loads its list in the background.
pub fn pick_temporary_session(pty: &mut Pty, command: &str) {
    let at = pty.raw().len();
    pty.send(format!("{command}\r").as_bytes()).unwrap();
    wait_for_squeezed_after(pty, TEMP_SESSION_ROW, at, "the Sessions pop-up");
    key(pty, b"\r");
}

/// [`pick_temporary_session`], then waits for the transcript to say the
/// temporary session was entered.
pub fn start_temporary_session(pty: &mut Pty, command: &str) {
    let at = pty.raw().len();
    pick_temporary_session(pty, command);
    wait_for_squeezed_after(pty, "entered session temp", at, "the temporary session");
}

/// The dry-run config with its only client pointed at `fake` instead, so a
/// turn can carry a tool call. `save_session: false` keeps every exit
/// prompt-free, as in [`write_dry_run_config`].
pub fn write_fake_llm_config(dir: &Path, fake: &FakeLlm) {
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: fake:fake-model\n\
             function_calling_support: true\n\
             stream: true\n\
             save_session: false\n\
             vault_password_file: '{vault_pass}'\n\
             clients:\n\
             \x20 - type: openai-compatible\n\
             \x20   name: fake\n\
             \x20   api_base: '{api_base}'\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: fake-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             workspace_instructions: false\n\
             memory: false\n",
            vault_pass = vault_pass.display(),
            api_base = fake.api_base(),
        ),
    )
    .unwrap();
}

/// The fake-LLM config with its client speaking the Anthropic Messages
/// API (`type: claude`) to `fake`.
pub fn write_fake_claude_config(dir: &Path, fake: &FakeLlm) {
    write_fake_llm_config(dir, fake);
    replace_in_config(dir, "type: openai-compatible", "type: claude");
}

/// Replaces `from` with `to` in the config dir's `config.yaml`. `from` must
/// occur exactly once, so a case whose config drifted fails rather than
/// running on an unchanged or doubly edited config.
pub fn replace_in_config(dir: &Path, from: &str, to: &str) {
    let path = dir.join("config.yaml");
    let config = fs::read_to_string(&path).unwrap();
    assert_eq!(
        config.matches(from).count(),
        1,
        "{from:?} is not in {} exactly once:\n{config}",
        path.display()
    );
    fs::write(&path, config.replace(from, to)).unwrap();
}

/// Writes `extra` top-level YAML after the fake-LLM config, so a case can
/// add a setting (`document_loaders`, `enabled_tools`) while keeping
/// the fake model.
pub fn write_fake_llm_config_with(dir: &Path, fake: &FakeLlm, extra: &str) {
    write_fake_llm_config(dir, fake);
    let path = dir.join("config.yaml");
    let mut config = fs::read_to_string(&path).unwrap();
    config.push_str(extra);
    fs::write(&path, config).unwrap();
}

/// Drops one bash tool into the config's `functions/tools` dir; the binary
/// builds its shim on startup. No `set -e`: the fixture `tput` on PATH
/// exits 1 for everything but `cols`/`lines`, and the prompt helper's
/// colour assignments would abort the tool under it.
pub fn write_tool(dir: &Path, file: &str, body: &str) {
    let tools = dir.join("functions").join("tools");
    fs::create_dir_all(&tools).unwrap();
    fs::write(tools.join(file), body).unwrap();
}

/// Pumps the pty until `path` exists and is not empty, so the child's
/// output never backs up while the test waits on a side effect. A shell
/// `>` creates the file before it writes, so an existing but empty file
/// may be a write still under way; fixture markers write a word for this.
/// A fixture whose file the test reads back (an answer it recorded)
/// writes `<path>.part` and renames it to `path`, so the file appears
/// whole and a read right after this returns never sees half a value.
pub fn wait_for_file(pty: &mut Pty, path: &Path, what: &str) {
    let written = || fs::metadata(path).is_ok_and(|meta| meta.len() > 0);
    let deadline = std::time::Instant::now() + PTY_DEADLINE;
    while !written() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} ({}) never appeared with content:\n{text}",
            path.display(),
            text = pty.transcript()
        );
        pty.read_until(pty.raw().len(), Duration::from_millis(100), |_| written());
    }
}

/// Waits until `marker` is on screen with its surrounding whitespace
/// squeezed out (a rendered markdown cell may wrap it), returning the
/// transcript.
pub fn wait_for_squeezed(pty: &mut Pty, marker: &str, what: &str) -> String {
    let wanted = squeezed(marker);
    let shown = pty.read_until(0, PTY_DEADLINE, |raw| {
        squeezed(&stripped(raw)).contains(&wanted)
    });
    let text = pty.transcript();
    assert!(shown, "{what} never appeared:\n{text}");
    text
}

/// A confirm tool that also records the answer it got at `out`, so a
/// test can see the value the modal produced rather than only the
/// model's follow-up.
pub const RECORDING_CONFIRM_TOOL: &str = "#!/usr/bin/env bash\n\
    \n\
    # @describe Ask the user before continuing and record the answer.\n\
    # @option --out! Where to write the answer.\n\
    \n\
    # @env LLM_OUTPUT=/dev/stdout The output path\n\
    \n\
    # shellcheck disable=SC1090\n\
    source \"$LLM_PROMPT_UTILS_FILE\"\n\
    \n\
    main() {\n\
    \x20   local out v\n\
    \x20   out=\"$(jq -r '.out' <<< \"$LLM_TOOL_RAW_JSON\")\"\n\
    \x20   v=\"$(confirm \"Really do it? q9d-q\")\"\n\
    \x20   printf '%s' \"${v:-cancelled}\" > \"$out.part\"\n\
    \x20   mv \"$out.part\" \"$out\"\n\
    \x20   echo \"fixture confirm: ${v:-cancelled} q9d-r\" >> \"$LLM_OUTPUT\"\n\
    }\n";

pub fn squeezed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The messages of a chat request body, as (role, text, tool_call ids,
/// tool_call_id) rows. A content that is not a plain string comes back as
/// its JSON text.
pub fn messages(body: &str) -> Vec<(String, String, Vec<String>, Option<String>)> {
    let json: serde_json::Value = serde_json::from_str(body).expect("a JSON request body");
    json["messages"]
        .as_array()
        .expect("a messages array")
        .iter()
        .map(|m| {
            let text = match &m["content"] {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let calls = m["tool_calls"]
                .as_array()
                .map(|calls| {
                    calls
                        .iter()
                        .filter_map(|c| c["id"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            (
                m["role"].as_str().unwrap_or_default().to_string(),
                text,
                calls,
                m["tool_call_id"].as_str().map(str::to_string),
            )
        })
        .collect()
}

/// What the binary wrote after it last left the alternate screen, escapes
/// stripped, without the report lines `TTY_REPORT` prints.
pub fn printed_after_the_leave(pty: &Pty) -> String {
    let raw = pty.raw();
    let left = rfind(raw, LEAVE_ALT).expect("the alternate screen was never left");
    let tail = strip_ansi(&String::from_utf8_lossy(&raw[left + LEAVE_ALT.len()..]));
    assert!(
        tail.contains("tty-probe-done"),
        "the wrapper's report is missing after the leave: {tail:?}"
    );
    tail.lines()
        .filter(|line| {
            let line = line.trim();
            !(line.starts_with("exit=")
                || line.starts_with("tty-flags:")
                || line == "tty-probe-done")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Files under `dir` (outside the cache) that were not there before and
/// carry `name` in their path.
pub fn new_files_named(dir: &Path, before: &[PathBuf], name: &str) -> Vec<PathBuf> {
    walk(dir)
        .into_iter()
        .filter(|path| !before.contains(path))
        .filter(|path| !path.to_string_lossy().contains("/cache/"))
        .filter(|path| path.to_string_lossy().contains(name))
        .collect()
}

/// The dry-run config with two embedding models on the dry-run client, so
/// creating a RAG has something to ask about (which model, which
/// documents) instead of failing on "No available embedding model".
pub fn write_dry_run_config_with_embeddings(dir: &Path) {
    write_config(
        dir,
        "\x20     - name: dry-embed-a\n\
         \x20       type: embedding\n\
         \x20       max_input_tokens: 2048\n\
         \x20       default_chunk_size: 1000\n\
         \x20       max_batch_size: 100\n\
         \x20     - name: dry-embed-b\n\
         \x20       type: embedding\n\
         \x20       max_input_tokens: 2048\n\
         \x20       default_chunk_size: 1000\n\
         \x20       max_batch_size: 100\n\
         save_session: false\n",
    );
}

/// A copy of the binary under `<home>/.cargo/bin`, where the self-update
/// path classifies it as a Cargo install and asks `Update anyway?` before
/// it goes anywhere near the network.
pub fn cargo_installed_binary(dir: &Path) -> PathBuf {
    let bin_dir = dir.join("home").join(".cargo").join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let copy = bin_dir.join("coyote");
    // A copy, never a hard link: the metadata checked afterwards must be
    // this file's own, not shared with the binary cargo may rebuild.
    fs::copy(built_binary(), &copy).unwrap();
    copy
}

/// Waits for the modal `command` raises after `before`: every marker and
/// the modal's `Esc = cancel` legend are on screen and the terminal was
/// never released. Markers and screen are compared with all whitespace
/// removed, so a marker may be written as natural text even though the
/// modal wraps it.
///
/// The painter writes only the cells that changed, so a modal that
/// replaces one with the same options and legend sends only its new text,
/// minus any letters that already sat in the same cells, which
/// [`painted_after`] makes up for.
pub fn wait_for_the_modal(
    pty: &mut Pty,
    before: usize,
    command: &str,
    modal_markers: &[&str],
) -> String {
    let markers: Vec<String> = modal_markers
        .iter()
        .map(|marker| squeezed(marker))
        .collect();
    let shows_the_modal = |text: &str| {
        let flat = squeezed(text);
        markers.iter().all(|marker| flat.contains(marker.as_str())) && flat.contains("Esc=cancel")
    };
    let modal = painted_after(pty, before, shows_the_modal).unwrap_or_else(|since| {
        panic!(
            "`{command}` did not raise the modal showing {modal_markers:?} within {PTY_DEADLINE:?}:\n{since}"
        )
    });
    assert_eq!(
        count(pty.raw(), LEAVE_ALT),
        0,
        "the question of `{command}` released the terminal:\n{modal}"
    );
    modal
}

/// Reads the stream past `from` until `shows` holds for it, and returns
/// what matched. A stream read can lack letters that already sat in the
/// same cells, so whenever it has gone [`STREAM_REPAINT_AFTER`] without a
/// match a repaint in place is read and tried too; a screen that paints in
/// one go never triggers one, so its stream is unchanged. At
/// [`PTY_DEADLINE`] the stream since `from` comes back as the error.
pub fn painted_after(
    pty: &mut Pty,
    from: usize,
    shows: impl Fn(&str) -> bool,
) -> Result<String, String> {
    let deadline = Instant::now() + PTY_DEADLINE;
    let mut next_repaint = Instant::now() + STREAM_REPAINT_AFTER;
    loop {
        let window = next_repaint
            .min(deadline)
            .saturating_duration_since(Instant::now());
        if pty.read_until(from, window, |raw| shows(&stripped(raw))) {
            return Ok(since(pty, from));
        }
        let stream = since(pty, from);
        if Instant::now() >= next_repaint {
            let frame = repainted_in_place(pty);
            if shows(&frame) {
                return Ok(frame);
            }
            next_repaint = Instant::now() + STREAM_REPAINT_AFTER;
        }
        if Instant::now() >= deadline {
            return Err(stream);
        }
    }
}

/// [`painted_after`] for `needle`, whitespace squeezed out on both sides
/// since a cell that already held a blank is not rewritten, panicking with
/// `what` at the deadline.
pub fn wait_for_painted_after(pty: &mut Pty, needle: &str, from: usize, what: &str) -> String {
    let wanted = squeezed(needle);
    painted_after(pty, from, |text| squeezed(text).contains(&wanted)).unwrap_or_else(|since| {
        panic!("{what}: {needle:?} was not painted within {PTY_DEADLINE:?}:\n{since}")
    })
}

/// Esc on the modal, then a repaint forced by a resize so the frame can
/// be checked for the modal's legend being gone. The height flips between
/// two values from whatever it is now: a resize to the size the pty
/// already has is a no-op, and then no repaint follows.
pub fn esc_cancels_the_modal(pty: &mut Pty, command: &str) {
    pty.read_for(HOTKEY_GAP);
    let pressed_at = pty.raw().len();
    pty.send(b"\x1b").unwrap();
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
    let rows = if pty.rows().unwrap() == 59 { 60 } else { 59 };
    let resized_at = read_repaint(pty, Duration::from_millis(800), |pty| {
        pty.resize(rows, 110).unwrap();
    });
    let since = strip_ansi(&String::from_utf8_lossy(&pty.raw()[pressed_at..]));
    assert!(
        pty.raw().len() > resized_at,
        "no repaint followed the resize after Esc on the modal of `{command}`:\n{since}"
    );
    assert!(
        !squeezed(&since).contains("Esc=cancel"),
        "the modal of `{command}` is still up after Esc:\n{since}"
    );
}

/// Runs one fake-LLM turn with no session open, then `.session <name>`:
/// the question whether to carry the exchange into the new session is
/// asked as the modal, not refused. Returns the pty with the modal up.
/// The fake comes back with the pty so it outlives every later turn.
pub fn open_session_after_a_turn(dir: &Path, name: &str) -> (Pty, FakeLlm) {
    open_session_after_a_turn_with(
        dir,
        &[],
        "",
        vec![Reply::Text("fixture first reply xk3".to_string())],
        &format!(".session {name}"),
    )
}

/// [`open_session_after_a_turn`] with command-line flags for the UI (a
/// `-r <role>`), YAML appended to the fake-LLM config, the replies the
/// fake serves for the turn (one of them shows `fixture first reply xk3`),
/// and the command that starts the session (`/session`, `.session <name>`).
pub fn open_session_after_a_turn_with(
    dir: &Path,
    args: &[&str],
    extra_config: &str,
    replies: Vec<Reply>,
    command: &str,
) -> (Pty, FakeLlm) {
    let fake = FakeLlm::start(replies);
    write_fake_llm_config_with(dir, &fake, extra_config);
    let mut pty = spawn_tui_with_args(dir, &[], args);

    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    pty.send(b"first question xk3\r").unwrap();
    wait_for_squeezed(&mut pty, "fixture first reply xk3", "the first reply");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));
    let asked_at = pty.raw().len();
    if matches!(command, ".session" | "/session") {
        pick_temporary_session(&mut pty, command);
    } else {
        pty.send(format!("{command}\r").as_bytes()).unwrap();
    }
    let asked = pty.read_until(asked_at, PTY_DEADLINE, |raw| {
        squeezed(&stripped(raw)).contains("incorporatesthelastquestionandanswer")
    });
    assert!(
        asked,
        "`{command}` after a turn did not ask about the last exchange within {PTY_DEADLINE:?}:\n{}",
        since(&pty, asked_at)
    );
    pty.read_for(HOTKEY_GAP);
    (pty, fake)
}

/// Answers the open modal with `key` and checks the session comes up: the
/// footer names it, `.info session` shows it empty or holding the
/// exchange, and the UI leaves clean. (The window is grown first: the
/// repaint that forces paints every footer cell, where an incremental one
/// skips the cells the old footer shared, and the whole table then fits.)
pub fn answer_and_expect_session(mut pty: Pty, key: &[u8], name: &str, empty: bool) {
    pty.send(key).unwrap();
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
    // The quiet read can end before the answer is handled, and a frame
    // painted then still shows the old footer: repaint until one names the
    // session, and let the assert below show the last frame if none does.
    let grown_at = repaint_until(&mut pty, 120, 120, |frame| squeezed(frame).contains(name));
    let grown = since(&pty, grown_at);
    assert!(
        squeezed(&grown).contains(name),
        "the footer does not name `{name}` after answering the modal with {key:?}:\n{grown}"
    );
    let info_at = pty.raw().len();
    pty.send(b".info session\r").unwrap();
    pty.wait_for_after("total_tokens", info_at, PTY_DEADLINE)
        .expect("`.info session` never rendered after the modal was answered");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
    let since = strip_ansi(&String::from_utf8_lossy(&pty.raw()[info_at..]));
    assert_eq!(
        squeezed(&since).contains("total_tokens0"),
        empty,
        "the session after answering with {key:?} should be empty: {empty}\n{since}"
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}

/// The question `Agent::init` asks when the agent has documents attached,
/// as the plain REPL has always worded it.
pub const INIT_RAG_QUESTION: &str = "The agent has documents attached, init RAG?";

/// An agent with one markdown document beside its config, so starting it
/// asks whether to initialize its RAG.
pub fn write_agent_with_documents(dir: &Path, name: &str) {
    let agent_dir = dir.join("agents").join(name);
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("notes.md"),
        "# Notes\n\nThe probe document for the agent's knowledge base.\n",
    )
    .unwrap();
    fs::write(
        agent_dir.join("config.yaml"),
        format!(
            "name: {name}\n\
             description: an agent with documents\n\
             version: 0.1.0\n\
             instructions: |\n\
             \x20 You are an assistant with notes. Reply briefly.\n\
             documents:\n\
             \x20 - notes.md\n"
        ),
    )
    .unwrap();
}

/// The one shape every no-tty refusal has: `Refusing to <action>
/// non-interactively. Re-run in a terminal<remedy>`. Returns the action
/// and the remedy, or `None` when no line of `out` has the shape.
pub fn refusal_shape(out: &str) -> Option<(String, String)> {
    const HEAD: &str = "Refusing to ";
    const MIDDLE: &str = " non-interactively. Re-run in a terminal";
    out.lines().find_map(|line| {
        let line = line.trim_start_matches("Error: ");
        let rest = line.strip_prefix(HEAD)?;
        let at = rest.find(MIDDLE)?;
        Some((
            rest[..at].to_string(),
            rest[at + MIDDLE.len()..].to_string(),
        ))
    })
}

/// The remedy a `coyote --install` refusal ends with.
pub const CLI_INSTALL_REMEDY: &str = ", with --install-force (installs), or with --yes (updates).";

/// The remedy a `.install` refusal in the plain REPL ends with.
pub const REPL_CONFLICT_REMEDY: &str = ", with --force (installs).";

/// The head of the refusal an `.install` with no one to ask gives at the
/// conflicting MCP server `write_conflicting_local_mcp_server` seeds.
pub const MCP_CONFLICT_REFUSAL: &str =
    "Refusing to merge the already-installed MCP server 'bundle-k7s-server' non-interactively";
/// Where every no-terminal refusal sends the user.
pub const TERMINAL_HINT: &str = "Re-run in a terminal";

/// The title on the top rule of the box waiting on the user.
const YOUR_TURN_LABEL: &str = "your turn";

/// Whether an SGR sequence sets a foreground, background or underline
/// colour (the 16 named colours, their bright twins, or a 38/48/58
/// extended-colour introducer).
pub fn is_colour_sgr(params: &[u16]) -> bool {
    let mut i = 0;
    while i < params.len() {
        let p = params[i];
        if (30..=37).contains(&p)
            || (40..=47).contains(&p)
            || (90..=97).contains(&p)
            || (100..=107).contains(&p)
            || p == 38
            || p == 48
            || p == 58
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Writes an `$EDITOR` that records into `launched` the path it was asked
/// to open and, on a second line, whether that file `existed` or was
/// `missing` when the editor started; a missing file is saved the way an
/// editor's save would (a new role or macro exists only once its editor
/// wrote it). Returns the editor's path.
pub fn recording_editor(dir: &Path, launched: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let editor = dir.join("recording-editor.sh");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" > '{launched}'\n\
             if [ -e \"$1\" ]; then echo existed; else echo missing; printf 'saved\\n' > \"$1\"; fi >> '{launched}'\n\
             exit 0\n",
            launched = launched.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    editor.to_str().unwrap().to_string()
}

/// Runs one git command in `repo`, with an identity so `commit` works on a
/// machine without one, and with the developer's global and system config
/// shut out so signing, hook paths or a default branch name cannot leak
/// into the fixture repo.
pub fn git(repo: &Path, args: &[&str]) {
    let status = spawn_child(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.email=tests@example.invalid",
                "-c",
                "user.name=tests",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null()),
    )
    .and_then(|mut child| child.wait())
    .unwrap();
    assert!(
        status.success(),
        "git {args:?} failed in {}",
        repo.display()
    );
}

/// The bundle's `mcp.json`: one stdio server whose env references every
/// name in `secrets` as `{{NAME}}`.
pub fn bundle_mcp_json(secrets: &[&str]) -> String {
    let env: Vec<String> = secrets
        .iter()
        .map(|name| format!("\"{name}_VAR\": \"{{{{{name}}}}}\""))
        .collect();
    format!(
        "{{\"mcpServers\": {{\"bundle-k7s-server\": {{\"type\": \"stdio\", \"command\": \"echo\", \
         \"args\": [\"k7s\"], \"env\": {{{}}}}}}}}}\n",
        env.join(", ")
    )
}

/// A local git repository laid out as a bundle (`coyote-bundle.yaml`, a
/// role, an `mcp.json` referencing `secrets`), committed so `.install`
/// can clone it, at `dir/bundle-src`. Returns the repository path.
pub fn write_bundle_repo(dir: &Path, name: &str, secrets: &[&str]) -> PathBuf {
    let repo = dir.join("bundle-src");
    write_bundle_repo_at(&repo, name, secrets);
    repo
}

/// `write_bundle_repo` at a path of the caller's choosing, for a test
/// that installs two bundles; the store tells bundles apart by source.
pub fn write_bundle_repo_at(repo: &Path, name: &str, secrets: &[&str]) {
    fs::create_dir_all(repo.join("roles")).unwrap();
    fs::write(repo.join("coyote-bundle.yaml"), format!("name: {name}\n")).unwrap();
    fs::write(
        repo.join("roles").join(format!("{name}-role.md")),
        "---\nmodel: fake:fake-model\n---\nYou are the bundle role.\n",
    )
    .unwrap();
    fs::write(
        repo.join("roles").join(format!("{name}-obsolete.md")),
        "---\nmodel: fake:fake-model\n---\nYou are the role the update drops.\n",
    )
    .unwrap();
    fs::write(repo.join("mcp.json"), bundle_mcp_json(secrets)).unwrap();
    git(repo, &["init", "-q"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "bundle"]);
}

/// A local `mcp.json` holding the server `write_bundle_repo` ships under a
/// different definition, so the merge hits a conflict it would otherwise
/// resolve through a menu. Returns what was written.
pub fn write_conflicting_local_mcp_server(dir: &Path) -> String {
    let local = "{\"mcpServers\": {\"bundle-k7s-server\": {\"type\": \"stdio\", \"command\": \"printf\", \
                 \"args\": [\"local-definition-k7s\"], \"env\": {}}}}\n";
    fs::write(dir.join("mcp.json"), local).unwrap();
    local.to_string()
}

/// The UI after `.info` still takes keys, then Ctrl+D leaves it clean.
pub fn assert_ui_alive_then_quit(pty: &mut Pty, after: &str) -> String {
    let info_at = pty.raw().len();
    pty.send(b".info\r").unwrap();
    wait_for_painted_after(
        pty,
        INFO_LAST_ROW,
        info_at,
        &format!("`.info` after {after} never rendered"),
    );
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    transcript
}

/// Forces a full repaint and returns the stripped frame painted since the
/// resize; the painter only repaints changed cells, so a frame read
/// straight after a key may be a partial diff.
pub fn repainted_frame(pty: &mut Pty, rows: u16, cols: u16) -> String {
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));
    let from = read_repaint(pty, Duration::from_millis(800), |pty| {
        pty.resize(rows, cols).unwrap();
    });
    strip_ansi(&String::from_utf8_lossy(&pty.raw()[from..]))
}

/// How long a forced repaint may take to start before the frame is read
/// as it stands. A loaded runner can hold the repaint past the settle
/// window, which would otherwise read an empty frame.
pub const REPAINT_START_DEADLINE: Duration = Duration::from_secs(5);

/// How long the UI must write nothing before a settle takes it as done
/// with the last key or command: well past the gap between two writes of
/// one repaint, and longer than the throbber's 100 ms tick.
pub const SETTLE_QUIET: Duration = Duration::from_millis(150);

/// A full clear: Ctrl+L writes it just before the frame it schedules, and
/// a resize inside the frame it paints.
const CLEAR: &[u8] = b"\x1b[2J";
/// The end of a synchronized-update frame; the UI paints every frame as
/// one.
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// Whether `raw` holds a whole full repaint: a clear, then the end of the
/// frame painted with it. Every frame after a clear paints every cell.
fn holds_full_repaint(raw: &[u8]) -> bool {
    find(raw, CLEAR, 0).is_some_and(|clear| find(raw, SYNC_END, clear).is_some())
}

/// Drains output already in flight, then runs `ask` (a resize or Ctrl+L)
/// and reads until the child writes anything after it, or until
/// [`REPAINT_START_DEADLINE`] lapses, then until the full repaint it asked
/// for is whole, for at most `settle`: a repaint that starts late is still
/// read whole, and one drawn some other way is read for the whole of
/// `settle`. Returns the raw offset taken just before `ask`.
pub fn read_repaint(pty: &mut Pty, settle: Duration, ask: impl FnOnce(&mut Pty)) -> usize {
    // Drained until 20 ms bring nothing, so a clear still in flight from an
    // earlier repaint lands before `from` and is not taken for this one.
    pty.drain(Duration::from_millis(20), DRAIN_QUIET_CAP);
    let from = pty.raw().len();
    ask(pty);
    pty.read_until(from, REPAINT_START_DEADLINE, |raw| !raw.is_empty());
    pty.read_until(from, settle, holds_full_repaint);
    from
}

/// How long [`ctrl_l_frame`] and [`read_repaint`] drain a UI that never
/// goes quiet, such as one streaming a reply, before they ask for the
/// repaint anyway.
const DRAIN_QUIET_CAP: Duration = Duration::from_secs(2);

/// Sends Ctrl+L and reads until the full repaint it asks for is written:
/// the UI clears the screen, then paints every cell in one
/// synchronized-update frame, so the frame is whole at the first
/// `CSI ? 2026 l` after the clear. Returns those bytes, from the clear
/// on, and panics with everything read if the frame has not closed by
/// [`PTY_DEADLINE`] after the send. One call takes at most about
/// [`DRAIN_QUIET_CAP`] plus [`PTY_DEADLINE`]. Unlike a fixed settle, a
/// throbber repainting on every tick cannot keep the read open, add its
/// diff frames after the result, or pass a frame it painted before the
/// clear for the repaint.
pub fn ctrl_l_frame(pty: &mut Pty) -> String {
    // Drained until 20 ms bring nothing, so a clear still in flight from an
    // earlier repaint lands before `at` and is not taken for this one.
    let drain_capped = !pty.drain(Duration::from_millis(20), DRAIN_QUIET_CAP);
    let at = pty.raw().len();
    pty.send(b"\x0c").unwrap();
    pty.read_until(at, PTY_DEADLINE, holds_full_repaint);
    let raw = pty.raw();
    let frame = find(raw, CLEAR, at).and_then(|clear| Some((clear, find(raw, SYNC_END, clear)?)));
    let Some((clear, end)) = frame else {
        panic!(
            "Ctrl+L painted no closed frame within {PTY_DEADLINE:?} (the drain before it \
             {} its {DRAIN_QUIET_CAP:?} cap); read since it:\n{:?}",
            if drain_capped {
                "hit"
            } else {
                "went quiet before"
            },
            String::from_utf8_lossy(&raw[at..])
        );
    };
    String::from_utf8_lossy(&raw[clear..end + SYNC_END.len()]).into_owned()
}

/// How long [`painted_after`] reads the stream alone before it also reads
/// a repaint in place.
pub const STREAM_REPAINT_AFTER: Duration = Duration::from_secs(3);

/// A full repaint at the size the pty has now: one row taller and back,
/// since a resize to the current size is a no-op. Returns the stripped
/// frame painted after the size is restored.
pub fn repainted_in_place(pty: &mut Pty) -> String {
    let from = repaint_in_place(pty);
    strip_ansi(&String::from_utf8_lossy(&pty.raw()[from..]))
}

/// [`repainted_in_place`], returning the raw offset the restored frame
/// starts after instead of the frame.
pub fn repaint_in_place(pty: &mut Pty) -> usize {
    let (rows, cols) = pty.size().unwrap();
    read_repaint(pty, Duration::from_millis(300), |pty| {
        pty.resize(rows + 1, cols).unwrap();
    });
    read_repaint(pty, Duration::from_millis(800), |pty| {
        pty.resize(rows, cols).unwrap();
    })
}

/// A full repaint at 100 columns: the height flips between 30 and 32 rows
/// from whatever it is now, so every call is a real resize and the UI
/// paints every cell.
pub fn flipped_frame(pty: &mut Pty) -> String {
    let rows = if pty.rows().unwrap() == 30 { 32 } else { 30 };
    repainted_frame(pty, rows, 100)
}

/// How many repaints [`repainted_frame_showing`] tries before it gives up.
pub const REPAINTS: usize = 6;

/// The first fully repainted frame that shows `needle`, panicking with
/// `what` after [`REPAINTS`] repaints without it. The pager covers cells
/// that may already hold the same characters, so a diff paint read
/// straight off the pty can miss part of a string the screen does show.
pub fn repainted_frame_showing(pty: &mut Pty, needle: &str, what: &str) -> String {
    let mut frame = String::new();
    for _ in 0..REPAINTS {
        frame = flipped_frame(pty);
        if squeezed(&frame).contains(&squeezed(needle)) {
            return frame;
        }
    }
    panic!("{what}:\n{frame}");
}

/// The byte range of the composer's field in a repainted frame: from the
/// end of the rule above it to the start of the rule below it, the last
/// two runs of rule characters on screen.
fn field_span(frame: &str) -> (usize, usize) {
    const RULE: char = '\u{2500}';
    let Some(last) = frame.rfind(RULE) else {
        return (0, frame.len());
    };
    let bottom = frame[..last].trim_end_matches(RULE).len();
    let top = frame[..bottom]
        .rfind(RULE)
        .map_or(0, |at| at + RULE.len_utf8());
    (top, bottom)
}

/// The composer's text in a repainted frame of the dry-run config: what
/// sits between the field's rules, runs of blanks folded to one space.
pub fn composer_row(frame: &str) -> String {
    composer_row_with_footer(frame, "dryrun:dry-model")
}

/// The tasks pop-up's way out, on its bottom border at every width.
pub const TASKS_HINT: &str = "q/Esc = close";
/// The threads pop-up's narrow legend, which also ends its wide one.
pub const THREADS_HINT: &str = "Enter/o open  q/Esc back";

/// The tasks pop-up's body in a repainted frame: what is drawn after the
/// top border holding its `Tasks` title and before the bottom border
/// holding `TASKS_HINT`. The frame is the paint stream, not a grid, so
/// the body also holds the transcript cells in the margin beside the box.
pub fn roster_band(frame: &str) -> &str {
    let title = frame
        .rfind("\u{250c}Tasks")
        .unwrap_or_else(|| panic!("the tasks pop-up's title is not on screen:\n{frame}"));
    let after_title = &frame[title..];
    let body_start = after_title
        .find('\u{2510}')
        .map_or(0, |corner| corner + '\u{2510}'.len_utf8());
    let rest = &after_title[body_start..];
    let hint = rest
        .find(TASKS_HINT)
        .unwrap_or_else(|| panic!("the tasks pop-up's hint is not on screen:\n{frame}"));
    let body_end = rest[..hint].rfind('\u{2514}').unwrap_or(hint);
    &rest[..body_end]
}

/// A tool that records its pid at `pid_file` and then becomes a sleep far
/// longer than a test runs, so the recorded pid is the sleeper's.
pub fn sleeping_tool(pid_file: &Path) -> String {
    format!(
        "#!/usr/bin/env bash\n\
         \n\
         # @describe Sleep for a long time.\n\
         \n\
         # @env LLM_OUTPUT=/dev/stdout The output path\n\
         \n\
         main() {{\n\
         \x20   echo $$ > \"{}\"\n\
         \x20   exec sleep 300\n\
         }}\n",
        pid_file.display()
    )
}

pub fn alive(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks the pid and touches no memory.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Whether `pid` is still a `sleep`; a recorded pid that has exited may
/// since belong to some other process.
pub fn still_sleeping(pid: i32) -> bool {
    spawn_child(
        Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .and_then(process::Child::wait_with_output)
    .is_ok_and(|out| {
        let comm = String::from_utf8_lossy(&out.stdout);
        Path::new(comm.trim()).file_name() == Some("sleep".as_ref())
    })
}

/// Kills the recorded sleepers when the test ends, so a failed assertion
/// does not leave them running for five minutes.
pub struct Sleepers(pub Vec<PathBuf>);

impl Drop for Sleepers {
    fn drop(&mut self) {
        for file in &self.0 {
            if let Some(pid) = fs::read_to_string(file)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
                .filter(|&pid| alive(pid) && still_sleeping(pid))
            {
                // SAFETY: kill takes a pid and a signal number and touches no memory.
                let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// The vault refuses a password file anyone else can read; the fixture
/// writes it with the default mode, so a case that stores a secret
/// tightens it first.
pub fn secure_vault_password_file(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir.join("vault-pass"), fs::Permissions::from_mode(0o600)).unwrap();
}

/// The notice the UI used to print instead of asking, gone now that the
/// question is a modal.
pub const RETIRED_RAG_NOTICE: &str = "starting without RAG";

/// Starts the UI on an agent-with-documents config and sends `.agent
/// <name>`; hands back the pty and the byte offset the command was sent
/// at once the Confirm modal asking `init RAG?` is on screen.
pub fn open_the_init_rag_modal(dir: &Path, name: &str) -> (Pty, usize) {
    write_dry_run_config_with_embeddings(dir);
    write_agent_with_documents(dir, name);
    let mut pty = spawn_tui(dir, &[]);

    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    read_repaint(&mut pty, Duration::from_millis(300), |pty| {
        pty.resize(40, 120).unwrap();
    });
    let before = pty.raw().len();
    let command = format!(".agent {name}");
    pty.send(format!("{command}\r").as_bytes()).unwrap();
    let modal = wait_for_the_modal(
        &mut pty,
        before,
        &command,
        &[&squeezed(INIT_RAG_QUESTION), "y=yes"],
    );
    assert!(
        !squeezed(&modal).contains("(Y/n)") && !squeezed(&modal).contains("(y/N)"),
        "`init RAG?` was asked on the raw tty, not in the modal:\n{modal}"
    );
    assert!(
        !modal.contains(RETIRED_RAG_NOTICE),
        "the retired `{RETIRED_RAG_NOTICE}` notice was printed under the UI:\n{modal}"
    );
    (pty, before)
}

pub const REPAINT_SETTLE: Duration = Duration::from_millis(500);
pub const STOP_NOTICE: &str = "Rewind stops at the last";
pub const MACRO_STOP_NOTICE: &str = "Rewind stops at the last macro turn";
pub const MID_TURN_MARKER: &str = "(sent mid-turn)";
/// How many times a request body carries a line the user sent mid-turn once
/// the model has read it: the copy in the tool result's notifications and the
/// user turn that follows the result. This holds for the harness's
/// fake:fake-model, which accepts a user turn after tool results (see
/// Model::accepts_user_after_tool); a model that refuses one carries the
/// notification copy only.
pub const MID_TURN_COPIES: usize = 2;
/// xterm's legacy encoding of Alt+Up.
pub const ALT_UP: &[u8] = b"\x1b[1;3A";
pub const DOWN: &[u8] = b"\x1b[B";
pub const CTRL_C: &[u8] = b"\x03";
pub const CTRL_D: &[u8] = b"\x04";
pub const CTRL_R: &[u8] = b"\x12";
pub const CTRL_O: &[u8] = b"\x0f";
pub const ESC: &[u8] = b"\x1b";

/// [`write_dry_run_config`] with `extra` appended as top-level YAML.
pub fn write_dry_run_config_with(dir: &Path, extra: &str) {
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             stream: true\n\
             save_session: false\n\
             vault_password_file: '{vault_pass}'\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             {extra}\
             workspace_instructions: false\n\
             memory: false\n",
            vault_pass = vault_pass.display(),
        ),
    )
    .unwrap();
}

/// A non-isolated macro whose steps run on the live session.
pub fn write_macro(dir: &Path, name: &str, steps: &[&str]) {
    let macros = dir.join("macros");
    fs::create_dir_all(&macros).unwrap();
    let mut body = String::from("description: a live-session macro\nisolated: false\nsteps:\n");
    for step in steps {
        body.push_str(&format!("  - {step}\n"));
    }
    fs::write(macros.join(format!("{name}.yaml")), body).unwrap();
}

/// A non-isolated macro of two plain prompts: two exchanges recorded on
/// the live session under one transcript row.
pub fn write_two_prompt_macro(dir: &Path, name: &str) {
    let macros = dir.join("macros");
    fs::create_dir_all(&macros).unwrap();
    fs::write(
        macros.join(format!("{name}.yaml")),
        "description: two prompts on the live session\n\
         isolated: false\n\
         steps:\n\
         \x20 - macro-prompt-one\n\
         \x20 - macro-prompt-two\n",
    )
    .unwrap();
}

/// Writes an executable shell script at `dir/<name>` and returns its path.
pub fn write_script(dir: &Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join(name);
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script.to_str().unwrap().to_string()
}

/// Marks `<marker>-started`, then waits (at most eight seconds) for
/// `<marker>-release` before finishing.
pub const SLEEP_TOOL: &str = "#!/usr/bin/env bash\n\
    \n\
    # @describe Wait until released.\n\
    # @option --marker! Path prefix for the start and release files.\n\
    \n\
    # @env LLM_OUTPUT=/dev/stdout The output path\n\
    \n\
    main() {\n\
    \x20   local marker\n\
    \x20   marker=\"$(jq -r '.marker' <<< \"$LLM_TOOL_RAW_JSON\")\"\n\
    \x20   echo started > \"${marker}-started\"\n\
    \x20   for _ in $(seq 1 160); do\n\
    \x20       [ -e \"${marker}-release\" ] && break\n\
    \x20       sleep 0.05\n\
    \x20   done\n\
    \x20   echo \"fixture slept\" >> \"$LLM_OUTPUT\"\n\
    }\n";

pub fn sleep_call(marker: &Path) -> Reply {
    Reply::ToolCall {
        name: "fixture_sleep".to_string(),
        arguments: format!("{{\"marker\": \"{}\"}}", marker.display()),
    }
}

pub fn since(pty: &Pty, from: usize) -> String {
    stripped(&pty.raw()[from.min(pty.raw().len())..])
}

/// The printable text of raw terminal output.
pub fn stripped(raw: &[u8]) -> String {
    strip_ansi(&String::from_utf8_lossy(raw))
}

/// Forces a full repaint by resizing and returns the raw offset it starts
/// after.
pub fn repaint(pty: &mut Pty, rows: u16, cols: u16) -> usize {
    // A resize to the size it already has raises no SIGWINCH, so the UI
    // would paint nothing and the wait would run out.
    if pty.size().is_ok_and(|size| size == (rows, cols)) {
        return repaint_in_place(pty);
    }
    read_repaint(pty, REPAINT_SETTLE, |pty| pty.resize(rows, cols).unwrap())
}

/// [`repaint`] and the stripped frame it painted. Unlike
/// [`repainted_frame`] no settle is read before the resize, only output
/// already in flight, and the frame is read for at most
/// [`REPAINT_SETTLE`] once it starts.
pub fn repainted_frame_after_resize(pty: &mut Pty, rows: u16, cols: u16) -> String {
    let at = repaint(pty, rows, cols);
    since(pty, at)
}

/// [`repaint`] to `rows` by `cols`, then repaints in place until the
/// stripped frame satisfies `shows` or [`PTY_DEADLINE`] lapses, and
/// returns the raw offset the last frame starts after. One repaint can
/// come back short on a loaded runner, and a resize to the size the pty
/// already has paints nothing, so a single read is not a frame.
/// It never asserts `shows`: the caller checks the frame past the offset.
#[must_use]
pub fn repaint_until(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> usize {
    let deadline = Instant::now() + PTY_DEADLINE;
    let mut at = repaint(pty, rows, cols);
    while !shows(&since(pty, at)) && Instant::now() < deadline {
        at = repaint_in_place(pty);
    }
    at
}

/// [`repaint_until`] for a frame holding every one of `markers`, whitespace
/// squeezed out on both sides.
#[must_use]
pub fn repaint_showing(pty: &mut Pty, rows: u16, cols: u16, markers: &[&str]) -> usize {
    repaint_until(pty, rows, cols, |frame| {
        let flat = squeezed(frame);
        markers
            .iter()
            .all(|marker| flat.contains(&squeezed(marker)))
    })
}

/// How long a key may go unseen before it is sent again. A key that
/// reaches the terminal while the UI handles a resize can be dropped by
/// the terminal library, and the palette helpers resize on every repaint.
const KEY_RESEND_AFTER: Duration = Duration::from_secs(3);

/// Types `typed` into an empty composer, then repaints at `rows` by `cols`
/// (or `cols + 1`, flipped on `toggle` so every resize is real) until the
/// composer reads `typed` alone past the prompt bar and the palette band
/// above it is drawn, and returns that frame's screen, rows joined by
/// newlines. The UI rebuilds the band after each key, so the band in that
/// frame is the one for the whole of `typed`. A line not seen whole after
/// [`KEY_RESEND_AFTER`] is cleared and typed again. The band has no
/// border, title or no-match row, so a `typed` nothing matches never ends
/// the wait: it panics with the last frame at [`PTY_DEADLINE`].
pub fn type_until_the_band_shows(
    pty: &mut Pty,
    typed: &str,
    rows: u16,
    cols: u16,
    toggle: &mut bool,
) -> String {
    let sigil = typed.chars().next();
    // A row is led by the sigil, or for a sub-verb listed by verb alone
    // (`mcp-server  Show ...` under `.info mcp-server`) by the typed word.
    let leads = [
        sigil,
        typed
            .rsplit(' ')
            .next()
            .and_then(|word| word.chars().next()),
    ];
    let deadline = Instant::now() + PTY_DEADLINE;
    pty.send(typed.as_bytes()).unwrap();
    let mut sent_at = Instant::now();
    loop {
        *toggle = !*toggle;
        let cols = if *toggle { cols + 1 } else { cols };
        let at = repaint(pty, rows, cols);
        let screen = screen_after(pty.raw(), at, rows, cols);
        let frame = screen.join("\n");
        let composer = composer_row(&frame);
        let reads_typed = composer
            .trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && Some(c) != sigil)
            == typed;
        let band = match palette_band(&screen) {
            None => Err("the frame has no band between the transcript and the composer"),
            Some(band)
                if !band.iter().any(|row| {
                    let row = row.trim_start();
                    leads.iter().flatten().any(|&lead| row.starts_with(lead))
                }) =>
            {
                Err("the band holds no row led by the sigil or the word being typed")
            }
            Some(_) => Ok(()),
        };
        if reads_typed && band.is_ok() {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "the composer did not read {typed:?} under a drawn palette band within \
             {PTY_DEADLINE:?} (composer read {composer:?}; {}):\n{frame}",
            band.err().unwrap_or("the band was drawn")
        );
        if !reads_typed && sent_at.elapsed() >= KEY_RESEND_AFTER {
            clear_the_composer(pty, rows, cols, toggle);
            pty.send(typed.as_bytes()).unwrap();
            sent_at = Instant::now();
        }
    }
}

/// Sends Ctrl+U, which empties a one-line draft and, unlike Ctrl+C,
/// neither quits from an empty composer nor interrupts a running turn,
/// then repaints at `rows` by `cols` (or one column wider, flipped on
/// `toggle`) until the composer shows its placeholder. Keys typed after
/// this cannot reach the UI before the clear has been handled. Ctrl+U is
/// sent again if the draft is still there after [`KEY_RESEND_AFTER`].
pub fn clear_the_composer(pty: &mut Pty, rows: u16, cols: u16, toggle: &mut bool) {
    let deadline = Instant::now() + PTY_DEADLINE;
    pty.send(b"\x15").unwrap();
    let mut sent_at = Instant::now();
    loop {
        *toggle = !*toggle;
        let cols = if *toggle { cols + 1 } else { cols };
        let at = repaint(pty, rows, cols);
        let frame = screen_after(pty.raw(), at, rows, cols).join("\n");
        if shows_placeholder(&squeezed(&frame)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the composer still held a draft after {PTY_DEADLINE:?} (composer read {:?}):\n{frame}",
            composer_row(&frame)
        );
        if sent_at.elapsed() >= KEY_RESEND_AFTER {
            pty.send(b"\x15").unwrap();
            sent_at = Instant::now();
        }
    }
}

/// The rows of a screen the palette band takes: between the status row
/// under the transcript's closing rule and the composer's top rule, the
/// last three rows holding a rule. None when the screen has fewer.
fn palette_band(screen: &[String]) -> Option<&[String]> {
    let rules: Vec<usize> = screen
        .iter()
        .enumerate()
        .filter(|(_, row)| row.contains("\u{2500}\u{2500}"))
        .map(|(at, _)| at)
        .collect();
    let [.., closing, top, _bottom] = rules[..] else {
        return None;
    };
    screen.get(closing + 2..top)
}

/// A fresh full frame on every call: the width alternates so the resize
/// is never coalesced away.
pub fn next_frame(pty: &mut Pty, toggle: &mut bool) -> String {
    *toggle = !*toggle;
    repainted_frame_after_resize(pty, 40, if *toggle { 101 } else { 100 })
}

pub fn wait_for_squeezed_after(pty: &mut Pty, marker: &str, from: usize, what: &str) -> String {
    let wanted = squeezed(marker);
    let shown = pty.read_until(from, PTY_DEADLINE, |raw| {
        squeezed(&stripped(raw)).contains(&wanted)
    });
    let text = since(pty, from);
    assert!(
        shown,
        "{what}: {marker:?} never appeared on screen; searched since offset {from}:\n{text}\nlast read:\n{}",
        pty.transcript()
    );
    text
}

/// Repaints with Ctrl+L until the `pending:` strip is gone (a queued line
/// still running) or the deadline passes.
pub fn wait_until_no_pending(pty: &mut Pty) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let repainted = strip_ansi(&ctrl_l_frame(pty));
        if !repainted.contains("pending:") {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the queue strip outlived the turn:\n{repainted}"
        );
        pty.read_for(Duration::from_millis(300));
    }
}

/// Repaints in place until no turn is running (the status row's `Esc to
/// interrupt` is gone), panicking with `what` at [`PTY_DEADLINE`].
pub fn wait_until_no_turn_runs(pty: &mut Pty, what: &str) {
    let deadline = Instant::now() + PTY_DEADLINE;
    loop {
        let frame = repainted_in_place(pty);
        if !frame.contains("Esc to interrupt") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "a turn was still running {PTY_DEADLINE:?} after {what}:\n{frame}"
        );
    }
}

/// Repaints in place until the screen shows the empty composer with no
/// busy status row, panicking with `what` at [`PTY_DEADLINE`]. Keys sent
/// before a turn that took the terminal back has ended can be dropped
/// with what the terminal queued while it was released.
pub fn wait_until_idle(pty: &mut Pty, what: &str) {
    let deadline = Instant::now() + PTY_DEADLINE;
    loop {
        let frame = repainted_in_place(pty);
        if shows_placeholder(&squeezed(&frame)) && !frame.contains("Esc to interrupt") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: the UI was not idle within {PTY_DEADLINE:?}:\n{frame}"
        );
    }
}

/// Quit from a composer that may hold a draft of any number of lines, or
/// sit under an overlay: [`clear_any_draft`] sends Ctrl+C, which drops the
/// whole draft and closes what it opened, only when a repainted frame
/// lacks the placeholder, so it never meets the idle empty composer it
/// would quit. The Ctrl+D after it, in a write of its own, meets an empty
/// composer and quits, unless a band left the placeholder in view: the
/// band takes that Ctrl+D as close, and a second one quits. Only that
/// case waits out the gap.
pub fn quit_clearing_any_draft(pty: &mut Pty) -> String {
    clear_any_draft(pty);
    let pressed_at = pty.raw().len();
    pty.send(CTRL_D).unwrap();
    if pty
        .wait_for_after("tty-probe-done", pressed_at, FULL_HOTKEY_GAP)
        .is_err()
    {
        let _ = pty.send(CTRL_D);
    }
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    transcript
}

pub fn quit_and_check(pty: &mut Pty) -> String {
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    transcript
}

/// Exit from a composer that may hold a draft and a session that may be
/// dirty: the draft is cleared, and a save question is answered no.
pub fn quit_declining_save(pty: &mut Pty) -> String {
    clear_any_draft(pty);
    let mut from = pty.raw().len();
    pty.send(CTRL_D).unwrap();
    let deadline = std::time::Instant::now() + PTY_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let moved = pty.read_until(from, remaining, |raw| {
            let text = stripped(raw);
            text.contains("tty-probe-done") || text.contains("Save session?")
        });
        let text = pty.transcript();
        if text.contains("tty-probe-done") {
            assert_eq!(exit_code(&text), 0, "{text}");
            return text;
        }
        assert!(moved, "the session did not end:\n{text}");
        pty.read_for(HOTKEY_GAP);
        from = pty.raw().len();
        pty.send(b"n").unwrap();
    }
}

/// The composer's text in a repainted frame: what sits between the
/// field's rules, cut at `footer_marker` should the frame end before the
/// rule below the field, runs of blanks folded to one space. The label
/// the idle composer's top rule ends with is not part of the text.
pub fn composer_row_with_footer(frame: &str, footer_marker: &str) -> String {
    let (top, bottom) = field_span(frame);
    let field = &frame[top..bottom];
    let field = field
        .trim_start()
        .strip_prefix(YOUR_TURN_LABEL)
        .unwrap_or(field);
    let footer = field.find(footer_marker).unwrap_or(field.len());
    field[..footer]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// What sits above the composer's top rule in a repainted frame:
/// transcript rows and, while a turn runs, the status strip with the
/// queue preview.
pub fn above_rule(frame: &str) -> String {
    let (top, _) = field_span(frame);
    frame[..top].trim_end_matches('\u{2500}').to_string()
}

/// The placeholder is on screen: the composer holds no draft.
pub fn shows_placeholder(flat: &str) -> bool {
    flat.contains("Typeapromptora.command") || flat.contains("Typeapromptora/command")
}

/// Clears a prefilled draft without risking the idle-empty Ctrl+C quit.
/// The frame is read after a real resize (a width the tests never park
/// on, flipped from the pty's current width so two calls in a row both
/// repaint).
pub fn clear_any_draft(pty: &mut Pty) {
    let cols = if pty.size().unwrap().1 == 98 { 99 } else { 98 };
    let frame = repainted_frame_after_resize(pty, 60, cols);
    if !shows_placeholder(&squeezed(&frame)) {
        pty.send(CTRL_C).unwrap();
        pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));
    }
}

/// Esc Esc on the idle empty composer; returns the offset the picker was
/// asked at, with the band on screen.
pub fn open_rewind_picker(pty: &mut Pty) -> usize {
    let picker_at = pty.raw().len();
    pty.send(b"\x1b").unwrap();
    pty.read_for(Duration::from_millis(150));
    pty.send(b"\x1b").unwrap();
    pty.wait_for_after("Rewind to", picker_at, PTY_DEADLINE)
        .expect("Esc Esc did not open the rewind picker");
    pty.read_for(HOTKEY_GAP);
    picker_at
}

/// The picker's band below its header in a repainted frame.
pub fn picker_band(frame: &str) -> String {
    frame.split("Rewind to").nth(1).unwrap_or("").to_string()
}

/// A frame with the picker on it: a forced repaint at `cols`, or what
/// the picker painted when it opened if the resize was coalesced away.
pub fn picker_frame(pty: &mut Pty, picker_at: usize, cols: u16) -> String {
    let frame = repainted_frame_after_resize(pty, 60, cols);
    if frame.contains("Rewind to") {
        frame
    } else {
        since(pty, picker_at)
    }
}

/// Runs a dry-run exchange and waits for its user cell, led by the bar.
/// Returns once the turn has ended, so an idle-only key works next.
/// Every caller runs coloured, so a user cell drawn with the `NO_COLOR`
/// `> ` gutter is a regression and times out here.
pub fn dry_run_exchange(pty: &mut Pty, prompt: &str) {
    let at = pty.raw().len();
    pty.send(format!("{prompt}\r").as_bytes()).unwrap();
    let cell = squeezed(&format!("\u{258E} {prompt}"));
    let shown = pty.read_until(at, PTY_DEADLINE, |raw| {
        squeezed(&stripped(raw)).contains(&cell)
    });
    assert!(
        shown,
        "the exchange's user cell for {prompt:?} never appeared:\n{}",
        squeezed(&since(pty, at))
    );
    wait_until_no_turn_runs(pty, &format!("the exchange {prompt:?}"));
}

/// Submits `prompt` to the dry-run model and returns once its turn has
/// ended. First Enter must be seen handled: the stream since the send
/// shows the user cell or the status row's `Esc to interrupt`. Nothing is
/// resized for [`KEY_RESEND_AFTER`] after a send, since a key that
/// reaches the UI while it handles a resize can be dropped. After that a
/// repaint in place reads the composer, which is pinned to the bottom and
/// so visible at any height: while it still holds the prompt, Enter is
/// sent again (Enter on an empty composer sends nothing, so a late first
/// Enter cannot submit twice); once the prompt was seen typed and has left
/// it, Enter was handled. Then repaints in place must show the
/// placeholder and no running turn. The prompt itself need not be on
/// screen at the end: on a short terminal the reply can push all of it
/// out of view.
pub fn submit_and_settle(pty: &mut Pty, prompt: &str, what: &str) {
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));
    let at = pty.raw().len();
    pty.send(format!("{prompt}\r").as_bytes()).unwrap();
    let mut waiting_since = Instant::now();
    let cell = squeezed(&format!("\u{258E} {prompt}"));
    let typed = squeezed(prompt);
    let handled = |flat: &str| flat.contains(&cell) || flat.contains("Esctointerrupt");
    let deadline = Instant::now() + PTY_DEADLINE;
    loop {
        let window = (waiting_since + KEY_RESEND_AFTER)
            .min(deadline)
            .saturating_duration_since(Instant::now());
        if pty.read_until(at, window, |raw| handled(&squeezed(&stripped(raw)))) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: {prompt:?} was never handled within {PTY_DEADLINE:?}:\n{}",
            since(pty, at)
        );
        let frame = repainted_in_place(pty);
        if squeezed(&composer_row(&frame)).contains(&typed) {
            pty.send(b"\r").unwrap();
        } else if handled(&squeezed(&frame)) || squeezed(&since(pty, at)).contains(&typed) {
            break;
        }
        waiting_since = Instant::now();
    }
    let deadline = Instant::now() + PTY_DEADLINE;
    loop {
        let frame = repainted_in_place(pty);
        if shows_placeholder(&squeezed(&frame)) && !frame.contains("Esc to interrupt") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: {prompt:?} had no finished turn within {PTY_DEADLINE:?}:\n{frame}\nstream since the send:\n{:?}",
            String::from_utf8_lossy(&pty.raw()[at..])
        );
    }
}

/// Runs an exchange against the fake model and waits for its reply and
/// the end of the turn.
pub fn fake_exchange(pty: &mut Pty, prompt: &str, reply: &str) {
    let at = pty.raw().len();
    pty.send(format!("{prompt}\r").as_bytes()).unwrap();
    wait_for_squeezed_after(pty, reply, at, &format!("the reply to `{prompt}`"));
    wait_until_no_turn_runs(pty, &format!("the reply to `{prompt}`"));
}

/// `.session <name>` on the idle composer. After an exchange the REPL
/// asks whether the new session should incorporate the last question and
/// answer: that Confirm is answered `n` past the idle gate. Returns once
/// a fully repainted footer carries the name (an incremental repaint
/// skips the cells the old footer shared with the new one) and the
/// composer is idle again; the footer can take the name a frame before
/// the composer settles. Each pass resizes to a width flipped from the
/// pty's current one, so every pass repaints.
pub fn start_session(pty: &mut Pty, name: &str) {
    let at = pty.raw().len();
    pty.send(format!(".session {name}\r").as_bytes()).unwrap();
    let deadline = std::time::Instant::now() + PTY_DEADLINE;
    let question = squeezed("incorporates the last question and answer?");
    let token = squeezed(&format!("{name} . agents"));
    let mut answered = false;
    loop {
        pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(300));
        let text = squeezed(&since(pty, at));
        if !answered && text.contains(&question) {
            pty.read_for(HOTKEY_GAP);
            pty.send(b"n").unwrap();
            answered = true;
            pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
        }
        let cols = if pty.size().unwrap().1 == 100 {
            101
        } else {
            100
        };
        let frame = repainted_frame_after_resize(pty, 60, cols);
        let flat = squeezed(&frame);
        let named = flat.contains(&token);
        if named && !flat.contains(&question) && shows_placeholder(&flat) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            if named {
                panic!(
                    "the session question is still up or the composer is not idle after `.session {name}`:\n{frame}"
                );
            }
            panic!(
                "the footer's `{name}` session token never appeared:\n{}",
                since(pty, at)
            );
        }
    }
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(400));
}

/// The UI is idle again and its composer takes keys: a draft no earlier
/// call typed shows up, and Ctrl+U clears it off the composer row again.
/// The offset is read just before the keys go out, never earlier than
/// `after`, so a late repaint of an earlier frame cannot pass for the
/// draft. Callers time how long a turn held the UI by when this returns,
/// hence the wait for no busy status row first. An editor that emptied
/// the line can leave the composer without its placeholder, so neither
/// wait looks for it. Ctrl+U goes out again if the draft is still there
/// after [`KEY_RESEND_AFTER`], since the repaints that check for it
/// resize and a key landing during a resize can be dropped.
pub fn assert_composer_takes_keys(pty: &mut Pty, after: usize, what: &str) {
    static DRAFT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    wait_until_no_turn_runs(pty, what);
    let draft = format!(
        "composerdraft{}",
        DRAFT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let typed_at = pty.raw().len().max(after);
    pty.send(draft.as_bytes()).unwrap();
    wait_for_painted_after(
        pty,
        &draft,
        typed_at,
        &format!("keys were not handled after {what}"),
    );
    pty.send(b"\x15").unwrap();
    let mut sent_at = Instant::now();
    let deadline = Instant::now() + PTY_DEADLINE;
    loop {
        let frame = repainted_in_place(pty);
        if !composer_row(&frame).contains(&draft) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Ctrl+U did not clear the draft typed after {what}:\n{frame}"
        );
        if sent_at.elapsed() >= KEY_RESEND_AFTER {
            pty.send(b"\x15").unwrap();
            sent_at = Instant::now();
        }
    }
}

/// The composer takes a fresh line: a `!echo` probe sent now shows its
/// output. The offset is read just before the send and the shell
/// computes a marker no earlier probe printed, so a late repaint of an
/// earlier frame cannot pass for it.
pub fn assert_composer_takes_fresh_keys(pty: &mut Pty, what: &str) {
    static PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let probe = PROBE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let at = pty.raw().len();
    pty.send(format!("!echo composer-probe-{probe}-$((6*7))\r").as_bytes())
        .unwrap();
    wait_for_painted_after(
        pty,
        &format!("composer-probe-{probe}-42"),
        at,
        &format!("keys were not handled after {what}"),
    );
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(300));
}

/// Waits for the terminal to be handed away and taken back: alt-screen
/// leave, re-enter and bracketed paste back on. Returns the re-entry
/// offset.
pub fn wait_for_lend_and_return(pty: &mut Pty, from: usize, what: &str) -> usize {
    let left = pty
        .wait_for_raw(LEAVE_ALT, from, PTY_DEADLINE)
        .unwrap_or_else(|e| panic!("{what} did not release the terminal: {e}"));
    let re_entered = pty
        .wait_for_raw(ENTER_ALT, left, PTY_DEADLINE)
        .unwrap_or_else(|e| panic!("after {what} the alternate screen was not re-entered: {e}"));
    pty.wait_for_raw(PASTE_ON, re_entered, PTY_DEADLINE)
        .unwrap_or_else(|e| panic!("after {what} bracketed paste was not re-enabled: {e}"));
    // Raw mode is re-applied after the mode sequences and writes nothing,
    // so no quiet spell shows it is back: keys sent too soon are cooked.
    pty.read_for(Duration::from_millis(300));
    re_entered
}

/// Sends one key and lets the parser see it alone (Esc must not be
/// glued to the next byte), reading until the UI has gone quiet after
/// drawing it, or for the whole 250 ms when it draws nothing.
pub fn key(pty: &mut Pty, bytes: &[u8]) {
    pty.send(bytes).unwrap();
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(250));
}

/// Files under `dir` (outside the cache) carrying `name` in their path.
pub fn files_named(dir: &Path, name: &str) -> Vec<PathBuf> {
    walk(dir)
        .into_iter()
        .filter(|path| !path.to_string_lossy().contains("/cache/"))
        .filter(|path| path.to_string_lossy().contains(name))
        .collect()
}

/// The pid a script wrote to `path`. The file is created empty before
/// the pid lands in it, so an empty or partial read is retried until the
/// deadline.
pub fn wait_for_pid_in(pty: &mut Pty, path: &Path, what: &str) -> i32 {
    let deadline = std::time::Instant::now() + PTY_DEADLINE;
    loop {
        if let Some(pid) = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        let text = pty.read_for(Duration::from_millis(50));
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: no pid landed in {}:\n{text}",
            path.display()
        );
    }
}

/// Waits up to `limit` for `pid` to be gone; true when it is.
pub fn wait_for_process_gone(pid: i32, limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while alive(pid) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// The sleepers a test forked and has not yet seen die. A pid proven
/// gone is taken out at once, since a freed pid may be someone else's
/// by now; the rest are killed only when the test panics, so a failed
/// assertion leaves none behind.
pub struct SleeperPids(pub Vec<i32>);

impl SleeperPids {
    pub fn forget(&mut self, pid: i32) {
        self.0.retain(|&held| held != pid);
    }
}

impl Drop for SleeperPids {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for &pid in &self.0 {
            // SAFETY: kill takes a pid and a signal number and touches no memory.
            let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// [`spawn_tui_under`] with the tty on stdin, for a case that only swaps
/// the wrapper.
pub fn spawn_tui_under_wrapper(dir: &Path, extra_env: &[(&str, &str)], wrapper: &str) -> Pty {
    spawn_tui_under(dir, extra_env, wrapper, "/dev/tty")
}

/// Drives Ctrl-Z under the job-control wrapper up to the point where the
/// shell has the terminal back: alternate screen and bracketed paste gone
/// before the shell spoke, cooked tty. Returns the raw offset of the
/// shell's `job-stopped` line.
pub fn suspend_and_check_handback(pty: &mut Pty, before_suspend: usize) -> usize {
    pty.send(b"\x1a").unwrap();
    let stopped = pty
        .wait_for("stopped-probe-done", PTY_DEADLINE)
        .expect("Ctrl-Z did not stop the job (the shell never regained the terminal)");
    let left_at = find(pty.raw(), LEAVE_ALT, before_suspend)
        .unwrap_or_else(|| panic!("Ctrl-Z stopped the job without leaving the alternate screen"));
    let stopped_marker = find(pty.raw(), b"job-stopped", before_suspend).unwrap();
    assert!(
        left_at < stopped_marker,
        "the alternate screen was left only after the shell regained the terminal"
    );
    assert!(
        find(pty.raw(), PASTE_OFF, before_suspend).is_some_and(|off| off < stopped_marker),
        "bracketed paste was still enabled when the shell got the terminal back"
    );
    let flags = stopped
        .lines()
        .find_map(|line| line.strip_prefix("stopped-tty-flags: "))
        .unwrap();
    let tokens: Vec<&str> = flags
        .split(|c: char| c.is_whitespace() || c == ';')
        .collect();
    for flag in ["echo", "icanon"] {
        assert!(
            tokens.contains(&flag),
            "the suspended UI left the shell with {flag} off:\n{stopped}"
        );
    }
    stopped_marker
}

/// The screen the bytes from `from` on leave behind, row by row, on a
/// `rows` x `cols` terminal that was blank at `from`: cursor moves, erases
/// and text are applied, every other sequence is skipped. It reads what
/// the UI drew of its own accord, with no forced repaint, so a check on it
/// sees the frames the user saw.
pub fn screen_after(raw: &[u8], from: usize, rows: u16, cols: u16) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let (rows, cols) = (usize::from(rows), usize::from(cols));
    let mut grid = vec![vec![' '; cols]; rows];
    let (mut row, mut col) = (0usize, 0usize);
    let text = String::from_utf8_lossy(&raw[from.min(raw.len())..]).into_owned();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\x1b' => match chars.get(i + 1) {
                Some('[') => {
                    let start = i + 2;
                    let mut end = start;
                    while chars
                        .get(end)
                        .is_some_and(|c| ('\x20'..='\x3f').contains(c))
                    {
                        end += 1;
                    }
                    let Some(&finale) = chars.get(end) else { break };
                    let params: String = chars[start..end].iter().collect();
                    let private = params.starts_with('?');
                    let nums: Vec<usize> = params
                        .trim_start_matches('?')
                        .split(';')
                        .map(|n| n.parse().unwrap_or(0))
                        .collect();
                    let n = |k: usize, default: usize| {
                        nums.get(k).copied().filter(|&v| v > 0).unwrap_or(default)
                    };
                    match finale {
                        'H' | 'f' => {
                            row = (n(0, 1) - 1).min(rows - 1);
                            col = (n(1, 1) - 1).min(cols - 1);
                        }
                        'J' if nums.first() == Some(&2) || nums.first() == Some(&3) => {
                            grid.iter_mut().for_each(|line| line.fill(' '));
                        }
                        'J' => {
                            grid[row][col..].fill(' ');
                            grid[row + 1..].iter_mut().for_each(|line| line.fill(' '));
                        }
                        'K' => grid[row][col..].fill(' '),
                        'h' | 'l' if private && params.contains("1049") => {
                            grid.iter_mut().for_each(|line| line.fill(' '));
                        }
                        'A' => row = row.saturating_sub(n(0, 1)),
                        'B' => row = (row + n(0, 1)).min(rows - 1),
                        'C' => col = (col + n(0, 1)).min(cols - 1),
                        'D' => col = col.saturating_sub(n(0, 1)),
                        'G' => col = (n(0, 1) - 1).min(cols - 1),
                        _ => {}
                    }
                    i = end + 1;
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    let mut j = i + 2;
                    while j < chars.len()
                        && chars[j] != '\x07'
                        && !(chars[j] == '\x1b' && chars.get(j + 1) == Some(&'\\'))
                    {
                        j += 1;
                    }
                    i = if chars.get(j) == Some(&'\x07') {
                        j + 1
                    } else {
                        j + 2
                    };
                }
                Some(_) => i += 2,
                None => break,
            },
            '\r' => {
                col = 0;
                i += 1;
            }
            '\n' => {
                row = (row + 1).min(rows - 1);
                i += 1;
            }
            c if c.is_control() => i += 1,
            c => {
                let width = c.width().unwrap_or(0);
                if width > 0 && col < cols {
                    grid[row][col] = c;
                    for k in 1..width {
                        if col + k < cols {
                            grid[row][col + k] = ' ';
                        }
                    }
                    col = (col + width).min(cols);
                }
                i += 1;
            }
        }
    }
    grid.into_iter()
        .map(|line| line.into_iter().collect::<String>().trim_end().to_string())
        .collect()
}
