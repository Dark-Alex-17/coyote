//! The runs daemon's `run.*` hooks, its recovery after a hard kill, its
//! reload of the hooks config and its replacement by a newer Coyote, all
//! against a real autostarted daemon. The run child stand-ins and the hooks
//! are sh scripts, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::{AutostartSandbox, RunsSandbox, daemon_info_pid, pid_alive};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const LIST_RUN_GROUPS: &str = "--list-run-groups";
const OLD_VERSION: &str = "0.0.1-older";
const KEPT_HOOKS: &str = " Kept the previous run hooks: ";
const RUN_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);

/// `coyote <args>` in `sandbox` to completion. Loopback must not be sent
/// through a host proxy, and a run queued here keeps that setting.
fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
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

fn succeed(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    let output = coyote(sandbox, args);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    output
}

/// Queues a run of `child` with `extra` flags before the prompt and returns
/// its id.
fn submit(sandbox: &RunsSandbox, child: &Path, extra: &[&str]) -> u64 {
    let mut args = vec!["--run", "--json"];
    args.extend_from_slice(extra);
    args.push("go");
    let output = sandbox
        .command()
        .args(&args)
        .env(CHILD_EXE_ENV, child)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    record["id"].as_u64().unwrap()
}

fn show(sandbox: &RunsSandbox, id: u64) -> Value {
    let output = succeed(sandbox, &["--run-show", &id.to_string(), "--json"]);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn group_status(sandbox: &RunsSandbox, name: &str) -> Value {
    let output = succeed(sandbox, &[LIST_RUN_GROUPS, "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == name)
        .map(|group| group["status"].clone())
        .unwrap_or_else(|| panic!("no group {name} in {report}"))
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + RUN_DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL);
    }
}

/// The contents of `file` once `done` accepts them.
fn wait_for_file(file: &Path, done: impl Fn(&str) -> bool) -> String {
    wait_until(&file.display().to_string(), || {
        fs::read_to_string(file).is_ok_and(|contents| done(&contents))
    });
    fs::read_to_string(file).unwrap()
}

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A child that writes its pid, which is its process group, to `pid_file`
/// and exits once `gate` exists.
fn gated_child(sandbox: &RunsSandbox, name: &str, pid_file: &Path, gate: &Path) -> PathBuf {
    child_script(
        sandbox,
        name,
        &format!(
            "echo $$ > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done",
            pid_file.display(),
            gate.display()
        ),
    )
}

/// The pid the child wrote to `pid_file`, once it has.
fn child_pid(pid_file: &Path) -> i32 {
    wait_for_file(pid_file, |pid| pid.ends_with('\n'))
        .trim()
        .parse()
        .unwrap()
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

/// Kills the process group of a run child that outlives its test.
struct GroupGuard(i32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        // SAFETY: killpg only sends a signal; a group already gone is ESRCH.
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

/// A `hooks:` entry running `command` on `event`. The command is written as
/// a JSON string, which YAML reads as a double-quoted scalar.
fn hook(event: &str, name: &str, command: &str) -> String {
    format!(
        "hooks:\n  {event}:\n    - name: {name}\n      command: {}\n",
        serde_json::to_string(command).unwrap()
    )
}

fn write_config(sandbox: &RunsSandbox, body: &str) {
    fs::write(sandbox.config_dir().join("config.yaml"), body).unwrap();
}

/// Replaces `config.yaml` in one rename, so the daemon never reads it half
/// written, and moves its modification time on, so the daemon sees an edit
/// that lands within one tick of the last.
fn replace_config(sandbox: &RunsSandbox, body: &str) {
    let config = sandbox.config_dir().join("config.yaml");
    let modified = fs::metadata(&config).unwrap().modified().unwrap();
    let staged = sandbox.config_dir().join("config.yaml.new");
    fs::write(&staged, body).unwrap();
    File::options()
        .write(true)
        .open(&staged)
        .unwrap()
        .set_modified(modified + Duration::from_secs(2))
        .unwrap();
    fs::rename(&staged, &config).unwrap();
}

fn daemon_log(sandbox: &RunsSandbox) -> String {
    fs::read_to_string(sandbox.runs_dir().join("daemon.log")).unwrap_or_default()
}

fn recorded_version(runs_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(runs_dir.join("daemon.json")).ok()?;
    let info: Value = serde_json::from_str(&text).ok()?;
    info["version"].as_str().map(str::to_string)
}

/// Rewrites `daemon.json` as if an older Coyote had started the daemon.
fn age_daemon_record(runs_dir: &Path) {
    let info_path = runs_dir.join("daemon.json");
    let info = fs::read_to_string(&info_path).unwrap().replace(
        &format!("\"{}\"", env!("CARGO_PKG_VERSION")),
        &format!("\"{OLD_VERSION}\""),
    );
    fs::write(&info_path, info).unwrap();
    assert_eq!(recorded_version(runs_dir).as_deref(), Some(OLD_VERSION));
}

/// Asserts the next listing replaced the idle daemon `old_pid` with one
/// that recorded this Coyote's version.
fn assert_replaced_by_listing(sandbox: &RunsSandbox, old_pid: u32) {
    let output = succeed(sandbox, &[LIST_RUN_GROUPS]);

    assert!(output.stderr.is_empty(), "{}", describe(&output));
    let runs_dir = sandbox.runs_dir();
    let new_pid = daemon_info_pid(&runs_dir).expect("the new daemon records itself");
    assert_ne!(new_pid, old_pid);
    assert_eq!(
        recorded_version(&runs_dir).as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(!pid_alive(old_pid), "the old daemon {old_pid} is still up");
    assert!(pid_alive(new_pid));
}

/// An env dump as `env` prints it, one `NAME=value` per line.
fn parse_env(dump: &str) -> HashMap<&str, &str> {
    dump.lines()
        .filter_map(|line| line.split_once('='))
        .collect()
}

/// Starts the daemon with a `run.completed` hook that creates `marker`,
/// and has the sandbox stop that daemon on drop even once its record is
/// replaced. Returns the daemon's pid.
fn start_marking_daemon(autostart: &mut AutostartSandbox, marker: &Path) -> u32 {
    let sandbox = autostart.sandbox();
    write_config(
        sandbox,
        &hook(
            "run.completed",
            "mark",
            &format!("touch '{}'", marker.display()),
        ),
    );
    succeed(sandbox, &[LIST_RUN_GROUPS]);
    let pid = daemon_info_pid(&sandbox.runs_dir()).unwrap();
    autostart.watch(pid);
    pid
}

#[test]
fn an_outdated_daemon_with_a_running_run_says_so_once_and_is_replaced_after_the_run() {
    let mut autostart = AutostartSandbox::new("cache");
    let marker = autostart.sandbox().config_dir().join("completed");
    let old_pid = start_marking_daemon(&mut autostart, &marker);
    let sandbox = autostart.sandbox();
    let runs_dir = sandbox.runs_dir();
    let pid_file = sandbox.config_dir().join("skew.pid");
    let gate = sandbox.config_dir().join("skew.gate");
    let child = gated_child(sandbox, "skew.sh", &pid_file, &gate);
    let id = submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    age_daemon_record(&runs_dir);

    let output = succeed(sandbox, &[LIST_RUN_GROUPS]);

    assert_eq!(
        text(&output.stderr),
        format!(
            "The runs daemon is from Coyote {OLD_VERSION}; it updates when the active runs finish.\n"
        ),
        "{}",
        describe(&output)
    );
    assert_eq!(daemon_info_pid(&runs_dir), Some(old_pid));
    assert!(pid_alive(old_pid));

    fs::write(&gate, "").unwrap();
    wait_for_file(&marker, |_| true);
    wait_until("the child's group to end", || !group_alive(pgid));

    assert_replaced_by_listing(sandbox, old_pid);
    assert_eq!(show(sandbox, id)["status"], "success");
}

#[test]
fn a_missing_or_unreadable_daemon_record_with_a_running_run_is_checked_again_each_time() {
    let mut autostart = AutostartSandbox::new("cache");
    let marker = autostart.sandbox().config_dir().join("completed");
    let old_pid = start_marking_daemon(&mut autostart, &marker);
    let sandbox = autostart.sandbox();
    let runs_dir = sandbox.runs_dir();
    let pid_file = sandbox.config_dir().join("record.pid");
    let gate = sandbox.config_dir().join("record.gate");
    let child = gated_child(sandbox, "record.sh", &pid_file, &gate);
    submit(sandbox, &child, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    let info_path = runs_dir.join("daemon.json");

    for record in [None, Some("garbage{")] {
        match record {
            None => fs::remove_file(&info_path).unwrap(),
            Some(body) => fs::write(&info_path, body).unwrap(),
        }
        for _ in 0..2 {
            let output = succeed(sandbox, &[LIST_RUN_GROUPS]);

            assert!(output.stderr.is_empty(), "{}", describe(&output));
            assert!(pid_alive(old_pid), "the busy daemon {old_pid} was stopped");
            assert_eq!(fs::read_to_string(&info_path).ok().as_deref(), record);
        }
    }

    fs::write(&gate, "").unwrap();
    wait_for_file(&marker, |_| true);
    wait_until("the child's group to end", || !group_alive(pgid));

    assert_replaced_by_listing(sandbox, old_pid);
}

#[test]
fn a_global_run_completed_hook_gets_the_run_env_and_the_run_record() {
    let fake = FakeLlm::start(vec![Reply::Text("All done.".to_string())]);
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    let dir = sandbox.config_dir();
    let env_out = dir.join("hook-env");
    let payload_out = dir.join("hook-payload");
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    let command = format!(
        "cp \"$COYOTE_HOOK_PAYLOAD_FILE\" '{payload}.tmp' && mv '{payload}.tmp' '{payload}'; \
         env > '{env}.tmp' && mv '{env}.tmp' '{env}'",
        payload = payload_out.display(),
        env = env_out.display()
    );
    write_config(
        sandbox,
        &format!(
            "model: fake:fake-model\n\
             stream: false\n\
             vault_password_file: '{vault_pass}'\n\
             clients:\n\
             \x20 - type: openai-compatible\n\
             \x20   name: fake\n\
             \x20   api_base: '{api_base}'\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: fake-model\n\
             \x20       max_input_tokens: 100000\n\
             save: false\n\
             workspace_instructions: false\n\
             memory: false\n\
             {hooks}",
            vault_pass = vault_pass.display(),
            api_base = fake.api_base(),
            hooks = hook("run.completed", "env-dump", &command),
        ),
    );
    let agent = dir.join("agents").join("probe");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("config.yaml"),
        "name: probe\n\
         description: a probe agent\n\
         version: 0.1.0\n\
         instructions: |\n\
         \x20 Do what the user asks.\n",
    )
    .unwrap();

    let output = succeed(
        sandbox,
        &[
            "--run",
            "--json",
            "--agent",
            "probe",
            "--run-label",
            "nightly",
            "say hi",
        ],
    );

    let submitted: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = submitted["id"].as_u64().unwrap();
    let env_dump = wait_for_file(&env_out, |_| true);
    let record = show(sandbox, id);
    assert_eq!(record["status"], "success", "{record}");
    let envs = parse_env(&env_dump);
    let id_text = id.to_string();
    let log_path = record["log_path"].as_str().unwrap();
    for (name, value) in [
        ("COYOTE_EVENT", "run.completed"),
        ("COYOTE_RUN_ID", id_text.as_str()),
        ("COYOTE_RUN_GROUP", "default"),
        ("COYOTE_RUN_LABEL", "nightly"),
        ("COYOTE_RUN_STATUS", "success"),
        ("COYOTE_RUN_PREVIOUS_STATUS", "running"),
        ("COYOTE_RUN_EXIT_CODE", "0"),
        ("COYOTE_RUN_AGENT", "probe"),
        ("COYOTE_RUN_LOG_PATH", log_path),
    ] {
        assert_eq!(envs.get(name), Some(&value), "{name} in:\n{env_dump}");
    }
    let duration = envs.get("COYOTE_RUN_DURATION_MS").copied();
    assert!(
        duration.is_some_and(|ms| ms.parse::<u64>().is_ok()),
        "COYOTE_RUN_DURATION_MS={duration:?}"
    );
    let payload: Value = serde_json::from_str(&fs::read_to_string(&payload_out).unwrap()).unwrap();
    assert_eq!(payload, record);
}

/// A hard-killed daemon leaves its running run behind as running in the
/// saved state. The next command starts a daemon that reports the run as
/// interrupted once, notes it in the run's log, and resumes only the groups
/// the restart paused.
#[test]
fn a_hard_killed_daemon_is_restarted_with_its_running_run_interrupted_and_its_groups_restored() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    let runs_dir = sandbox.runs_dir();
    let interrupted = sandbox.config_dir().join("interrupted");
    write_config(
        sandbox,
        &hook(
            "run.interrupted",
            "count",
            &format!("echo \"$COYOTE_RUN_ID\" >> '{}'", interrupted.display()),
        ),
    );
    succeed(sandbox, &[LIST_RUN_GROUPS]);
    succeed(sandbox, &["--run-group-add", "held"]);
    succeed(sandbox, &["--run-pause", "--run-group", "held"]);
    let pid_file = sandbox.config_dir().join("cut.pid");
    let wrapper_file = sandbox.config_dir().join("cut.wrapper");
    let sleeper = child_script(
        sandbox,
        "cut.sh",
        &format!(
            "echo $PPID > '{}'\necho $$ > '{}'\nsleep 60",
            wrapper_file.display(),
            pid_file.display()
        ),
    );
    let quick = child_script(sandbox, "quick.sh", "true");
    let cut = submit(sandbox, &sleeper, &[]);
    let pgid = child_pid(&pid_file);
    let _group = GroupGuard(pgid);
    let wrapper = child_pid(&wrapper_file);
    let behind = submit(sandbox, &quick, &[]);
    let held = submit(sandbox, &quick, &["--run-group", "held"]);
    assert_eq!(show(sandbox, behind)["status"], "queued");
    assert_eq!(show(sandbox, held)["status"], "queued");
    let old_pid = daemon_info_pid(&runs_dir).unwrap();

    // SAFETY: kill takes no pointers; the pid is the daemon this test started.
    unsafe { libc::kill(libc::pid_t::try_from(old_pid).unwrap(), libc::SIGKILL) };
    wait_until("the killed daemon to go", || !pid_alive(old_pid));
    // SAFETY: killpg only sends a signal to the orphaned child's own group.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    wait_until("the orphaned child to end", || !group_alive(pgid));
    // The wrapper exits on its own once its child is gone.
    wait_until("the orphaned wrapper to end", || {
        !pid_alive(u32::try_from(wrapper).unwrap())
    });

    let output = succeed(sandbox, &[LIST_RUN_GROUPS]);

    assert!(
        text(&output.stderr).starts_with("Started the runs daemon (pid "),
        "{}",
        describe(&output)
    );
    let new_pid = daemon_info_pid(&runs_dir).unwrap();
    assert_ne!(new_pid, old_pid);
    wait_for_file(&interrupted, |lines| !lines.is_empty());
    assert_eq!(show(sandbox, cut)["status"], "killed");
    let log_path = PathBuf::from(show(sandbox, cut)["log_path"].as_str().unwrap());
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(
        log.trim_end().ends_with("interrupted by daemon restart"),
        "{log}"
    );
    wait_until(&format!("run {behind} to succeed"), || {
        show(sandbox, behind)["status"] == "success"
    });
    assert_eq!(group_status(sandbox, "default"), "running");
    assert_eq!(group_status(sandbox, "held"), "paused");
    assert_eq!(show(sandbox, held)["status"], "queued");
    assert_eq!(
        fs::read_to_string(&interrupted).unwrap(),
        format!("{cut}\n"),
        "run.interrupted did not fire exactly once; daemon log:\n{}",
        daemon_log(sandbox)
    );
}

/// An edited hooks config applies to the next event; a broken one keeps the
/// hooks loaded before and is logged once.
#[test]
fn edited_hooks_apply_to_the_next_event_and_a_broken_config_keeps_the_previous_ones() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    let events = sandbox.config_dir().join("events");
    let appender = |name: &str| {
        hook(
            "run.completed",
            name,
            &format!("echo \"{name} $COYOTE_RUN_ID\" >> '{}'", events.display()),
        )
    };
    write_config(sandbox, &appender("first"));
    succeed(sandbox, &[LIST_RUN_GROUPS]);
    let quick = child_script(sandbox, "quick.sh", "true");
    let one = submit(sandbox, &quick, &[]);
    wait_for_file(&events, |lines| lines.contains(&format!("first {one}\n")));

    replace_config(sandbox, &appender("second"));
    let two = submit(sandbox, &quick, &[]);

    wait_for_file(&events, |lines| lines.contains(&format!("second {two}\n")));

    let pid_file = sandbox.config_dir().join("broken.pid");
    let gate = sandbox.config_dir().join("broken.gate");
    let gated = gated_child(sandbox, "broken.sh", &pid_file, &gate);
    let three = submit(sandbox, &gated, &[]);
    let pgid = child_pid(&pid_file);
    let _guard = GroupGuard(pgid);
    replace_config(sandbox, "hooks: [unclosed\n");
    wait_until("the daemon to report the broken hooks", || {
        daemon_log(sandbox).contains(KEPT_HOOKS)
    });

    fs::write(&gate, "").unwrap();

    let fired = wait_for_file(&events, |lines| {
        lines.contains(&format!("second {three}\n"))
    });
    assert_eq!(
        fired,
        format!("first {one}\nsecond {two}\nsecond {three}\n")
    );
    let log = daemon_log(sandbox);
    assert_eq!(
        log.lines().filter(|line| line.contains(KEPT_HOOKS)).count(),
        1,
        "{log}"
    );
    wait_until("the child's group to end", || !group_alive(pgid));
}
