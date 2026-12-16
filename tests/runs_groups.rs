//! Adding and removing run groups, setting their parallel limit, and
//! pausing, starting and killing a whole group against a real runs daemon.
//! The run child stand-ins are sh scripts, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::runs::{AutostartSandbox, RunsSandbox};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const KILL_GRACE_ENV: &str = "COYOTE_JOB_KILL_GRACE_MS";
const KILL_GRACE_MS: &str = "300";
const RUN_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);
/// How long a run that must not start, or a child that must not move, is
/// watched before the test accepts that it stayed put.
const STILL_WINDOW: Duration = Duration::from_secs(1);

/// `coyote <args>` in `sandbox` to completion, any run it queues running
/// `child`.
fn coyote_with(sandbox: &RunsSandbox, child: &Path, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .env(CHILD_EXE_ENV, child)
        .env(KILL_GRACE_ENV, KILL_GRACE_MS)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .env(KILL_GRACE_ENV, KILL_GRACE_MS)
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

/// Asserts `output` exited with `code` and printed exactly `stdout` and
/// `stderr`.
fn assert_printed(output: &Output, code: i32, stdout: &str, stderr: &str) {
    assert_eq!(output.status.code(), Some(code), "{}", describe(output));
    assert_eq!(text(&output.stdout), stdout, "{}", describe(output));
    assert_eq!(text(&output.stderr), stderr, "{}", describe(output));
}

/// Asserts `output` is a refusal printing `message`.
fn assert_refused(output: &Output, message: &str) {
    assert_printed(output, 1, "", &format!("error: {message}\n"));
}

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Starts the daemon, so no later call prints that it started one.
fn start_daemon(sandbox: &RunsSandbox) {
    let output = coyote(sandbox, &["--list-run-groups"]);
    assert!(output.status.success(), "{}", describe(&output));
}

/// Queues a run of `child` with `extra` flags before the prompt and returns
/// its id.
fn submit(sandbox: &RunsSandbox, child: &Path, extra: &[&str]) -> u64 {
    let mut args = vec!["--run", "--json"];
    args.extend_from_slice(extra);
    args.push("go");
    let output = coyote_with(sandbox, child, &args);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    record["id"].as_u64().unwrap()
}

/// Queues a run in `group` whose child writes its pid, which is its process
/// group, to `<name>.pid` and sleeps. Returns the run id and the pid file.
fn submit_sleeper(sandbox: &RunsSandbox, group: &str, name: &str) -> (u64, PathBuf) {
    let pid_file = sandbox.config_dir().join(format!("{name}.pid"));
    let child = child_script(
        sandbox,
        &format!("{name}.sh"),
        &format!("echo $$ > '{}'\nsleep 60", pid_file.display()),
    );
    (submit(sandbox, &child, &["--run-group", group]), pid_file)
}

fn status(sandbox: &RunsSandbox, id: u64) -> Value {
    let output = coyote(sandbox, &["--run-show", &id.to_string(), "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    record["status"].clone()
}

/// The `--list-run-groups --json` entry of `name`, if the group exists.
fn group(sandbox: &RunsSandbox, name: &str) -> Option<Value> {
    let output = coyote(sandbox, &["--list-run-groups", "--json"]);
    assert!(output.status.success(), "{}", describe(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == name)
        .cloned()
}

/// The PARALLEL column of `name` in the `--list-run-groups` table.
fn listed_parallel(sandbox: &RunsSandbox, name: &str) -> String {
    let output = coyote(sandbox, &["--list-run-groups"]);
    assert!(output.status.success(), "{}", describe(&output));
    let table = text(&output.stdout);
    let row = table
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|columns| columns.first() == Some(&name))
        .unwrap_or_else(|| panic!("no row for {name}:\n{table}"));
    row[2].to_string()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + RUN_DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL);
    }
}

fn wait_for_status(sandbox: &RunsSandbox, id: u64, wanted: &str) {
    wait_until(&format!("run {id} to be {wanted}"), || {
        status(sandbox, id) == wanted
    });
}

/// Asserts run `id` stays `wanted` for the whole `STILL_WINDOW`.
fn assert_stays(sandbox: &RunsSandbox, id: u64, wanted: &str) {
    let until = Instant::now() + STILL_WINDOW;
    while Instant::now() < until {
        assert_eq!(status(sandbox, id), wanted, "run {id}");
        thread::sleep(POLL);
    }
}

/// The pid the child wrote to `pid_file`, once it has.
fn child_pid(pid_file: &Path) -> i32 {
    wait_until(&format!("{}", pid_file.display()), || {
        fs::read_to_string(pid_file).is_ok_and(|pid| pid.ends_with('\n'))
    });
    fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

/// The `ps` state of `pid`, `T` first when it is stopped.
fn process_state(pid: i32) -> String {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    text(&output.stdout).trim().to_string()
}

/// Kills the process group of a run child that outlives its test.
struct GroupGuard(i32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        // SAFETY: killpg only sends a signal; a group already gone is ESRCH.
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

#[test]
fn a_group_is_added_listed_limited_and_removed() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);

    let added = coyote(
        sandbox,
        &["--run-group-add", "reviews", "--run-parallel", "3"],
    );

    assert_printed(&added, 0, "Added group reviews (parallel 3)\n", "");
    assert_eq!(listed_parallel(sandbox, "reviews"), "3");

    let added = coyote(sandbox, &["--run-group-add", "nightly"]);

    assert_printed(&added, 0, "Added group nightly (parallel 1)\n", "");
    assert_eq!(group(sandbox, "nightly").unwrap()["parallel"], 1);

    let limited = coyote(sandbox, &["--run-parallel", "2", "--run-group", "nightly"]);

    assert_printed(
        &limited,
        0,
        "Group nightly now starts up to 2 runs at once\n",
        "",
    );
    assert_eq!(listed_parallel(sandbox, "nightly"), "2");

    let removed = coyote(sandbox, &["--run-group-remove", "nightly"]);

    assert_printed(&removed, 0, "Removed group nightly\n", "");
    assert!(group(sandbox, "nightly").is_none());
    assert!(group(sandbox, "reviews").is_some());
}

#[test]
fn group_changes_that_cannot_apply_are_refused() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let added = coyote(sandbox, &["--run-group-add", "reviews"]);
    assert_eq!(added.status.code(), Some(0), "{}", describe(&added));
    let child = child_script(sandbox, "unused.sh", "true");
    submit(
        sandbox,
        &child,
        &["--run-group", "reviews", "--run-stashed"],
    );
    let missing = "no run group nosuch (create it with --run-group-add nosuch)";

    assert_refused(
        &coyote(sandbox, &["--run-group-add", "reviews"]),
        "group reviews already exists",
    );
    assert_refused(
        &coyote(
            sandbox,
            &["--run-group-add", "triage", "--run-parallel", "0"],
        ),
        "--run-parallel must be at least 1",
    );
    assert_refused(
        &coyote(sandbox, &["--run-group-remove", "default"]),
        "group default cannot be removed",
    );
    assert_refused(&coyote(sandbox, &["--run-group-remove", "nosuch"]), missing);
    assert_refused(
        &coyote(sandbox, &["--run-group-remove", "reviews"]),
        "group reviews still holds 1 run; remove or clean it first",
    );
    assert_refused(
        &coyote(sandbox, &["--run-parallel", "2", "--run-group", "nosuch"]),
        missing,
    );
    assert_refused(
        &coyote(sandbox, &["--run-parallel", "0", "--run-group", "reviews"]),
        "--run-parallel must be at least 1",
    );
    assert!(group(sandbox, "triage").is_none());
    assert_eq!(group(sandbox, "reviews").unwrap()["parallel"], 1);
}

/// With a limit of 2 the group runs two at once; a group pause then names
/// both and holds back the third, and a group kill ends all three.
#[test]
fn a_parallel_limit_of_two_runs_two_at_once() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let added = coyote(sandbox, &["--run-group-add", "reviews"]);
    assert_eq!(added.status.code(), Some(0), "{}", describe(&added));
    let limited = coyote(sandbox, &["--run-parallel", "2", "--run-group", "reviews"]);
    assert_eq!(limited.status.code(), Some(0), "{}", describe(&limited));
    let (first, first_pid) = submit_sleeper(sandbox, "reviews", "first");
    let (second, second_pid) = submit_sleeper(sandbox, "reviews", "second");

    let first_group = child_pid(&first_pid);
    let _first_guard = GroupGuard(first_group);
    let second_group = child_pid(&second_pid);
    let _second_guard = GroupGuard(second_group);

    wait_for_status(sandbox, first, "running");
    wait_for_status(sandbox, second, "running");

    let paused = coyote(sandbox, &["--run-pause", "--run-group", "reviews"]);

    assert_printed(
        &paused,
        0,
        &format!(
            "Paused group reviews (no new runs start; 2 running runs keep going, \
             --run-pause {first} {second} freezes them)\n"
        ),
        "",
    );
    let (third, _) = submit_sleeper(sandbox, "reviews", "third");
    assert_stays(sandbox, third, "queued");

    let killed = coyote(sandbox, &["--run-kill", "--run-group", "reviews"]);

    assert_printed(
        &killed,
        0,
        &format!(
            "Killed run {first} (reviews)\n\
             Killed run {second} (reviews)\n\
             Removed from queue run {third} (queued, never started)\n"
        ),
        "",
    );
    wait_until("the children's groups to end", || {
        !group_alive(first_group) && !group_alive(second_group)
    });
}

#[test]
fn a_group_pause_stops_new_starts_and_leaves_the_running_run_going() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let added = coyote(
        sandbox,
        &["--run-group-add", "reviews", "--run-parallel", "2"],
    );
    assert_eq!(added.status.code(), Some(0), "{}", describe(&added));

    let idle = coyote(sandbox, &["--run-pause", "--run-group", "reviews"]);

    assert_printed(&idle, 0, "Paused group reviews (no new runs start)\n", "");
    let resumed = coyote(sandbox, &["--run-start", "--run-group", "reviews"]);
    assert_printed(&resumed, 0, "Resumed group reviews\n", "");

    let (running, pid_file) = submit_sleeper(sandbox, "reviews", "running");
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    wait_for_status(sandbox, running, "running");

    let paused = coyote(sandbox, &["--run-pause", "--run-group", "reviews"]);

    assert_printed(
        &paused,
        0,
        &format!(
            "Paused group reviews (no new runs start; 1 running run keeps going, \
             --run-pause {running} freezes it)\n"
        ),
        "",
    );
    let (held, _) = submit_sleeper(sandbox, "reviews", "held");
    assert_stays(sandbox, held, "queued");
    assert_eq!(status(sandbox, running), "running");
    assert!(!process_state(pgid).starts_with('T'));

    let killed = coyote(sandbox, &["--run-kill", "--run-group", "reviews"]);
    assert_eq!(killed.status.code(), Some(0), "{}", describe(&killed));
    wait_until("the child's group to end", || !group_alive(pgid));
}

/// A group start lets the group's queued run start but leaves a run paused
/// on its own paused, its child making no progress after the start.
#[test]
fn a_group_start_keeps_a_run_paused_on_its_own_frozen() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let added = coyote(
        sandbox,
        &["--run-group-add", "reviews", "--run-parallel", "2"],
    );
    assert_eq!(added.status.code(), Some(0), "{}", describe(&added));
    let ticks = sandbox.config_dir().join("ticks");
    let pid_file = sandbox.config_dir().join("ticker.pid");
    let ticker = child_script(
        sandbox,
        "ticker.sh",
        &format!(
            "echo $$ > '{}'\nwhile :; do echo tick >> '{}'; sleep 0.05; done",
            pid_file.display(),
            ticks.display()
        ),
    );
    let frozen = submit(sandbox, &ticker, &["--run-group", "reviews"]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    wait_until("the child to tick", || ticks.exists());

    let paused = coyote(sandbox, &["--run-pause", &frozen.to_string()]);
    assert_printed(&paused, 0, &format!("Paused run {frozen}\n"), "");
    wait_until("the child to stop", || process_state(pgid).starts_with('T'));
    let group_paused = coyote(sandbox, &["--run-pause", "--run-group", "reviews"]);
    assert_eq!(
        group_paused.status.code(),
        Some(0),
        "{}",
        describe(&group_paused)
    );
    let (queued, queued_pid) = submit_sleeper(sandbox, "reviews", "queued");
    assert_eq!(status(sandbox, queued), "queued");
    let ticked = fs::read_to_string(&ticks).unwrap();

    let started = coyote(sandbox, &["--run-start", "--run-group", "reviews"]);

    assert_printed(&started, 0, "Resumed group reviews\n", "");
    let queued_group = child_pid(&queued_pid);
    let _queued_guard = GroupGuard(queued_group);
    wait_for_status(sandbox, queued, "running");
    assert_eq!(status(sandbox, frozen), "paused");
    thread::sleep(STILL_WINDOW);
    assert_eq!(fs::read_to_string(&ticks).unwrap(), ticked);
    assert!(process_state(pgid).starts_with('T'));

    let killed = coyote(sandbox, &["--run-kill", "--run-group", "reviews"]);
    assert_eq!(killed.status.code(), Some(0), "{}", describe(&killed));
    wait_until("the children's groups to end", || {
        !group_alive(pgid) && !group_alive(queued_group)
    });
}
