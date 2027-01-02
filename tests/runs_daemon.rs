//! The hidden `--runs-daemon` process run as a black box in a throwaway
//! cache dir, the daemon autostart behind `--list-run-groups`, plus the
//! source pin that keeps the engine crates inside `src/runs/engine/`.

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;
use std::thread;
use std::time::Duration;

use common::runs::{AutostartSandbox, RunsSandbox, TestRunsDaemon, daemon_info_pid, pid_alive};
use common::source_scan::{read, repo_root};
use serde_json::Value;

const ENGINE_CRATES: [&str; 2] = ["pueue", "pueue_lib"];
const LIST_RUN_GROUPS: &str = "--list-run-groups";
const DEFAULT_GROUP_TABLE: &str = "\
GROUP    STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
default  running  1         0        0       0
";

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
    let fallback_dir = std::env::temp_dir().join(format!("coyote-runs-{uid}"));
    let fallback = fallback_dir.join(format!("{}.sock", &hash[..8]));

    let daemon = TestRunsDaemon::start_in(sandbox);

    assert!(fallback.exists(), "no socket at {}", fallback.display());
    assert!(!natural.exists());
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = fs::symlink_metadata(&fallback_dir).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), uid);
        let mode = metadata.permissions().mode();
        assert_eq!(mode & 0o7777, 0o700, "fallback dir mode {mode:o}");
    }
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

    // A daemon that stops on SIGTERM removes its own socket, so the socket's
    // absence shows it shut down on its own terms.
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
    #[cfg(unix)]
    {
        let status = second.terminate();

        assert!(status.success(), "SIGTERM exit: {status}");
        assert!(!runs_dir.join("daemon.pid").exists());
        assert!(!common::runs::saved_socket_path(&runs_dir).unwrap().exists());
    }
    #[cfg(not(unix))]
    second.terminate();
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

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        text(&output.stdout),
        text(&output.stderr)
    )
}

/// The pids of the `Started the runs daemon (pid N)` lines in `output`'s
/// stderr.
fn started_pids(output: &Output) -> Vec<u32> {
    text(&output.stderr)
        .lines()
        .filter_map(|line| {
            line.strip_prefix("Started the runs daemon (pid ")?
                .strip_suffix(')')?
                .parse()
                .ok()
        })
        .collect()
}

fn daemon_info_version(runs_dir: &Path) -> String {
    let info: Value =
        serde_json::from_str(&fs::read_to_string(runs_dir.join("daemon.json")).unwrap()).unwrap();
    info["version"].as_str().unwrap().to_string()
}

#[test]
fn the_first_group_listing_starts_the_daemon_and_the_second_reuses_it() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();

    let first = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(first.status.success(), "{}", describe(&first));
    let pid = daemon_info_pid(&runs_dir).unwrap();
    assert_eq!(started_pids(&first), vec![pid], "{}", describe(&first));
    assert_eq!(
        text(&first.stderr).lines().count(),
        1,
        "{}",
        describe(&first)
    );
    assert_eq!(text(&first.stdout), DEFAULT_GROUP_TABLE);

    let second = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(second.status.success(), "{}", describe(&second));
    assert!(second.stderr.is_empty(), "{}", describe(&second));
    assert_eq!(text(&second.stdout), DEFAULT_GROUP_TABLE);
    assert_eq!(daemon_info_pid(&runs_dir), Some(pid));
    assert!(pid_alive(pid));
}

#[test]
fn eight_concurrent_group_listings_start_one_daemon() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();

    let outputs = sandbox.run_concurrently(8, &[LIST_RUN_GROUPS]);

    for output in &outputs {
        assert!(output.status.success(), "{}", describe(output));
        assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    }
    let started: Vec<u32> = outputs.iter().flat_map(started_pids).collect();
    let pid = daemon_info_pid(&runs_dir).unwrap();
    assert_eq!(started, vec![pid]);
}

#[test]
fn the_group_listing_as_json_is_the_pinned_object() {
    let sandbox = AutostartSandbox::new("cache");

    let output = sandbox.run(&[LIST_RUN_GROUPS, "--json"]);

    assert!(output.status.success(), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!({"groups": [{"name": "default", "status": "running", "parallel": 1, "running": 0, "queued": 0, "finished": 0}]})
    );
}

#[test]
fn an_idle_daemon_from_another_version_is_replaced_silently() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    sandbox.watch(old_pid);
    let info_path = runs_dir.join("daemon.json");
    let info = fs::read_to_string(&info_path).unwrap().replace(
        &format!("\"{}\"", env!("CARGO_PKG_VERSION")),
        "\"0.0.1-older\"",
    );
    fs::write(&info_path, info).unwrap();
    assert_eq!(daemon_info_version(&runs_dir), "0.0.1-older");

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    assert!(output.stderr.is_empty(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, old_pid);
    assert_eq!(daemon_info_version(&runs_dir), env!("CARGO_PKG_VERSION"));
    assert!(!pid_alive(old_pid), "the old daemon {old_pid} is still up");
    assert!(pid_alive(new_pid));
}

#[cfg(unix)]
#[test]
fn a_daemon_killed_hard_does_not_stop_the_next_autostart() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    sandbox.watch(old_pid);
    // SAFETY: kill takes no pointers; the pid is the daemon this test started.
    unsafe { libc::kill(libc::pid_t::try_from(old_pid).unwrap(), libc::SIGKILL) };
    wait_until("the killed daemon to go", || !pid_alive(old_pid));
    let stale_socket = common::runs::saved_socket_path(&runs_dir).unwrap();
    assert!(
        stale_socket.exists(),
        "SIGKILL should leave the socket behind"
    );
    assert_eq!(
        fs::read_to_string(runs_dir.join("daemon.pid")).unwrap(),
        old_pid.to_string()
    );

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, old_pid);
    assert_eq!(
        started_pids(&output),
        vec![new_pid],
        "{}",
        describe(&output)
    );
    assert_eq!(
        fs::read_to_string(runs_dir.join("daemon.pid")).unwrap(),
        new_pid.to_string()
    );
}

#[test]
fn a_record_naming_a_dead_pid_with_the_current_version_is_replaced_by_autostart() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    sandbox.watch(old_pid);
    common::runs::stop_pid(old_pid);
    wait_until("the stopped daemon to go", || !pid_alive(old_pid));
    let info_path = runs_dir.join("daemon.json");
    fs::write(
        &info_path,
        format!(
            "{{\"pid\": {old_pid}, \"version\": \"{}\"}}",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, old_pid);
    assert_eq!(
        started_pids(&output),
        vec![new_pid],
        "{}",
        describe(&output)
    );
    assert!(pid_alive(new_pid));
}

#[test]
fn an_idle_outdated_daemon_is_replaced_silently_under_json_too() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS, "--json"]);
    assert!(first.status.success(), "{}", describe(&first));
    assert_eq!(started_pids(&first).len(), 1, "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    sandbox.watch(old_pid);
    let info_path = runs_dir.join("daemon.json");
    fs::write(
        &info_path,
        format!("{{\"pid\": {old_pid}, \"version\": \"0.0.1-older\"}}"),
    )
    .unwrap();

    let output = sandbox.run(&[LIST_RUN_GROUPS, "--json"]);

    assert!(output.status.success(), "{}", describe(&output));
    assert!(output.stderr.is_empty(), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["groups"][0]["name"], "default");
    assert_ne!(daemon_info_pid(&runs_dir).unwrap(), old_pid);
    assert_eq!(daemon_info_version(&runs_dir), env!("CARGO_PKG_VERSION"));
    assert!(!pid_alive(old_pid), "the old daemon {old_pid} is still up");
}

#[test]
fn help_lists_the_group_listing_flag() {
    let sandbox = RunsSandbox::new("cache");

    let output = sandbox.command().arg("--help").output().unwrap();

    let help = text(&output.stdout);
    assert!(output.status.success(), "{help}");
    assert!(help.contains("--list-run-groups"), "{help}");
}

#[cfg(unix)]
#[test]
fn a_daemon_record_naming_a_live_stranger_with_another_version_is_replaced() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    // SAFETY: kill takes no pointers; the pid is the daemon this test started.
    unsafe { libc::kill(libc::pid_t::try_from(old_pid).unwrap(), libc::SIGKILL) };
    wait_until("the killed daemon to go", || !pid_alive(old_pid));
    // A live process that is no daemon stands in for a reused pid.
    let stranger = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap(),
    );
    fs::write(
        runs_dir.join("daemon.json"),
        format!(
            "{{\"pid\": {}, \"version\": \"0.0.1-older\"}}",
            stranger.0.id()
        ),
    )
    .unwrap();

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, stranger.0.id());
    assert_eq!(
        started_pids(&output),
        vec![new_pid],
        "{}",
        describe(&output)
    );
    assert_eq!(daemon_info_version(&runs_dir), env!("CARGO_PKG_VERSION"));
    assert!(pid_alive(stranger.0.id()), "the stranger was signalled");
}

#[test]
fn eight_concurrent_listings_replace_an_idle_outdated_daemon_once() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    let old_pid = daemon_info_pid(&runs_dir).unwrap();
    sandbox.watch(old_pid);
    let info_path = runs_dir.join("daemon.json");
    let info = fs::read_to_string(&info_path).unwrap().replace(
        &format!("\"{}\"", env!("CARGO_PKG_VERSION")),
        "\"0.0.1-older\"",
    );
    fs::write(&info_path, info).unwrap();

    let outputs = sandbox.run_concurrently(8, &[LIST_RUN_GROUPS]);

    for output in &outputs {
        assert!(output.status.success(), "{}", describe(output));
        assert!(output.stderr.is_empty(), "{}", describe(output));
        assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    }
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, old_pid);
    assert_eq!(daemon_info_version(&runs_dir), env!("CARGO_PKG_VERSION"));
    assert!(!pid_alive(old_pid), "the old daemon {old_pid} is still up");
    assert!(pid_alive(new_pid));
}

#[cfg(unix)]
#[test]
fn an_unwritable_cache_dir_fails_with_exit_1_and_a_diagnostic_on_stderr() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = AutostartSandbox::new("locked/cache");
    let locked = sandbox
        .sandbox()
        .cache_dir()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = Restore(locked);

    for args in [&[LIST_RUN_GROUPS][..], &[LIST_RUN_GROUPS, "--json"][..]] {
        let output = sandbox.run(args);

        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        assert!(output.stdout.is_empty(), "{}", describe(&output));
        assert!(
            text(&output.stderr).starts_with("error: "),
            "{}",
            describe(&output)
        );
    }
    assert!(!sandbox.sandbox().runs_dir().exists());
}

#[test]
fn a_daemon_that_cannot_start_fails_the_listing_within_a_bound() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let lock = fs::File::create(runs_dir.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();

    let started = std::time::Instant::now();
    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("daemon.log"),
        "{}",
        describe(&output)
    );
    assert!(started_pids(&output).is_empty(), "{}", describe(&output));
}

#[test]
fn a_daemon_that_exits_before_serving_is_started_again() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let lock = fs::File::create(runs_dir.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();
    let mut listing = KillOnDrop(
        sandbox
            .sandbox()
            .command()
            .arg(LIST_RUN_GROUPS)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );

    wait_until("the first daemon to refuse the held lock", || {
        fs::read_to_string(runs_dir.join("daemon.log"))
            .is_ok_and(|log| log.contains("already serving"))
    });
    drop(lock);
    let output = common::runs::output_within(&mut listing.0, common::runs::START_TIMEOUT);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    let pid = daemon_info_pid(&runs_dir).unwrap();
    assert_eq!(started_pids(&output), vec![pid], "{}", describe(&output));
    assert_eq!(
        text(&output.stderr).lines().count(),
        1,
        "{}",
        describe(&output)
    );
    assert!(pid_alive(pid));
}

#[cfg(unix)]
#[test]
fn a_client_that_never_exits_is_killed_and_its_output_reported() {
    let mut child = std::process::Command::new("sh")
        .args(["-c", "echo partial; exec sleep 30"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let message = panic_text(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || {
            common::runs::output_within_grace(
                &mut child,
                Duration::from_secs(1),
                Duration::from_secs(5),
            );
        },
    )));
    assert!(message.contains("did not exit within 1s"), "{message}");
    assert!(message.contains("stdout: partial\n"), "{message}");
    assert!(
        child.try_wait().unwrap().is_some(),
        "the client was not reaped"
    );
}

#[cfg(unix)]
#[test]
fn a_client_whose_descendant_holds_its_pipes_fails_instead_of_hanging() {
    let sandbox = RunsSandbox::new("cache");
    let pid_file = sandbox.config_dir().join("sleeper.pid");
    let mut child = std::process::Command::new("sh")
        .args(["-c", "sleep 30 & echo $! > \"$1\"", "sh"])
        .arg(&pid_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        common::runs::output_within_grace(
            &mut child,
            common::runs::START_TIMEOUT,
            Duration::from_millis(200),
        );
    }));
    let sleeper = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    common::runs::stop_pid(sleeper);
    let message = panic_text(outcome);
    assert!(
        message.contains("stdout or stderr was still open 200ms later"),
        "{message}"
    );
}

#[cfg(unix)]
fn panic_text(outcome: std::thread::Result<()>) -> String {
    let payload = outcome.expect_err("the bounded read did not fail");
    *payload.downcast::<String>().unwrap()
}

#[cfg(windows)]
#[test]
fn a_saved_port_taken_while_the_daemon_was_down_is_replaced() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));
    common::runs::stop_pid(daemon_info_pid(&runs_dir).unwrap());
    let old_port = saved_port(&runs_dir);
    let _occupant = PortOccupant::bind(old_port);

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
    assert_ne!(saved_port(&runs_dir), old_port);
}

/// Holds a port and closes every connection it accepts at once. A listener
/// that never accepts would still complete the TCP handshake, and a client
/// probing it would wait out its whole TLS timeout instead of failing fast.
#[cfg(windows)]
struct PortOccupant {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl PortOccupant {
    fn bind(port: u16) -> Self {
        use std::sync::atomic::Ordering;

        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => drop(stream),
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

#[cfg(windows)]
impl Drop for PortOccupant {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn an_idle_daemon_whose_record_is_missing_or_unreadable_is_replaced_and_the_record_rewritten() {
    let mut sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();
    let first = sandbox.run(&[LIST_RUN_GROUPS]);
    assert!(first.status.success(), "{}", describe(&first));

    for record in [None, Some("garbage{")] {
        let old_pid = daemon_info_pid(&runs_dir).unwrap();
        sandbox.watch(old_pid);
        let info_path = runs_dir.join("daemon.json");
        match record {
            None => fs::remove_file(&info_path).unwrap(),
            Some(body) => fs::write(&info_path, body).unwrap(),
        }

        let output = sandbox.run(&[LIST_RUN_GROUPS]);

        assert!(output.status.success(), "{}", describe(&output));
        assert!(output.stderr.is_empty(), "{}", describe(&output));
        assert_eq!(text(&output.stdout), DEFAULT_GROUP_TABLE);
        let new_pid = daemon_info_pid(&runs_dir).unwrap();
        assert_ne!(new_pid, old_pid);
        assert_eq!(daemon_info_version(&runs_dir), env!("CARGO_PKG_VERSION"));
        assert!(!pid_alive(old_pid), "the old daemon {old_pid} is still up");
        assert!(pid_alive(new_pid));
    }
}

#[cfg(unix)]
#[test]
fn the_autostarted_daemon_runs_in_its_own_process_group_and_logs_to_its_own_file() {
    let sandbox = AutostartSandbox::new("cache");
    let runs_dir = sandbox.sandbox().runs_dir();

    let output = sandbox.run(&[LIST_RUN_GROUPS]);

    assert!(output.status.success(), "{}", describe(&output));
    let pid = daemon_info_pid(&runs_dir).unwrap();
    // SAFETY: getpgid takes no pointers; the pid is the daemon this test started.
    let pgid = unsafe { libc::getpgid(libc::pid_t::try_from(pid).unwrap()) };
    assert_eq!(pgid, libc::pid_t::try_from(pid).unwrap());
    // SAFETY: getpgrp has no preconditions and cannot fail.
    assert_ne!(pgid, unsafe { libc::getpgrp() });
    assert!(runs_dir.join("daemon.log").is_file());
}

#[cfg(unix)]
#[test]
fn a_socket_fallback_dir_other_users_can_enter_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = AutostartSandbox::new(&"long-cache-dir-".repeat(7));
    let runs_dir = sandbox.sandbox().runs_dir();
    assert!(runs_dir.join("daemon.sock").as_os_str().len() > 100);
    let tmp = sandbox.sandbox().cache_dir().parent().unwrap().join("tmp");
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let fallback_dir = tmp.join(format!("coyote-runs-{uid}"));
    fs::create_dir_all(&fallback_dir).unwrap();
    fs::set_permissions(&fallback_dir, fs::Permissions::from_mode(0o777)).unwrap();

    let output = sandbox
        .sandbox()
        .command()
        .arg(LIST_RUN_GROUPS)
        .env("TMPDIR", &tmp)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        text(&output.stderr).starts_with("error: "),
        "{}",
        describe(&output)
    );
    assert_eq!(fs::read_dir(&fallback_dir).unwrap().count(), 0);
    let mode = fs::metadata(&fallback_dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o777, "the probe dir was changed");
}

/// The TCP port the daemon saved in `runs/pueue.yml`.
#[cfg(windows)]
fn saved_port(runs_dir: &Path) -> u16 {
    let text = fs::read_to_string(runs_dir.join("pueue.yml")).unwrap();
    let settings: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
    settings["shared"]["port"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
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
