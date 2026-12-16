//! `--run-log`, `--run-follow` and `--run-wait` against a real runs daemon.
//! The run child stand-ins are sh scripts, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::runs::{AutostartSandbox, RunsSandbox};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const RUN_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);

/// `coyote <args>` in `sandbox` to completion.
fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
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

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A child that prints `first`, waits for `gate` to exist and prints
/// `second`.
fn gated_child(sandbox: &RunsSandbox, name: &str, gate: &Path) -> PathBuf {
    child_script(
        sandbox,
        name,
        &format!(
            "echo first\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho second",
            gate.display()
        ),
    )
}

/// Queues a run of `child` and returns its id.
fn submit(sandbox: &RunsSandbox, child: &Path) -> u64 {
    let output = sandbox
        .command()
        .args(["--run", "--json", "go"])
        .env(CHILD_EXE_ENV, child)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    record["id"].as_u64().unwrap()
}

fn default_group(sandbox: &RunsSandbox) -> Value {
    let output = coyote(sandbox, &["--list-run-groups", "--json"]);
    assert!(output.status.success(), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == "default")
        .cloned()
        .unwrap()
}

fn wait_for_running(sandbox: &RunsSandbox, count: u64) {
    let deadline = Instant::now() + RUN_DEADLINE;
    loop {
        let group = default_group(sandbox);
        if group["running"] == count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} running runs: {group}"
        );
        thread::sleep(POLL);
    }
}

/// A `coyote` process with piped output, killed on drop if still up.
struct Spawned {
    child: Child,
    lines: Receiver<String>,
}

impl Spawned {
    fn start(sandbox: &RunsSandbox, args: &[&str]) -> Self {
        let mut child = sandbox
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        Self { child, lines }
    }

    /// The next stdout line, panicking after `RUN_DEADLINE`.
    fn next_line(&self) -> String {
        self.lines
            .recv_timeout(RUN_DEADLINE)
            .expect("a line within the deadline")
    }

    /// Every stdout line left, once the process has exited.
    fn rest(&self) -> Vec<String> {
        self.lines.iter().collect()
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + RUN_DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the process did not exit");
            thread::sleep(POLL);
        }
    }

    fn exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The log line without its `HH:MM:SS ` stamp.
fn unstamped(line: &str) -> &str {
    &line[9..]
}

fn assert_header(line: &str, id: u64) {
    assert!(
        line.starts_with(&format!("── run {id} · default · ")) && line.ends_with(" ──"), // debris-exempt
        "{line}"
    );
    assert!(line.contains(" · started "), "{line}"); // debris-exempt
}

fn assert_success_footer(line: &str, id: u64) {
    assert!(
        line.starts_with(&format!("── run {id} ended: success after ")) && line.ends_with("s ──"), // debris-exempt
        "{line}"
    );
}

#[test]
fn the_log_of_a_finished_run_has_a_header_and_a_footer_and_lines_takes_the_tail() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let child = child_script(sandbox, "count.sh", "printf 'one\\ntwo\\nthree\\nfour\\n'");
    let id = submit(sandbox, &child);
    let waited = coyote(sandbox, &["--run-wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));

    let whole = coyote(sandbox, &["--run-log", &id.to_string()]);
    let tail = coyote(sandbox, &["--run-log", &id.to_string(), "--run-lines", "3"]);

    assert_eq!(whole.status.code(), Some(0), "{}", describe(&whole));
    let stdout = text(&whole.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 6, "{stdout}");
    assert_header(lines[0], id);
    let log: Vec<&str> = lines[1..5].iter().map(|line| unstamped(line)).collect();
    assert_eq!(log, ["one", "two", "three", "four"]);
    assert_success_footer(lines[5], id);

    assert_eq!(tail.status.code(), Some(0), "{}", describe(&tail));
    let stdout = text(&tail.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{stdout}");
    assert_header(lines[0], id);
    let log: Vec<&str> = lines[1..4].iter().map(|line| unstamped(line)).collect();
    assert_eq!(log, ["two", "three", "four"]);
    assert_success_footer(lines[4], id);
}

#[test]
fn the_log_of_an_unknown_run_fails() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    // Started first, so the log call prints nothing about it.
    default_group(sandbox);

    let output = coyote(sandbox, &["--run-log", "99"]);

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        text(&output.stderr).starts_with("error: no run 99 ("),
        "{}",
        describe(&output)
    );
}

#[test]
fn colour_sequences_in_a_log_are_stripped_when_stdout_is_not_a_terminal() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let child = child_script(sandbox, "red.sh", "printf '\\033[31mred\\033[0m plain\\n'");
    let id = submit(sandbox, &child);
    let waited = coyote(sandbox, &["--run-wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));

    let output = sandbox
        .command()
        .args(["--run-log", &id.to_string()])
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = text(&output.stdout);
    assert!(!stdout.contains('\x1b'), "{stdout:?}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(unstamped(lines[1]), "red plain", "{stdout:?}");
}

#[test]
fn follow_streams_appended_lines_until_the_run_ends_and_prints_the_footer() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, "gated.sh", &gate);
    let id = submit(sandbox, &child);
    wait_for_running(sandbox, 1);

    let mut follow = Spawned::start(sandbox, &["--run-follow", &id.to_string()]);

    assert_header(&follow.next_line(), id);
    assert_eq!(unstamped(&follow.next_line()), "first");
    assert!(!follow.exited());
    fs::write(&gate, "").unwrap();
    assert_eq!(follow.wait().code(), Some(0));
    let rest = follow.rest();
    assert_eq!(rest.len(), 2, "{rest:?}");
    assert_eq!(unstamped(&rest[0]), "second");
    assert_success_footer(&rest[1], id);
}

#[test]
fn sigint_detaches_a_follow_and_the_run_keeps_running() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, "gated.sh", &gate);
    let id = submit(sandbox, &child);
    wait_for_running(sandbox, 1);
    let mut follow = Spawned::start(sandbox, &["--run-follow", &id.to_string()]);
    assert_header(&follow.next_line(), id);

    let pid = libc::pid_t::try_from(follow.child.id()).unwrap();
    // SAFETY: kill takes no pointers; the child has not been reaped, so the
    // pid is still ours.
    unsafe { libc::kill(pid, libc::SIGINT) };

    assert_eq!(follow.wait().code(), Some(0));
    assert_eq!(default_group(sandbox)["running"], 1);
    fs::write(&gate, "").unwrap();
    let waited = coyote(sandbox, &["--run-wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));
}

#[test]
fn wait_exits_0_when_every_run_succeeded_and_1_when_one_did_not() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let ok = child_script(sandbox, "ok.sh", "exit 0");
    let failing = child_script(sandbox, "fail.sh", "exit 3");
    let first = submit(sandbox, &ok).to_string();
    let second = submit(sandbox, &ok).to_string();
    let third = submit(sandbox, &failing).to_string();

    let both = coyote(sandbox, &["--run-wait", &first, &second]);
    let mixed = coyote(sandbox, &["--run-wait", &first, &third]);

    assert_eq!(both.status.code(), Some(0), "{}", describe(&both));
    let stdout = text(&both.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(lines[0].starts_with(&format!("run {first} ended: success after ")));
    assert!(lines[1].starts_with(&format!("run {second} ended: success after ")));
    assert_eq!(mixed.status.code(), Some(1), "{}", describe(&mixed));
    assert!(
        text(&mixed.stdout).starts_with(&format!("run {first} ended: success after ")),
        "{}",
        describe(&mixed)
    );
    assert!(
        text(&mixed.stderr).starts_with(&format!("error: run {third} ended: failed (3) after ")),
        "{}",
        describe(&mixed)
    );
}

#[test]
fn wait_on_a_group_waits_for_each_of_its_unfinished_runs() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, "gated.sh", &gate);
    let first = submit(sandbox, &child);
    let second = submit(sandbox, &child);
    wait_for_running(sandbox, 1);

    let mut wait = Spawned::start(sandbox, &["--run-wait", "--run-group", "default"]);

    thread::sleep(Duration::from_millis(500));
    assert!(!wait.exited(), "the wait ended with the runs unfinished");
    fs::write(&gate, "").unwrap();
    assert_eq!(wait.wait().code(), Some(0));
    let lines = wait.rest();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with(&format!("run {first} ended: success after ")));
    assert!(lines[1].starts_with(&format!("run {second} ended: success after ")));
}
