//! Black-box coverage of `coyote --worker`: the flag refuses every other mode with a
//! usage error before anything starts, and on unix a running worker leaves on SIGTERM
//! or SIGINT, saying so, with exit code 0.
//!
//! The worker joins a `mesh.rnsd.port` loopback listener this test owns, accepted and
//! held silent, so nothing leaves the machine. Every wait is bounded.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

#[cfg(unix)]
use support::bin::DryRunConfig;
use support::bin::{Dirs, coyote_command};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "coyote-worker-{label}-{}-{unique}",
            process::id()
        ));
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

    #[cfg(unix)]
    fn write_config(&self, rnsd_port: u16) {
        let dirs = self.dirs();
        let vault_pass = dirs.config.join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        DryRunConfig::default()
            .vault_password_file(&vault_pass)
            .setting("function_calling_support: true")
            .append(&format!(
                "mesh:\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {rnsd_port}}}\n"
            ))
            .write(&dirs.config);
    }

    fn identity_minted(&self) -> bool {
        self.dirs().config.join("mesh").join("identity.key").exists()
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
        assert!(entry.contains("Example: `coyote --worker`"), "{flag}: {entry}");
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

#[cfg(unix)]
mod signals {
    use super::*;

    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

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
        sandbox.write_config(silent_relay());
        let mut child = sandbox.worker(&[]).spawn().unwrap();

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

        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // SAFETY: kill takes a pid and a signal number and touches no memory.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let deadline = Instant::now() + EXIT_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the worker outlived {EXIT_TIMEOUT:?} after the signal: {seen:#?}");
            }
            thread::sleep(Duration::from_millis(50));
        };
        reader.join().unwrap();
        seen.extend(received.try_iter());
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        let stderr = seen.join("\n");

        assert_eq!(status.code(), Some(0), "{stderr}");
        assert!(seen.iter().any(|line| line == STOPPED_LINE), "{stderr}");
        assert!(!stderr.contains('\x1b'), "{stderr:?}");
        assert!(!stderr.contains("(Y/n)") && !stderr.contains("(y/N)"), "{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(sandbox.identity_minted());
    }
}
