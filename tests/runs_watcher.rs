//! What the run watcher inside a real `--runs-daemon` writes to
//! `runs/daemon.log`.

mod common;

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use common::runs::{RunsSandbox, TestRunsDaemon};

const WATCHER_DEADLINE: Duration = Duration::from_secs(20);

#[test]
fn the_daemon_log_names_the_daemon_and_the_watcher_reports_broken_hooks() {
    let sandbox = RunsSandbox::new("cache");
    fs::write(
        sandbox.config_dir().join("config.yaml"),
        "hooks: [unclosed\n",
    )
    .unwrap();
    let mut daemon = TestRunsDaemon::start_in(sandbox);

    let deadline = Instant::now() + WATCHER_DEADLINE;
    let log = loop {
        let log = daemon.log();
        if log.contains(" Kept the previous run hooks: ") {
            break log;
        }
        assert!(
            Instant::now() < deadline,
            "the watcher did not report the broken hooks within {WATCHER_DEADLINE:?}; daemon log:\n{log}"
        );
        thread::sleep(Duration::from_millis(50));
    };

    let startup = log
        .lines()
        .find(|line| line.contains(" runs daemon starting "))
        .unwrap_or_else(|| panic!("no startup line in the daemon log:\n{log}"));
    assert!(startup.contains(env!("CARGO_PKG_VERSION")), "{startup}");
    assert!(
        startup.contains(&format!("(pid {})", daemon.pid())),
        "{startup}"
    );
    #[cfg(unix)]
    {
        let socket = common::runs::saved_socket_path(&daemon.sandbox().runs_dir())
            .expect("the daemon saves its socket path");
        assert!(
            startup.ends_with(&format!(" on {}", socket.display())),
            "{startup}"
        );
        let status = daemon.terminate();
        assert!(status.success(), "{status}; daemon log:\n{}", daemon.log());
    }
    #[cfg(not(unix))]
    daemon.terminate();
}
