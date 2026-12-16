//! Starting, pausing, killing, rerunning, removing, stashing, enqueueing
//! and cleaning runs against a real runs daemon. The run child stand-ins are
//! sh scripts, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::runs::{AutostartSandbox, RunsSandbox};
use pueue_lib::message::GroupRequest;
use pueue_lib::network::socket::ConnectionSettings;
use pueue_lib::secret::read_shared_secret;
use pueue_lib::{Client, Response, Settings};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const KILL_GRACE_ENV: &str = "COYOTE_JOB_KILL_GRACE_MS";
const KILL_GRACE_MS: &str = "300";
const RUN_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);

/// `coyote <args>` in `sandbox` to completion, any run it queues running
/// `child`. The short kill grace reaches both this process and, through
/// the environment a run keeps, the run's wrapper.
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

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A child that writes its pid, which is its process group, to `pid_file`
/// and sleeps; `prelude` runs first.
fn sleeper(sandbox: &RunsSandbox, name: &str, pid_file: &Path, prelude: &str) -> PathBuf {
    child_script(
        sandbox,
        name,
        &format!("{prelude}\necho $$ > '{}'\nsleep 60", pid_file.display()),
    )
}

/// Starts the daemon, so no later call prints that it started one.
fn start_daemon(sandbox: &RunsSandbox) {
    let output = coyote(sandbox, &["--list-run-groups"]);
    assert!(output.status.success(), "{}", describe(&output));
}

/// Adds run group `name` through the engine's own client, since
/// `--run-group-add` does not add groups yet.
fn add_group(sandbox: &RunsSandbox, name: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let response = runtime.block_on(async {
        let (settings, _) = Settings::read(&Some(sandbox.runs_dir().join("pueue.yml"))).unwrap();
        let secret = read_shared_secret(&settings.shared.shared_secret_path()).unwrap();
        let connection = ConnectionSettings::try_from(settings.shared).unwrap();
        let mut client = Client::new(connection, &secret, false).await.unwrap();
        let request = GroupRequest::Add {
            name: name.to_string(),
            parallel_tasks: Some(1),
        };
        client.send_request(request).await.unwrap();
        client.receive_response().await.unwrap()
    });
    assert!(matches!(response, Response::Success(_)), "{response:?}");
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

fn show(sandbox: &RunsSandbox, id: u64) -> Value {
    let output = coyote(sandbox, &["--run-show", &id.to_string(), "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn exists(sandbox: &RunsSandbox, id: u64) -> bool {
    coyote(sandbox, &["--run-show", &id.to_string(), "--json"])
        .status
        .success()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + RUN_DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL);
    }
}

fn wait_for_status(sandbox: &RunsSandbox, id: u64, status: &str) {
    wait_until(&format!("run {id} to be {status}"), || {
        show(sandbox, id)["status"] == status
    });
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
fn one_kill_stops_a_running_run_and_takes_a_queued_one_off_the_queue() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("running.pid");
    let child = sleeper(sandbox, "sleeper.sh", &pid_file, "");
    let running = submit(sandbox, &child, &["--run-label", "pr:1690"]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    let queued = submit(sandbox, &child, &[]);

    let output = coyote(
        sandbox,
        &["--run-kill", &running.to_string(), &queued.to_string()],
    );

    assert_printed(
        &output,
        0,
        &format!(
            "Killed run {running} (default \u{b7} pr:1690)\n\
             Removed from queue run {queued} (queued, never started)\n"
        ),
        "",
    );
    assert_eq!(show(sandbox, running)["status"], "killed");
    assert!(!exists(sandbox, queued));
    wait_until("the child's group to end", || !group_alive(pgid));
}

#[test]
fn a_child_that_ignores_sigterm_is_killed_with_its_whole_group() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("stubborn.pid");
    let child = sleeper(sandbox, "stubborn.sh", &pid_file, "trap '' TERM");
    let id = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);

    let output = coyote(sandbox, &["--run-kill", &id.to_string()]);

    assert_printed(&output, 0, &format!("Killed run {id} (default)\n"), "");
    wait_for_status(sandbox, id, "killed");
    wait_until("the child's group to end", || !group_alive(pgid));
}

#[test]
fn a_group_kill_stops_its_running_run_and_takes_its_queued_one_off_the_queue() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("group-kill.pid");
    let child = sleeper(sandbox, "group-kill.sh", &pid_file, "");
    let running = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    let queued = submit(sandbox, &child, &[]);

    let output = coyote(sandbox, &["--run-kill", "--run-group", "default"]);

    assert_printed(
        &output,
        0,
        &format!(
            "Killed run {running} (default)\n\
             Removed from queue run {queued} (queued, never started)\n"
        ),
        "",
    );
    assert_eq!(show(sandbox, running)["status"], "killed");
    assert!(!exists(sandbox, queued));
    wait_until("the child's group to end", || !group_alive(pgid));
}

#[test]
fn a_group_kill_takes_a_queued_run_and_the_run_waiting_on_it_off_the_queue() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("chain-kill.pid");
    let child = sleeper(sandbox, "chain-kill.sh", &pid_file, "");
    let running = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    let first = submit(sandbox, &child, &[]);
    let second = submit(sandbox, &child, &["--run-after", &first.to_string()]);

    let output = coyote(sandbox, &["--run-kill", "--run-group", "default"]);

    assert_printed(
        &output,
        0,
        &format!(
            "Killed run {running} (default)\n\
             Removed from queue run {first} (queued, never started)\n\
             Removed from queue run {second} (waiting, never started)\n"
        ),
        "",
    );
    assert!(!exists(sandbox, first));
    assert!(!exists(sandbox, second));
    wait_until("the child's group to end", || !group_alive(pgid));
}

#[test]
fn removing_a_queued_run_with_the_run_waiting_on_it_removes_both() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("chain-remove.pid");
    let child = sleeper(sandbox, "chain-remove.sh", &pid_file, "");
    let running = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    let first = submit(sandbox, &child, &[]);
    let second = submit(sandbox, &child, &["--run-after", &first.to_string()]);

    let output = coyote(
        sandbox,
        &["--run-remove", &first.to_string(), &second.to_string()],
    );

    assert_printed(
        &output,
        0,
        &format!("Removed run {first}\nRemoved run {second}\n"),
        "",
    );
    assert!(!exists(sandbox, first));
    assert!(!exists(sandbox, second));
    let output = coyote(sandbox, &["--run-kill", &running.to_string()]);
    assert!(output.status.success(), "{}", describe(&output));
    wait_until("the child's group to end", || !group_alive(pgid));
}

#[test]
fn a_group_action_on_a_missing_group_is_refused() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);

    for flag in ["--run-kill", "--run-pause", "--run-start", "--run-clean"] {
        let output = coyote(sandbox, &[flag, "--run-group", "nosuch"]);

        assert_printed(
            &output,
            1,
            "",
            "error: no run group nosuch (create it with --run-group-add nosuch)\n",
        );
    }
}

#[test]
fn killing_a_paused_run_ends_it_and_its_child() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("paused.pid");
    let child = sleeper(sandbox, "paused.sh", &pid_file, "");
    let id = submit(sandbox, &child, &[]);
    let pid = child_pid(&pid_file);
    let _guard = GroupGuard(pid);
    let paused = coyote(sandbox, &["--run-pause", &id.to_string()]);
    assert_printed(&paused, 0, &format!("Paused run {id}\n"), "");
    wait_until("the child to stop", || process_state(pid).starts_with('T'));

    let killed = coyote(sandbox, &["--run-kill", &id.to_string()]);

    assert_printed(&killed, 0, &format!("Killed run {id} (default)\n"), "");
    wait_for_status(sandbox, id, "killed");
    wait_until("the child's group to end", || !group_alive(pid));
}

#[test]
fn pause_freezes_the_run_and_its_child_and_start_thaws_both() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("frozen.pid");
    let child = sleeper(sandbox, "frozen.sh", &pid_file, "");
    let id = submit(sandbox, &child, &[]);
    let pid = child_pid(&pid_file);
    let _guard = GroupGuard(pid);

    let paused = coyote(sandbox, &["--run-pause", &id.to_string()]);

    assert_printed(&paused, 0, &format!("Paused run {id}\n"), "");
    assert_eq!(show(sandbox, id)["status"], "paused");
    wait_until("the child to stop", || process_state(pid).starts_with('T'));

    let started = coyote(sandbox, &["--run-start", &id.to_string()]);

    assert_printed(&started, 0, &format!("Resumed run {id}\n"), "");
    assert_eq!(show(sandbox, id)["status"], "running");
    wait_until("the child to continue", || {
        !process_state(pid).starts_with('T')
    });

    let killed = coyote(sandbox, &["--run-kill", &id.to_string()]);
    assert_eq!(killed.status.code(), Some(0), "{}", describe(&killed));
}

/// A paused group starts nothing new but leaves its running run going; a
/// run paused on its own stays paused when the group resumes, and a kill
/// of it still ends it.
#[test]
fn a_group_pause_stops_new_starts_and_a_group_start_keeps_a_paused_run_paused() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("group.pid");
    let child = sleeper(sandbox, "group.sh", &pid_file, "");
    let id = submit(sandbox, &child, &[]);
    let pid = child_pid(&pid_file);
    let _guard = GroupGuard(pid);

    let group_paused = coyote(sandbox, &["--run-pause", "--run-group", "default"]);

    assert_printed(
        &group_paused,
        0,
        &format!(
            "Paused group default (no new runs start; 1 running run keeps going, \
             --run-pause {id} freezes it)\n"
        ),
        "",
    );
    assert_eq!(show(sandbox, id)["status"], "running");

    let paused = coyote(sandbox, &["--run-pause", &id.to_string()]);
    assert_printed(&paused, 0, &format!("Paused run {id}\n"), "");
    let group_started = coyote(sandbox, &["--run-start", "--run-group", "default"]);

    assert_printed(&group_started, 0, "Resumed group default\n", "");
    assert_eq!(show(sandbox, id)["status"], "paused");
    wait_until("the child to stay stopped", || {
        process_state(pid).starts_with('T')
    });

    let killed = coyote(sandbox, &["--run-kill", &id.to_string()]);

    assert_printed(&killed, 0, &format!("Killed run {id} (default)\n"), "");
    wait_for_status(sandbox, id, "killed");
    wait_until("the child's group to end", || !group_alive(pid));
}

#[test]
fn a_batch_with_an_unknown_id_acts_on_the_others_and_fails() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let child = child_script(sandbox, "unused.sh", "true");
    let first = submit(sandbox, &child, &["--run-stashed"]);
    let second = submit(sandbox, &child, &["--run-stashed"]);

    let output = coyote(
        sandbox,
        &[
            "--run-remove",
            &first.to_string(),
            "99",
            &second.to_string(),
        ],
    );

    assert_printed(
        &output,
        1,
        &format!("Removed run {first}\nRemoved run {second}\n"),
        &format!(
            "error: no run 99 (runs {first}-{second} exist; removed runs are gone for good)\n"
        ),
    );
    assert!(!exists(sandbox, first));
    assert!(!exists(sandbox, second));
}

#[test]
fn json_reports_the_outcome_of_each_id() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let paused = coyote(sandbox, &["--run-pause", "--run-group", "default"]);
    assert_eq!(paused.status.code(), Some(0), "{}", describe(&paused));
    let child = child_script(sandbox, "unused.sh", "true");
    let queued = submit(sandbox, &child, &[]);
    let id = submit(sandbox, &child, &["--run-stashed"]);

    let output = coyote(
        sandbox,
        &[
            "--run-stash",
            &queued.to_string(),
            &id.to_string(),
            "99",
            "--json",
        ],
    );

    assert_printed(
        &output,
        1,
        &format!(
            "{{\"results\":[\
             {{\"id\":{queued},\"outcome\":\"ok\",\"message\":\"Stashed run {queued}\"}},\
             {{\"id\":{id},\"outcome\":\"refused\",\"message\":\"run {id} is stashed; only a queued run can be stashed\"}},\
             {{\"id\":99,\"outcome\":\"not_found\",\"message\":\"no run 99 (runs {queued}-{id} exist; removed runs are gone for good)\"}}\
             ]}}\n"
        ),
        &format!(
            "error: run {id} is stashed; only a queued run can be stashed\n\
             error: no run 99 (runs {queued}-{id} exist; removed runs are gone for good)\n"
        ),
    );
    assert_eq!(show(sandbox, queued)["status"], "stashed");
}

#[test]
fn rerun_queues_a_new_run_with_the_same_invocation() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let child = child_script(sandbox, "quick.sh", "true");
    let original = submit(
        sandbox,
        &child,
        &[
            "--run-label",
            "nightly",
            "--agent",
            "probe",
            "--model",
            "fake:fake-model",
        ],
    );
    let waited = coyote(sandbox, &["--run-wait", &original.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));

    let output = coyote_with(sandbox, &child, &["--run-rerun", &original.to_string()]);

    let rerun = original + 1;
    assert_printed(
        &output,
        0,
        &format!("Queued run {rerun} in group default (rerun of {original})\n"),
        "",
    );
    let before = show(sandbox, original);
    let after = show(sandbox, rerun);
    assert_eq!(after["rerun_of"], original, "{after}");
    assert_eq!(after["group"], "default", "{after}");
    for field in ["prompt", "argv", "agent", "model", "cwd", "label"] {
        assert_eq!(after[field], before[field], "{field}: {before} {after}");
    }
    assert_eq!(after["label"], "nightly", "{after}");
    let waited = coyote(sandbox, &["--run-wait", &rerun.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));
}

#[test]
fn removing_a_running_run_is_refused() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let pid_file = sandbox.config_dir().join("busy.pid");
    let child = sleeper(sandbox, "busy.sh", &pid_file, "");
    let id = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);

    let output = coyote(sandbox, &["--run-remove", &id.to_string()]);

    assert_printed(
        &output,
        1,
        "",
        &format!("error: run {id} is running; kill it first (--run-kill {id})\n"),
    );
    assert_eq!(show(sandbox, id)["status"], "running");
    let killed = coyote(sandbox, &["--run-kill", &id.to_string()]);
    assert_eq!(killed.status.code(), Some(0), "{}", describe(&killed));
}

#[test]
fn remove_and_clean_delete_records_and_logs_and_ids_are_never_reissued() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let child = child_script(sandbox, "quick.sh", "echo done");
    let removed = submit(sandbox, &child, &[]);
    let cleaned = submit(sandbox, &child, &[]);
    let waited = coyote(
        sandbox,
        &["--run-wait", &removed.to_string(), &cleaned.to_string()],
    );
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));
    let record_dir = |id: u64| sandbox.runs_dir().join("records").join(id.to_string());
    let log_path = |id: u64| PathBuf::from(show(sandbox, id)["log_path"].as_str().unwrap());
    let (removed_log, cleaned_log) = (log_path(removed), log_path(cleaned));
    for path in [
        &record_dir(removed),
        &record_dir(cleaned),
        &removed_log,
        &cleaned_log,
    ] {
        assert!(path.exists(), "{}", path.display());
    }

    let output = coyote(sandbox, &["--run-remove", &removed.to_string()]);

    assert_printed(&output, 0, &format!("Removed run {removed}\n"), "");
    assert!(!exists(sandbox, removed));
    assert!(!record_dir(removed).exists());
    assert!(!removed_log.exists());

    let output = coyote(sandbox, &["--run-clean"]);

    assert_printed(&output, 0, "Removed 1 finished run\n", "");
    assert!(!exists(sandbox, cleaned));
    assert!(!record_dir(cleaned).exists());
    assert!(!cleaned_log.exists());

    let next = submit(sandbox, &child, &["--run-stashed"]);
    assert_eq!(next, cleaned + 1);
}

#[test]
fn a_group_clean_removes_only_that_groups_finished_runs() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    add_group(sandbox, "nightly");
    let child = child_script(sandbox, "quick.sh", "true");
    let kept = submit(sandbox, &child, &[]);
    let cleaned = submit(sandbox, &child, &["--run-group", "nightly"]);
    let waited = coyote(
        sandbox,
        &["--run-wait", &kept.to_string(), &cleaned.to_string()],
    );
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));
    let record_dir = |id: u64| sandbox.runs_dir().join("records").join(id.to_string());

    let output = coyote(sandbox, &["--run-clean", "--run-group", "nightly"]);

    assert_printed(&output, 0, "Removed 1 finished run in group nightly\n", "");
    assert!(!exists(sandbox, cleaned));
    assert!(!record_dir(cleaned).exists());
    assert_eq!(show(sandbox, kept)["status"], "success");
    assert!(record_dir(kept).exists());
}

#[test]
fn a_queued_run_is_stashed_and_enqueued_again() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let paused = coyote(sandbox, &["--run-pause", "--run-group", "default"]);
    assert_printed(&paused, 0, "Paused group default (no new runs start)\n", "");
    let child = child_script(sandbox, "quick.sh", "true");
    let id = submit(sandbox, &child, &[]);
    assert_eq!(show(sandbox, id)["status"], "queued");

    let stashed = coyote(sandbox, &["--run-stash", &id.to_string()]);

    assert_printed(&stashed, 0, &format!("Stashed run {id}\n"), "");
    assert_eq!(show(sandbox, id)["status"], "stashed");

    let enqueued = coyote(sandbox, &["--run-enqueue", &id.to_string()]);

    assert_printed(&enqueued, 0, &format!("Enqueued run {id}\n"), "");
    assert_eq!(show(sandbox, id)["status"], "queued");

    let again = coyote(sandbox, &["--run-enqueue", &id.to_string()]);

    assert_printed(
        &again,
        1,
        "",
        &format!("error: run {id} is queued; only a stashed run can be enqueued\n"),
    );
    let started = coyote(sandbox, &["--run-start", "--run-group", "default"]);
    assert_printed(&started, 0, "Resumed group default\n", "");
    let waited = coyote(sandbox, &["--run-wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(0), "{}", describe(&waited));
}
