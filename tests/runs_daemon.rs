//! The hidden `--runs-daemon` process run as a black box in a throwaway
//! cache dir, plus the source pin that keeps the engine crates inside
//! `src/runs/engine/`.

mod common;

use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use common::runs::{RunsSandbox, TestRunsDaemon, daemon_info_pid};
use common::source_scan::{read, repo_root};
use serde_json::Value;

const ENGINE_CRATES: [&str; 2] = ["pueue", "pueue_lib"];

#[test]
fn the_daemon_writes_its_files_keeps_running_and_stops_when_terminated() {
    let mut daemon = TestRunsDaemon::start();
    let runs_dir = daemon.sandbox().runs_dir();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&runs_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "runs dir mode {mode:o}");
    }
    assert!(runs_dir.join("pueue.yml").is_file());
    let info: Value =
        serde_json::from_str(&fs::read_to_string(runs_dir.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(info["pid"], daemon.pid());
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    let pid_file = runs_dir.join("daemon.pid");
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap(),
        daemon.pid().to_string()
    );

    thread::sleep(Duration::from_millis(500));
    assert!(
        daemon.is_running(),
        "the runs daemon exited on its own; its log:\n{}",
        daemon.log()
    );

    #[cfg(unix)]
    {
        let socket = common::runs::saved_socket_path(&runs_dir).unwrap();
        assert_eq!(socket, runs_dir.join("daemon.sock"));
        assert!(socket.exists());

        let status = daemon.terminate();

        assert!(status.success(), "SIGTERM exit: {status}");
        assert!(!socket.exists(), "the socket outlived the daemon");
        assert!(!pid_file.exists(), "the pid file outlived the daemon");
    }
    #[cfg(not(unix))]
    daemon.terminate();
}

#[cfg(unix)]
#[test]
fn a_cache_dir_too_long_for_a_socket_listens_on_the_temp_fallback() {
    let sandbox = RunsSandbox::new(&"long-cache-dir-".repeat(6));
    let runs_dir = sandbox.runs_dir();
    let natural = runs_dir.join("daemon.sock");
    assert!(natural.as_os_str().len() > 100, "{}", natural.display());
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let hash = sha256_hex(&runs_dir.to_string_lossy());
    let fallback = std::env::temp_dir().join(format!("coyote-runs-{uid}-{}.sock", &hash[..8]));

    let daemon = TestRunsDaemon::start_in(sandbox);

    assert!(fallback.exists(), "no socket at {}", fallback.display());
    assert!(!natural.exists());
    drop(daemon);
    assert!(
        !fallback.exists(),
        "the fallback socket outlived the daemon"
    );
}

#[cfg(unix)]
fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

#[cfg(unix)]
#[test]
fn dropping_the_handle_stops_the_daemon_and_lets_it_clean_up() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.shared_sandbox();
    let runs_dir = sandbox.runs_dir();
    let pid = daemon.pid();
    let socket = common::runs::saved_socket_path(&runs_dir).unwrap();
    assert_eq!(daemon_info_pid(&runs_dir), Some(pid));

    drop(daemon);

    // The handle leaves the socket to a daemon that stopped on SIGTERM, so
    // its absence shows the daemon shut down on its own terms.
    assert!(!socket.exists(), "the socket outlived the daemon");
    assert!(
        !runs_dir.join("daemon.pid").exists(),
        "the pid file outlived the daemon"
    );
    // SAFETY: kill with signal 0 only checks that the pid exists.
    let alive = unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) } == 0;
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert!(!alive, "pid {pid} is still alive after the drop");
    assert_eq!(errno, Some(libc::ESRCH));
}

#[test]
fn a_second_daemon_on_the_same_cache_dir_refuses_and_leaves_the_first_alone() {
    let mut first = TestRunsDaemon::start();
    let runs_dir = first.sandbox().runs_dir();

    let (status, stderr) = run_refused_daemon(first.sandbox());

    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("already serving"), "{stderr}");
    assert_eq!(daemon_info_pid(&runs_dir), Some(first.pid()));
    assert!(first.is_running(), "its log:\n{}", first.log());
}

#[test]
fn a_daemon_lock_held_elsewhere_refuses_a_new_daemon_before_it_writes() {
    let sandbox = RunsSandbox::new("cache");
    let runs_dir = sandbox.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let lock = fs::File::create(runs_dir.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();

    let (status, stderr) = run_refused_daemon(&sandbox);

    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("already serving"), "{stderr}");
    assert!(!runs_dir.join("daemon.json").exists());
    assert!(!runs_dir.join("pueue.yml").exists());
}

/// Runs a `--runs-daemon` expected to exit at once and returns its exit
/// status and stderr.
fn run_refused_daemon(sandbox: &RunsSandbox) -> (std::process::ExitStatus, String) {
    let mut child = KillOnDrop(
        sandbox
            .command()
            .arg("--runs-daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut status = None;
    wait_until("the refused daemon to exit", || {
        status = child.0.try_wait().unwrap();
        status.is_some()
    });
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.0.stderr.take().unwrap(), &mut stderr).unwrap();
    (status.unwrap(), stderr)
}

#[cfg(unix)]
#[test]
fn the_daemon_tightens_a_runs_dir_left_world_readable() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = RunsSandbox::new("cache");
    let runs_dir = sandbox.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let _daemon = TestRunsDaemon::start_in(sandbox);

    let mode = fs::metadata(&runs_dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "runs dir mode {mode:o}");
}

#[test]
fn help_does_not_list_the_runs_daemon_flag() {
    let sandbox = RunsSandbox::new("cache");

    let output = sandbox.command().arg("--help").output().unwrap();

    let help = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{help}");
    assert!(help.contains("--tail-logs"), "{help}");
    assert!(!help.contains("runs-daemon"), "{help}");
}

/// A raw `coyote` child killed (and reaped) on drop, so a failed assert
/// never leaks a daemon.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + common::runs::START_TIMEOUT;
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn a_daemon_killed_hard_leaves_a_cache_dir_the_next_daemon_serves_from() {
    let sandbox = RunsSandbox::new("cache");
    let runs_dir = sandbox.runs_dir();
    let mut first = KillOnDrop(
        sandbox
            .command()
            .arg("--runs-daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("the first daemon's socket", || {
        common::runs::saved_socket_path(&runs_dir).is_some_and(|s| s.exists())
    });
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let stale_socket = common::runs::saved_socket_path(&runs_dir).unwrap();
    assert!(
        stale_socket.exists(),
        "SIGKILL should leave the socket behind"
    );
    drop(first);

    let mut daemon = TestRunsDaemon::start_in(sandbox);

    let pid = daemon.pid();
    assert_eq!(daemon_info_pid(&runs_dir), Some(pid));
    assert_eq!(
        fs::read_to_string(runs_dir.join("daemon.pid")).unwrap(),
        pid.to_string()
    );
    assert_eq!(
        common::runs::saved_socket_path(&runs_dir).as_ref(),
        Some(&stale_socket)
    );
    thread::sleep(Duration::from_millis(300));
    assert!(daemon.is_running(), "its log:\n{}", daemon.log());
    assert!(daemon.terminate().success());
    assert!(!stale_socket.exists());
    assert!(!runs_dir.join("daemon.pid").exists());
}

#[test]
fn a_daemon_stopped_cleanly_lets_the_next_daemon_serve_from_the_same_cache_dir() {
    let mut first = TestRunsDaemon::start();
    let sandbox = first.shared_sandbox();
    let runs_dir = sandbox.runs_dir();
    let first_pid = first.pid();
    assert!(
        runs_dir.join("daemon.log").is_file(),
        "the daemon writes no runs/daemon.log"
    );
    first.terminate();
    drop(first);
    let sandbox = std::sync::Arc::try_unwrap(sandbox)
        .unwrap_or_else(|_| panic!("the sandbox is still shared"));

    let mut second = TestRunsDaemon::start_in(sandbox);

    let pid = second.pid();
    assert_ne!(pid, first_pid);
    assert_eq!(daemon_info_pid(&runs_dir), Some(pid));
    let info: Value =
        serde_json::from_str(&fs::read_to_string(runs_dir.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    assert!(runs_dir.join("pueue.yml").is_file());
    thread::sleep(Duration::from_millis(300));
    assert!(second.is_running(), "its log:\n{}", second.log());
    assert!(second.terminate().success());
    assert!(!runs_dir.join("daemon.pid").exists());
    #[cfg(unix)]
    assert!(!common::runs::saved_socket_path(&runs_dir).unwrap().exists());
}

#[test]
fn the_runs_daemon_flag_after_another_argument_does_not_start_a_daemon() {
    let sandbox = RunsSandbox::new("cache");
    let mut child = KillOnDrop(
        sandbox
            .command()
            .args(["--info", "--runs-daemon"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );

    let mut status = None;
    wait_until("the misplaced-flag invocation to exit", || {
        status = child.0.try_wait().unwrap();
        status.is_some()
    });

    assert!(
        !status.unwrap().success(),
        "a misplaced --runs-daemon is an error"
    );
    assert!(!sandbox.runs_dir().join("daemon.json").exists());
    assert!(!sandbox.runs_dir().join("daemon.pid").exists());
}

/// True when `line` names an engine crate as a path root or in a `use` or
/// `extern crate`. What follows `//` is a comment and is not read, and a
/// file name such as `pueue.yml` is not a reference.
fn names_an_engine_crate(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or_default();
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut previous = "";
    let mut rest = code;
    while let Some(start) = rest.find(is_ident) {
        let tail = &rest[start..];
        let end = tail.find(|c: char| !is_ident(c)).unwrap_or(tail.len());
        let (word, after) = tail.split_at(end);
        if ENGINE_CRATES.contains(&word)
            && (after.trim_start().starts_with("::") || matches!(previous, "use" | "crate"))
        {
            return true;
        }
        previous = word;
        rest = after;
    }
    false
}

fn rust_sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_engine_crate_detector_reads_references_and_skips_names() {
    for line in [
        "use pueue_lib::Settings;",
        "use pueue_lib;",
        "extern crate pueue;",
        "    pueue::daemon::run(Some(file), None, false)",
        "let x = ::pueue::tracing::install_tracing(0);",
        "use {pueue_lib :: Client};",
    ] {
        assert!(names_an_engine_crate(line), "{line}");
    }
    for line in [
        "self.dir.join(\"pueue.yml\")",
        "let pueue_dir = paths.engine_dir();",
        "/// see pueue_lib::Client",
        "let x = 1; // pueue::daemon::run",
    ] {
        assert!(!names_an_engine_crate(line), "{line}");
    }
}

#[test]
fn only_the_runs_engine_names_the_engine_crates() {
    let src = repo_root().join("src");
    let engine = src.join("runs").join("engine");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);

    let mut outside = Vec::new();
    let mut inside = 0;
    for file in files {
        let source = read(&file);
        let hits: Vec<_> = source
            .lines()
            .enumerate()
            .filter(|(_, line)| names_an_engine_crate(line))
            .collect();
        if file.starts_with(&engine) {
            inside += hits.len();
            continue;
        }
        for (index, line) in hits {
            outside.push(format!("{}:{}: {}", file.display(), index + 1, line.trim()));
        }
    }

    assert!(
        outside.is_empty(),
        "only src/runs/engine/ may name pueue or pueue_lib:\n{}",
        outside.join("\n")
    );
    assert!(
        inside > 0,
        "the scan found no reference inside src/runs/engine/"
    );
}
