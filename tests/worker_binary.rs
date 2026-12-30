//! Black-box coverage of `coyote --worker`: the flag refuses every other mode and every
//! flag it would ignore with a usage error before anything starts, a worker that must
//! not run refuses before its node starts, and on unix a running worker leaves on
//! SIGTERM or SIGINT, saying so, with exit code 0.
//!
//! The worker joins a `mesh.rnsd.port` loopback listener this test owns, accepted and
//! held silent, so nothing leaves the machine. Every wait is bounded.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, process};

use support::bin::{Dirs, DryRunConfig, coyote_command};

const ENABLED: &str = "{enabled: true}";
/// A refusal comes before the node starts, so it is quick; a worker still running at
/// this point got past the checks.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(30);
/// No relay listens here; a refusing worker never dials it.
const UNUSED_RNSD_PORT: u16 = 9;

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("coyote-worker-{label}-{}-{unique}", process::id()));
        for dir in ["config", "home", "tmp", "rnsd-config"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }

    fn dirs(&self) -> Dirs {
        Dirs {
            config: self.root.join("config"),
            cache: self.root.join("tmp").join("coyote"),
            home: self.root.join("home"),
            temp: self.root.join("tmp"),
        }
    }

    /// `worker` is the `mesh.worker` block as a YAML flow mapping.
    fn write_config(&self, rnsd_port: u16, worker: &str) {
        let dirs = self.dirs();
        let vault_pass = dirs.config.join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        DryRunConfig::default()
            .vault_password_file(&vault_pass)
            .setting("function_calling_support: true")
            .append(&format!(
                "mesh:\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {rnsd_port}}}\n\
                 \x20 worker: {worker}\n"
            ))
            .write(&dirs.config);
    }

    fn identity_minted(&self) -> bool {
        self.dirs()
            .config
            .join("mesh")
            .join("identity.key")
            .exists()
    }

    fn worker(&self, extra: &[&str]) -> Command {
        let dirs = self.dirs();
        let mut command = coyote_command(&dirs);
        command
            .arg("--worker")
            .args(extra)
            .env("NO_COLOR", "1")
            .env("XDG_CACHE_HOME", &dirs.temp)
            // The rnsd stats reader looks in /etc/reticulum before HOME; a debug build
            // reads this dir instead, so the test never reads the developer's rnsd.
            .env("COYOTE_TEST_RNSD_CONFIG_DIR", self.root.join("rnsd-config"))
            .env_remove("IS_SANDBOX")
            .current_dir(&dirs.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Runs a worker expected to refuse, killing it if it is still up after
/// `REFUSAL_TIMEOUT`.
fn refused(command: &mut Command) -> (Output, String) {
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + REFUSAL_TIMEOUT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "the worker was still running after {REFUSAL_TIMEOUT:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stderr)
}

fn assert_refused_before_the_node(sandbox: &Sandbox, output: &Output, stderr: &str) {
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("Worker node up as "), "{stderr}");
    assert!(output.stdout.is_empty(), "{stderr}");
    assert!(
        !sandbox.identity_minted(),
        "the refusing worker started a node"
    );
}

#[test]
fn help_lists_the_worker_flag_with_its_purpose_and_an_example() {
    for flag in ["--help", "-h"] {
        let sandbox = Sandbox::new("help");
        let dirs = sandbox.dirs();
        let output = coyote_command(&dirs)
            .arg(flag)
            .env("NO_COLOR", "1")
            .current_dir(&dirs.home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert_eq!(output.status.code(), Some(0), "{flag}: {stdout}");
        let entry = stdout
            .split("\n\n")
            .find(|block| block.contains("--worker"))
            .unwrap_or_else(|| panic!("{flag} does not list --worker: {stdout}"));
        let entry = entry.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(entry.contains("SIGTERM"), "{flag}: {entry}");
        assert!(
            entry.contains("Example: `coyote --worker`"),
            "{flag}: {entry}"
        );
        assert!(!stdout.contains('\x1b'), "{flag}: {stdout:?}");
        assert!(!sandbox.identity_minted(), "{flag} started a node");
    }
}

#[test]
fn worker_beside_another_mode_is_a_usage_error_naming_both_flags() {
    for (other, named) in [
        (&["--headless"][..], "'--headless'"),
        (&["--acp-server"], "'--acp-server'"),
        (&["--macro", "m"], "'--macro <MACRO>'"),
        (&["--tui"], "'--tui'"),
        (&["--repl"], "'--repl'"),
        (&["--json"], "'--json'"),
        (&["--agent", "a"], "'--agent <AGENT>'"),
        (&["--role", "r"], "'--role <ROLE>'"),
        (&["--session", "s"], "'--session"),
        (&["--dry-run"], "'--dry-run'"),
        (
            &["--dangerously-skip-permissions"],
            "'--dangerously-skip-permissions'",
        ),
        (&["--model", "x"], "'--model <MODEL>'"),
        (&["--execute"], "'--execute'"),
        (&["--code"], "'--code'"),
        (&["--file", "f"], "'--file <FILE|URL>'"),
        (&["--rag", "r"], "'--rag <RAG>'"),
        (&["--empty-session"], "'--empty-session'"),
    ] {
        let sandbox = Sandbox::new("conflict");
        let output = sandbox.worker(other).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(2), "{other:?}: {stderr}");
        assert!(
            stderr.contains("'--worker'") && stderr.contains(named),
            "{other:?}: {stderr}"
        );
        assert!(!stderr.contains('\x1b'), "{other:?}: {stderr:?}");
        assert!(output.stdout.is_empty(), "{other:?}");
        assert!(!sandbox.identity_minted(), "{other:?} started a node");
    }
}

#[test]
fn a_disabled_worker_refuses_naming_the_setting() {
    let sandbox = Sandbox::new("disabled");
    sandbox.write_config(UNUSED_RNSD_PORT, "{enabled: false}");

    let (output, stderr) = refused(&mut sandbox.worker(&[]));

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(stderr.contains("mesh.worker.enabled: true"), "{stderr}");
}

#[test]
fn a_worker_inside_a_sandbox_refuses_to_nest() {
    let sandbox = Sandbox::new("nested");
    sandbox.write_config(UNUSED_RNSD_PORT, ENABLED);

    let (output, stderr) = refused(sandbox.worker(&[]).env("IS_SANDBOX", "1"));

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(stderr.contains("Refusing to nest sandboxes"), "{stderr}");
}

#[test]
fn an_empty_is_sandbox_still_counts_as_set() {
    let sandbox = Sandbox::new("nested-empty");
    sandbox.write_config(UNUSED_RNSD_PORT, ENABLED);

    let (output, stderr) = refused(sandbox.worker(&[]).env("IS_SANDBOX", ""));

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(stderr.contains("Refusing to nest sandboxes"), "{stderr}");
}

#[test]
fn worker_beside_a_bare_session_flag_is_a_usage_error() {
    let sandbox = Sandbox::new("bare-session");
    let output = sandbox.worker(&["--session"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("'--worker'") && stderr.contains("'--session"),
        "{stderr}"
    );
    assert!(!sandbox.identity_minted());
}

#[test]
fn a_bad_profile_refuses_naming_the_profile_and_its_key() {
    let sandbox = Sandbox::new("bad-profile");
    sandbox.write_config(
        UNUSED_RNSD_PORT,
        "{enabled: true, profiles: [{name: broken, macro: ['!ls']}]}",
    );

    let (output, stderr) = refused(&mut sandbox.worker(&[]));

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(
        stderr.contains("mesh.worker.profiles[broken].macro["),
        "{stderr}"
    );
}

#[test]
fn every_bad_profile_is_named_in_one_refusal() {
    let sandbox = Sandbox::new("bad-profiles");
    sandbox.write_config(
        UNUSED_RNSD_PORT,
        "{enabled: true, profiles: [\
         {name: first, macro: ['!ls']}, \
         {name: fine, macro: [hi]}, \
         {name: second, macro: ['!pwd']}]}",
    );

    let (output, stderr) = refused(&mut sandbox.worker(&[]));

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(
        stderr.contains("mesh.worker.profiles[first].macro["),
        "{stderr}"
    );
    assert!(
        stderr.contains("mesh.worker.profiles[second].macro["),
        "{stderr}"
    );
    assert!(!stderr.contains("profiles[fine]"), "{stderr}");
}

#[test]
fn a_profile_with_a_sandbox_key_refuses_naming_the_profile() {
    for value in ["false", "true"] {
        let sandbox = Sandbox::new("sandbox-key");
        sandbox.write_config(
            UNUSED_RNSD_PORT,
            &format!(
                "{{enabled: true, profiles: [{{name: fine, macro: [hi]}}, {{name: open, macro: [hi], sandbox: {value}}}]}}"
            ),
        );

        let (output, stderr) = refused(&mut sandbox.worker(&[]));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(
            stderr.contains(
                "mesh.worker.profiles[open].sandbox is set, but every work run uses a sandbox; remove the sandbox key"
            ),
            "{value}: {stderr}"
        );
        assert!(!stderr.contains("profiles[fine]"), "{value}: {stderr}");
    }
}

#[test]
fn a_profile_with_a_sandbox_key_of_any_value_refuses() {
    for value in ["null", "~", "'no'", "0", "{}", "[]"] {
        let sandbox = Sandbox::new("sandbox-key-any");
        sandbox.write_config(
            UNUSED_RNSD_PORT,
            &format!("{{enabled: true, profiles: [{{name: odd, macro: [hi], sandbox: {value}}}]}}"),
        );

        let (output, stderr) = refused(&mut sandbox.worker(&[]));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(stderr.contains("profiles[odd]"), "{value}: {stderr}");
        assert!(stderr.contains("sandbox"), "{value}: {stderr}");
    }
}

#[test]
fn a_refused_worker_does_not_prompt_even_with_stdin_open() {
    let sandbox = Sandbox::new("no-prompt");
    sandbox.write_config(UNUSED_RNSD_PORT, "{enabled: false}");

    // A piped stdin that stays open: a prompt would block here until the timeout.
    let mut command = sandbox.worker(&[]);
    command.stdin(Stdio::piped());
    let (output, stderr) = refused(&mut command);

    assert_refused_before_the_node(&sandbox, &output, &stderr);
    assert!(
        !stderr.contains("(Y/n)") && !stderr.contains("(y/N)"),
        "{stderr}"
    );
}

#[cfg(unix)]
mod sbx {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

    const SANDBOXED: &str = "{enabled: true, profiles: [{name: boxed, macro: [hi]}]}";

    /// A PATH of one dir, holding a stub `sbx` that prints `version_line` when given.
    fn path_with(sandbox: &Sandbox, version_line: Option<&str>) -> PathBuf {
        let bin = sandbox.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        if let Some(line) = version_line {
            let stub = bin.join("sbx");
            fs::write(&stub, format!("#!/bin/sh\necho '{line}'\n")).unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    fn a_sandboxed_profile_with_no_sbx_on_path_refuses_with_the_install_link() {
        let sandbox = Sandbox::new("no-sbx");
        sandbox.write_config(UNUSED_RNSD_PORT, SANDBOXED);

        let (output, stderr) = refused(sandbox.worker(&[]).env("PATH", path_with(&sandbox, None)));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(
            stderr.contains("`sbx` binary not found in PATH"),
            "{stderr}"
        );
        assert!(stderr.contains("Install Docker Sandboxes"), "{stderr}");
    }

    #[test]
    fn a_worker_with_no_profiles_still_refuses_with_no_sbx_on_path() {
        let sandbox = Sandbox::new("no-sbx-no-profiles");
        sandbox.write_config(UNUSED_RNSD_PORT, ENABLED);

        let (output, stderr) = refused(sandbox.worker(&[]).env("PATH", path_with(&sandbox, None)));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(
            stderr.contains("`sbx` binary not found in PATH"),
            "{stderr}"
        );
        assert!(
            stderr.contains("install or upgrade sbx and sign in to it"),
            "{stderr}"
        );
    }

    #[test]
    fn a_sandboxed_profile_with_an_old_sbx_refuses_with_the_minimum_version() {
        let sandbox = Sandbox::new("old-sbx");
        sandbox.write_config(UNUSED_RNSD_PORT, SANDBOXED);
        let path = path_with(&sandbox, Some("sbx version v0.44.9 abc1234"));

        let (output, stderr) = refused(sandbox.worker(&[]).env("PATH", path));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(stderr.contains("sbx v0.44.9 is too old"), "{stderr}");
        assert!(stderr.contains("sbx v0.45.0 or newer"), "{stderr}");
    }

    #[test]
    fn a_sandboxed_profile_with_an_unreadable_sbx_version_refuses() {
        let sandbox = Sandbox::new("garbled-sbx");
        sandbox.write_config(UNUSED_RNSD_PORT, SANDBOXED);
        let path = path_with(&sandbox, Some("sbx version garbled"));

        let (output, stderr) = refused(sandbox.worker(&[]).env("PATH", path));

        assert_refused_before_the_node(&sandbox, &output, &stderr);
        assert!(
            stderr.contains("printed no version Coyote can read"),
            "{stderr}"
        );
        assert!(stderr.contains("needs a current sbx"), "{stderr}");
    }

    #[test]
    fn sigterm_during_a_stalled_sbx_check_stops_the_worker_before_its_node() {
        let sandbox = Sandbox::new("stalled-sbx");
        sandbox.write_config(UNUSED_RNSD_PORT, SANDBOXED);
        let bin = path_with(&sandbox, None);
        let marker = sandbox.root.join("sbx-pid");
        let stub = bin.join("sbx");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let stderr_path = sandbox.root.join("stderr");
        let mut child = sandbox
            .worker(&[])
            .env("PATH", &bin)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + REFUSAL_TIMEOUT;
        let sbx_pid = loop {
            if let Some(pid) = fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            {
                break pid;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "the worker never ran sbx: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            thread::sleep(Duration::from_millis(20));
        };
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // SAFETY: kill takes a pid and a signal number and touches no memory.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the worker ignored SIGTERM while sbx was stalled");
            }
            thread::sleep(Duration::from_millis(50));
        };
        // SAFETY: as above. The stalled stub outlives the worker, so the test ends it.
        unsafe { libc::kill(sbx_pid, libc::SIGKILL) };

        let stderr = fs::read_to_string(&stderr_path).unwrap();
        assert_eq!(status.code(), Some(0), "{stderr}");
        assert!(
            stderr.contains("Worker stopped before its node started."),
            "{stderr}"
        );
        assert!(!stderr.contains("Worker node up as "), "{stderr}");
        assert!(!sandbox.identity_minted());
    }
}

#[cfg(unix)]
mod signals {
    use super::*;

    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ExitStatus};
    use std::sync::mpsc;

    use crate::support::sbx::SbxEnv;

    const UP_TIMEOUT: Duration = Duration::from_secs(60);
    const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
    const UP_LINE: &str = "Worker node up as ";
    const STOPPED_LINE: &str = "Worker node stopped.";

    /// A loopback listener that accepts every connection and holds it open, silently, so
    /// the worker's rnsd join has something to connect to.
    fn silent_relay() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        });
        port
    }

    /// The worker with a stub `sbx` at the minimum version first on its PATH, so it gets
    /// past the startup sbx check that every worker runs.
    fn stub_sbx_worker(sandbox: &Sandbox) -> Command {
        use std::os::unix::fs::PermissionsExt;

        let bin = sandbox.root.join("stub-sbx");
        fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("sbx");
        fs::write(&stub, "#!/bin/sh\necho 'sbx version v0.45.0 abc1234'\n").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let inherited = env::var_os("PATH").unwrap_or_default();
        let path =
            env::join_paths(std::iter::once(bin).chain(env::split_paths(&inherited))).unwrap();
        let mut command = sandbox.worker(&[]);
        command.env("PATH", path);
        command
    }

    /// A worker that has printed its up line, so it got past every startup check.
    struct Running {
        child: Child,
        received: mpsc::Receiver<String>,
        reader: thread::JoinHandle<()>,
        seen: Vec<String>,
    }

    impl Running {
        fn spawn(command: &mut Command) -> Self {
            let mut child = command.spawn().unwrap();
            let (lines, received) = mpsc::channel();
            let stderr = BufReader::new(child.stderr.take().unwrap());
            let reader = thread::spawn(move || {
                for line in stderr.lines().map_while(Result::ok) {
                    let _ = lines.send(line);
                }
            });
            let mut seen = Vec::new();
            let deadline = Instant::now() + UP_TIMEOUT;
            while !seen.iter().any(|line: &String| line.starts_with(UP_LINE)) {
                let left = deadline.saturating_duration_since(Instant::now());
                match received.recv_timeout(left) {
                    Ok(line) => seen.push(line),
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("no up line within {UP_TIMEOUT:?}: {seen:#?}");
                    }
                }
            }
            Self {
                child,
                received,
                reader,
                seen,
            }
        }

        /// Sends `signal` and waits for the exit; returns the status, every stderr line
        /// and stdout.
        fn stop(mut self, signal: libc::c_int) -> (ExitStatus, Vec<String>, String) {
            let pid = libc::pid_t::try_from(self.child.id()).unwrap();
            // SAFETY: kill takes a pid and a signal number and touches no memory.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            let deadline = Instant::now() + EXIT_TIMEOUT;
            let status = loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!(
                        "the worker outlived {EXIT_TIMEOUT:?} after the signal: {:#?}",
                        self.seen
                    );
                }
                thread::sleep(Duration::from_millis(50));
            };
            self.reader.join().unwrap();
            self.seen.extend(self.received.try_iter());
            let mut stdout = String::new();
            self.child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut stdout)
                .unwrap();
            (status, self.seen, stdout)
        }
    }

    #[test]
    fn sigterm_stops_the_worker_cleanly() {
        signal_stops_the_worker_cleanly("sigterm", libc::SIGTERM);
    }

    #[test]
    fn sigint_stops_the_worker_cleanly() {
        signal_stops_the_worker_cleanly("sigint", libc::SIGINT);
    }

    fn signal_stops_the_worker_cleanly(label: &str, signal: libc::c_int) {
        let sandbox = Sandbox::new(label);
        sandbox.write_config(silent_relay(), ENABLED);
        let running = Running::spawn(&mut stub_sbx_worker(&sandbox));

        let (status, seen, stdout) = running.stop(signal);
        let stderr = seen.join("\n");

        assert_eq!(status.code(), Some(0), "{stderr}");
        assert!(seen.iter().any(|line| line == STOPPED_LINE), "{stderr}");
        assert!(!stderr.contains('\x1b'), "{stderr:?}");
        assert!(
            !stderr.contains("(Y/n)") && !stderr.contains("(y/N)"),
            "{stderr}"
        );
        assert!(stdout.is_empty(), "{stdout}");
        assert!(sandbox.identity_minted());
    }

    #[test]
    fn a_sandboxed_profile_starts_with_the_real_sbx() {
        let Some(sbx) = SbxEnv::detect("real-sbx") else {
            return;
        };
        let sandbox = Sandbox::new("real-sbx");
        sandbox.write_config(
            silent_relay(),
            "{enabled: true, profiles: [{name: open, macro: [hi]}]}",
        );

        let running = Running::spawn(sbx.apply(&mut sandbox.worker(&[])));

        let (status, seen, _) = running.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
    }

    #[test]
    fn a_sandboxed_profile_with_sbx_at_the_minimum_version_starts() {
        let sandbox = Sandbox::new("min-sbx");
        sandbox.write_config(
            silent_relay(),
            "{enabled: true, profiles: [{name: boxed, macro: [hi]}]}",
        );

        let running = Running::spawn(&mut stub_sbx_worker(&sandbox));

        let (status, seen, _) = running.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
    }

    #[test]
    fn a_second_worker_on_the_cache_dir_refuses_until_the_first_exits() {
        let sandbox = Sandbox::new("lock");
        sandbox.write_config(silent_relay(), ENABLED);
        let first = Running::spawn(&mut stub_sbx_worker(&sandbox));

        let (output, stderr) = refused(&mut stub_sbx_worker(&sandbox));

        let lock = sandbox
            .dirs()
            .cache
            .join("mesh")
            .join("work")
            .join("worker.lock");
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(!stderr.contains(UP_LINE), "{stderr}");
        assert!(
            stderr.contains("if another worker is running on this cache dir, stop it first"),
            "{stderr}"
        );
        assert!(stderr.contains(&lock.display().to_string()), "{stderr}");
        let (status, seen, _) = first.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");

        let again = Running::spawn(&mut stub_sbx_worker(&sandbox));
        let (status, seen, _) = again.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
    }

    #[test]
    fn a_killed_worker_leaves_the_lock_free_for_the_next() {
        let sandbox = Sandbox::new("lock-kill");
        sandbox.write_config(silent_relay(), ENABLED);
        let mut first = Running::spawn(&mut stub_sbx_worker(&sandbox));

        first.child.kill().unwrap();
        first.child.wait().unwrap();

        let again = Running::spawn(&mut stub_sbx_worker(&sandbox));
        let (status, seen, _) = again.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
    }

    /// The working directory of the live process `pid`.
    fn cwd_of(pid: u32) -> PathBuf {
        if cfg!(target_os = "linux") {
            return fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
        }
        let output = Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&output.stdout);
        let path = listed
            .lines()
            .find_map(|line| line.strip_prefix('n'))
            .unwrap_or_else(|| panic!("lsof named no cwd: {listed:?}"));
        PathBuf::from(path)
    }

    #[test]
    fn the_running_worker_works_in_its_work_root() {
        let sandbox = Sandbox::new("cwd");
        sandbox.write_config(silent_relay(), ENABLED);
        let running = Running::spawn(&mut stub_sbx_worker(&sandbox));

        let cwd = cwd_of(running.child.id());

        let (status, seen, _) = running.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
        let work_root = sandbox.dirs().cache.join("mesh").join("work");
        assert_eq!(
            fs::canonicalize(&cwd).unwrap(),
            fs::canonicalize(&work_root).unwrap()
        );
    }

    #[test]
    fn a_missing_configured_work_root_is_created_owner_only_and_worked_in() {
        use std::os::unix::fs::PermissionsExt;

        let sandbox = Sandbox::new("cwd-configured");
        let work_root = sandbox.root.join("srv").join("jobs");
        assert!(!work_root.exists());
        sandbox.write_config(
            silent_relay(),
            &format!("{{enabled: true, work_root: '{}'}}", work_root.display()),
        );
        let running = Running::spawn(&mut stub_sbx_worker(&sandbox));

        let cwd = cwd_of(running.child.id());

        let (status, seen, _) = running.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
        assert_eq!(
            fs::canonicalize(&cwd).unwrap(),
            fs::canonicalize(&work_root).unwrap()
        );
        let mode = fs::metadata(&work_root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "work_root mode {mode:o}");
    }

    #[test]
    fn relative_dirs_from_env_resolve_against_the_launch_dir_not_the_work_root() {
        let sandbox = Sandbox::new("cwd-relative");
        sandbox.write_config(silent_relay(), ENABLED);
        let running = Running::spawn(
            stub_sbx_worker(&sandbox)
                .env("COYOTE_CONFIG_DIR", "../config")
                .env("COYOTE_CACHE_DIR", "../tmp/coyote"),
        );

        let cwd = cwd_of(running.child.id());

        let (status, seen, _) = running.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
        let work_root = sandbox.dirs().cache.join("mesh").join("work");
        assert_eq!(
            fs::canonicalize(&cwd).unwrap(),
            fs::canonicalize(&work_root).unwrap()
        );
        assert!(sandbox.identity_minted(), "{seen:#?}");
        let below_work_root = work_root.parent().unwrap();
        for stray in ["config", "tmp"] {
            assert!(!below_work_root.join(stray).exists(), "{stray}");
        }
    }

    #[test]
    fn sigint_leaves_the_lock_free_for_the_next_worker() {
        let sandbox = Sandbox::new("lock-sigint");
        sandbox.write_config(silent_relay(), ENABLED);
        let first = Running::spawn(&mut stub_sbx_worker(&sandbox));
        let (status, seen, _) = first.stop(libc::SIGINT);
        assert_eq!(status.code(), Some(0), "{seen:#?}");

        let again = Running::spawn(&mut stub_sbx_worker(&sandbox));
        let (status, seen, _) = again.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{seen:#?}");
    }

    #[test]
    fn a_signal_during_startup_stops_the_worker_without_hanging() {
        // Startup takes a fraction of a second, so the delays land in its different
        // phases: config load, the checks, the node start.
        for (label, signal) in [("early-term", libc::SIGTERM), ("early-int", libc::SIGINT)] {
            for delay_ms in [10, 40, 80, 120] {
                let label = format!("{label}-{delay_ms}");
                let label = label.as_str();
                let sandbox = Sandbox::new(label);
                sandbox.write_config(silent_relay(), ENABLED);
                let mut command = stub_sbx_worker(&sandbox);
                // A launcher that runs the tests as a background job ignores SIGINT, and the
                // child inherits that until the worker installs its own handler, so a signal
                // landing before then would be lost rather than end the process.
                // SAFETY: the closure runs between fork and exec and only calls signal(2),
                // which is async-signal-safe.
                unsafe {
                    command.pre_exec(|| {
                        if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let mut child = command.spawn().unwrap();
                thread::sleep(Duration::from_millis(delay_ms));

                let pid = libc::pid_t::try_from(child.id()).unwrap();
                // SAFETY: kill takes a pid and a signal number and touches no memory.
                assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
                let deadline = Instant::now() + UP_TIMEOUT + EXIT_TIMEOUT;
                while child.try_wait().unwrap().is_none() {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let output = child.wait_with_output().unwrap();
                        panic!(
                            "{label}: the worker hung after a startup signal: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                let output = child.wait_with_output().unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(output.stdout.is_empty(), "{label}: {stderr}");
                assert!(!stderr.contains("panicked"), "{label}: {stderr}");
            }
        }
    }
}
