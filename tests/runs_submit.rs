//! `coyote --run` against a real runs daemon: what a submit prints, what it
//! stores under `runs/`, what it refuses, and what the run child gets. The
//! run child stand-ins are sh scripts, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::{AutostartSandbox, RunsSandbox};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const RUN_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);
const RUNS_FLAGS: [&str; 29] = [
    "--run",
    "--run-group",
    "--run-label",
    "--run-after",
    "--run-delay",
    "--run-stashed",
    "--run-immediate",
    "--run-env",
    "--run-cwd",
    "--run-priority",
    "--list-runs",
    "--list-run-groups",
    "--run-all",
    "--run-show",
    "--run-log",
    "--run-lines",
    "--run-follow",
    "--run-wait",
    "--run-start",
    "--run-pause",
    "--run-kill",
    "--run-rerun",
    "--run-remove",
    "--run-stash",
    "--run-enqueue",
    "--run-clean",
    "--run-group-add",
    "--run-group-remove",
    "--run-parallel",
];

/// `coyote <args>` in `sandbox`, with `stdin` piped in (nothing when
/// `None`) and the run child replaced by `child` when given.
fn coyote(
    sandbox: &RunsSandbox,
    args: &[&str],
    stdin: Option<&[u8]>,
    child: Option<&Path>,
) -> Output {
    let mut command = sandbox.command();
    command
        .args(args)
        // Loopback must not be sent through a host proxy.
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(child) = child {
        command.env(CHILD_EXE_ENV, child);
    }
    let mut process = command.spawn().unwrap();
    if let Some(input) = stdin {
        process.stdin.take().unwrap().write_all(input).unwrap();
    }
    process.wait_with_output().unwrap()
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

/// Starts the sandbox's daemon, so later invocations print nothing about it.
fn start_daemon(sandbox: &RunsSandbox) {
    let output = coyote(sandbox, &["--list-run-groups"], None, None);
    assert!(output.status.success(), "{}", describe(&output));
}

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A child that waits for `gate` to exist and then appends a line to
/// `done`, so a run killed on the way never writes it.
fn gated_child(sandbox: &RunsSandbox, gate: &Path, done: &Path) -> PathBuf {
    child_script(
        sandbox,
        "gated.sh",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\necho done >> '{}'",
            gate.display(),
            done.display()
        ),
    )
}

fn default_group(sandbox: &RunsSandbox) -> Value {
    let output = coyote(sandbox, &["--list-run-groups", "--json"], None, None);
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

fn wait_for_default_group(sandbox: &RunsSandbox, what: &str, ready: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + RUN_DEADLINE;
    loop {
        let group = default_group(sandbox);
        if ready(&group) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {group}"
        );
        thread::sleep(POLL);
    }
}

fn wait_for_finished(sandbox: &RunsSandbox, count: u64) {
    wait_for_default_group(sandbox, &format!("{count} finished runs"), |group| {
        group["finished"] == count
    });
}

fn record_dir(sandbox: &RunsSandbox, id: u64) -> PathBuf {
    sandbox.runs_dir().join("records").join(id.to_string())
}

fn read_meta(sandbox: &RunsSandbox, id: u64) -> Value {
    let text = fs::read_to_string(record_dir(sandbox, id).join("meta.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// A dir inside the sandbox, resolved the way the binary's current dir
/// reads it.
fn work_dir(sandbox: &RunsSandbox) -> PathBuf {
    let dir = sandbox.config_dir().join("work");
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// True when `line` starts with an `HH:MM:SS ` stamp.
fn stamped(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.len() >= 9
        && [0, 1, 3, 4, 6, 7]
            .iter()
            .all(|&i| bytes[i].is_ascii_digit())
        && bytes[2] == b':'
        && bytes[5] == b':'
        && bytes[8] == b' '
}

#[test]
fn a_submit_prints_the_queued_line_with_the_running_count_and_the_runs_ahead() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let done = sandbox.config_dir().join("done");
    let child = gated_child(sandbox, &gate, &done);
    let submit = |args: &[&str]| coyote(sandbox, args, None, Some(child.as_path()));

    let first = submit(&["--run", "--run-label", "demo", "-a", "probe", "review it"]);

    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));
    let line = text(&first.stdout);
    assert!(
        [
            "Queued run 1 in group default (0/1 running)\n",
            "Queued run 1 in group default (1/1 running)\n"
        ]
        .contains(&line.as_str()),
        "{}",
        describe(&first)
    );
    wait_for_default_group(sandbox, "the first run to start", |group| {
        group["running"] == 1
    });

    let second = submit(&["--run", "second"]);
    let third = submit(&["--run", "third"]);

    assert_eq!(second.status.code(), Some(0), "{}", describe(&second));
    assert_eq!(
        text(&second.stdout),
        "Queued run 2 in group default (1/1 running)\n"
    );
    assert_eq!(third.status.code(), Some(0), "{}", describe(&third));
    assert_eq!(
        text(&third.stdout),
        "Queued run 3 in group default (1/1 running, 1 ahead)\n"
    );
    fs::write(&gate, "").unwrap();
    wait_for_finished(sandbox, 3);
}

#[test]
fn a_submit_under_json_prints_only_the_run_record() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();

    let output = coyote(
        sandbox,
        &[
            "--run",
            "--json",
            "--run-stashed",
            "--run-label",
            "demo",
            "-a",
            "probe",
            "review it",
        ],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = text(&output.stdout);
    assert_eq!(stdout.lines().count(), 1, "{}", describe(&output));
    let record: Value = serde_json::from_str(&stdout).unwrap();
    let mut keys: Vec<&str> = record
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = [
        "id",
        "group",
        "label",
        "status",
        "exit_code",
        "agent",
        "model",
        "cwd",
        "prompt",
        "argv",
        "env",
        "after",
        "rerun_of",
        "priority",
        "created_at",
        "started_at",
        "ended_at",
        "usage",
        "log_path",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    assert_eq!(record["id"], 1);
    assert_eq!(record["group"], "default");
    assert_eq!(record["label"], "demo");
    assert_eq!(record["status"], "stashed");
    assert_eq!(record["agent"], "probe");
    assert_eq!(record["prompt"], "review it");
    assert_eq!(
        record["argv"],
        serde_json::json!(["-a", "probe", "review it"])
    );
}

#[test]
fn a_submit_to_a_missing_group_fails_and_queues_nothing() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);

    let output = coyote(
        sandbox,
        &["--run", "--run-group", "nosuch", "x"],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert_eq!(
        text(&output.stderr),
        "error: no run group nosuch (create it with --run-group-add nosuch)\n"
    );
    assert!(!sandbox.runs_dir().join("records").exists());
    assert_eq!(default_group(sandbox)["queued"], 0);
}

#[test]
fn a_submit_after_a_known_and_an_unknown_run_fails_and_queues_nothing_more() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let first = coyote(sandbox, &["--run", "--run-stashed", "first"], None, None);
    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));

    let output = coyote(
        sandbox,
        &["--run", "--run-after", "1,99", "second"],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        text(&output.stderr).starts_with("error: no run 99 ("),
        "{}",
        describe(&output)
    );
    assert!(!record_dir(sandbox, 2).exists());
    let next = coyote(
        sandbox,
        &["--run", "--json", "--run-stashed", "third"],
        None,
        None,
    );
    assert_eq!(next.status.code(), Some(0), "{}", describe(&next));
    let record: Value = serde_json::from_slice(&next.stdout).unwrap();
    assert_eq!(record["id"], 2, "the refused submit used up an id");
}

#[test]
fn a_submit_modifier_without_run_or_a_bad_value_is_rejected_by_clap() {
    let sandbox = RunsSandbox::new("cache");

    for args in [
        &["--run-label", "demo", "x"][..],
        &["--run-delay", "10m", "x"],
        &["--run", "--run-priority", "high", "x"],
        &["--run", "--run-after", "first", "x"],
    ] {
        let output = coyote(&sandbox, args, None, None);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}\n{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}\n{}", describe(&output));
        assert!(
            text(&output.stderr).starts_with("error: "),
            "{args:?}\n{}",
            describe(&output)
        );
    }
    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn a_submit_after_an_unknown_run_fails_and_queues_nothing() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);

    let output = coyote(sandbox, &["--run", "--run-after", "3", "x"], None, None);

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(
        text(&output.stderr).starts_with("error: no run 3 ("),
        "{}",
        describe(&output)
    );
    assert!(!sandbox.runs_dir().join("records").exists());
    assert_eq!(default_group(sandbox)["queued"], 0);
}

#[test]
fn a_deferred_run_env_stores_only_its_spec() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let child = child_script(sandbox, "quiet.sh", "exit 0");
    // The spec never spells the value its command prints.
    let value = "s3crt0ken";
    let spec = "GH_TOKEN=cmd:printf 's3cr%s' 't0ken'";

    let output = coyote(
        sandbox,
        &["--run", "--run-env", spec, "x"],
        None,
        Some(child.as_path()),
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(!text(&output.stdout).contains(value));
    assert!(!text(&output.stderr).contains(value));
    wait_for_finished(sandbox, 1);
    assert_eq!(
        read_meta(sandbox, 1)["env"]["deferred"],
        serde_json::json!([spec])
    );
    let mut files = Vec::new();
    files_under(&sandbox.runs_dir(), &mut files);
    for file in files {
        let Ok(bytes) = fs::read(&file) else {
            continue;
        };
        assert!(
            !text(&bytes).contains(value),
            "{} holds the value",
            file.display()
        );
    }
}

#[test]
fn a_file_argument_is_stored_as_an_absolute_path() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let work = work_dir(sandbox);

    let output = sandbox
        .command()
        .args(["--run", "--run-stashed", "-f", "notes.md", "go"])
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let meta = read_meta(sandbox, 1);
    let notes = work.join("notes.md").display().to_string();
    assert_eq!(meta["argv"], serde_json::json!(["-f", notes, "go"]));
    assert_eq!(meta["cwd"], work.display().to_string());
}

#[test]
fn piped_input_is_stored_once_and_the_run_child_reads_it_once() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let captured = sandbox.config_dir().join("captured");
    let child = child_script(
        sandbox,
        "capture.sh",
        &format!("cat > '{}'", captured.display()),
    );
    let input = b"hi \"there\"\nsecond line\n";

    let output = coyote(sandbox, &["--run", "x"], Some(input), Some(child.as_path()));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(
        fs::read(record_dir(sandbox, 1).join("stdin")).unwrap(),
        input
    );
    wait_for_finished(sandbox, 1);
    assert_eq!(fs::read(&captured).unwrap(), input);
}

#[test]
fn a_delayed_run_is_waiting() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();

    let output = coyote(
        sandbox,
        &["--run", "--json", "--run-delay", "10m", "x"],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(record["status"], "waiting");
}

#[test]
fn a_submit_without_a_prompt_fails_like_headless_does() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["--run", "-a", "probe"], None, None);
    let headless = coyote(&sandbox, &["--headless", "-a", "probe"], None, None);

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert_eq!(
        output.status.code(),
        headless.status.code(),
        "{}\n{}",
        describe(&output),
        describe(&headless)
    );
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert_eq!(
        text(&output.stderr),
        "error: --run requires a prompt argument; REPL mode is not supported\n",
        "{}",
        describe(&output)
    );
    assert_eq!(
        text(&output.stderr).replace("error: --run", "Error: --headless"),
        text(&headless.stderr),
    );
    assert!(!sandbox.runs_dir().join("daemon.json").exists());
}

#[test]
fn help_lists_every_runs_flag_under_the_runs_heading() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["--help"], None, None);

    assert!(output.status.success(), "{}", describe(&output));
    let help = text(&output.stdout);
    let mut heading = "";
    let mut headings = Vec::new();
    for line in help.lines() {
        if !line.starts_with(' ') && line.ends_with(':') {
            heading = line;
        }
        headings.push((heading, line.trim_start()));
    }
    for flag in RUNS_FLAGS {
        let defined: Vec<&str> = headings
            .iter()
            .filter(|(_, line)| {
                line.strip_prefix(flag)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '[', '<']))
            })
            .map(|(heading, _)| *heading)
            .collect();
        assert_eq!(defined, ["Runs:"], "{flag}\n{help}");
    }
}

#[test]
fn two_action_flags_together_are_rejected() {
    let sandbox = RunsSandbox::new("cache");

    for args in [
        &["--run-kill", "1", "--run-remove", "2"][..],
        &["--list-runs", "--run-show", "1"],
        &["--run", "--list-run-groups", "x"],
    ] {
        let output = coyote(&sandbox, args, None, None);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}\n{}",
            describe(&output)
        );
        assert!(
            text(&output.stderr).contains("cannot be used with"),
            "{args:?}\n{}",
            describe(&output)
        );
    }
    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn a_submitted_run_writes_a_timestamped_log() {
    let fake = FakeLlm::start(vec![Reply::Text("All done.".to_string())]);
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    fs::write(
        sandbox.config_dir().join("config.yaml"),
        format!(
            "model: fake:fake-model\n\
             stream: false\n\
             clients:\n\
             \x20 - type: openai-compatible\n\
             \x20   name: fake\n\
             \x20   api_base: '{}'\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: fake-model\n\
             \x20       max_input_tokens: 100000\n\
             save: false\n\
             workspace_instructions: false\n\
             memory: false\n",
            fake.api_base()
        ),
    )
    .unwrap();

    let output = coyote(sandbox, &["--run", "--json", "say hi"], None, None);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    wait_for_finished(sandbox, 1);
    let log = fs::read_to_string(record["log_path"].as_str().unwrap()).unwrap();
    let lines: Vec<&str> = log.lines().filter(|line| !line.is_empty()).collect();
    assert!(!lines.is_empty(), "the log is empty");
    assert!(lines.iter().all(|line| stamped(line)), "{log}");
}

/// Submits and listings race to replace an idle daemon from another
/// version; every submitted run still runs to its end.
#[test]
fn a_run_submitted_while_an_outdated_idle_daemon_is_replaced_is_never_killed() {
    const SUBMITS: usize = 4;
    let mut autostart = AutostartSandbox::new("cache");
    let runs_dir = autostart.sandbox().runs_dir();
    start_daemon(autostart.sandbox());
    let old_pid = common::runs::daemon_info_pid(&runs_dir).unwrap();
    autostart.watch(old_pid);
    fs::write(
        runs_dir.join("daemon.json"),
        format!("{{\"pid\": {old_pid}, \"version\": \"0.0.1-older\"}}"),
    )
    .unwrap();
    let sandbox = autostart.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let done = sandbox.config_dir().join("done");
    let child = gated_child(sandbox, &gate, &done);

    let outputs: Vec<Output> = thread::scope(|scope| {
        let handles: Vec<_> = (0..SUBMITS)
            .flat_map(|_| {
                [
                    scope.spawn(|| coyote(sandbox, &["--run", "x"], None, Some(child.as_path()))),
                    scope.spawn(|| coyote(sandbox, &["--list-run-groups"], None, None)),
                ]
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });

    for output in &outputs {
        assert!(output.status.success(), "{}", describe(output));
    }
    fs::write(&gate, "").unwrap();
    wait_for_finished(sandbox, SUBMITS as u64);
    assert_eq!(
        fs::read_to_string(&done).unwrap().lines().count(),
        SUBMITS,
        "a run was killed"
    );
}

/// The temp dir of a sandbox whose cache dir is too long for a socket, so
/// the socket falls back to `<tmp>/coyote-runs-<uid>`.
fn long_cache_dir_sandbox() -> (AutostartSandbox, PathBuf, PathBuf) {
    let sandbox = AutostartSandbox::new(&"long-cache-dir-".repeat(7));
    let tmp = sandbox.sandbox().cache_dir().parent().unwrap().join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let fallback_dir = tmp.join(format!("coyote-runs-{uid}"));
    (sandbox, tmp, fallback_dir)
}

#[test]
fn a_refused_socket_dir_fails_the_submit_without_starting_a_daemon() {
    let (sandbox, tmp, fallback_dir) = long_cache_dir_sandbox();
    fs::create_dir_all(&fallback_dir).unwrap();
    fs::set_permissions(&fallback_dir, fs::Permissions::from_mode(0o777)).unwrap();

    let output = sandbox
        .sandbox()
        .command()
        .args(["--run", "x"])
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("Refusing the runs socket dir"),
        "{}",
        describe(&output)
    );
    assert!(!stderr.contains("Started the runs daemon"), "{stderr}");
    let runs_dir = sandbox.sandbox().runs_dir();
    assert!(!runs_dir.join("daemon.json").exists());
    assert!(!runs_dir.join("records").exists());
}

#[test]
fn a_missing_socket_dir_is_no_refusal() {
    let (sandbox, tmp, fallback_dir) = long_cache_dir_sandbox();

    let output = sandbox
        .sandbox()
        .command()
        .args(["--run", "--run-stashed", "x"])
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(fallback_dir.is_dir());
    assert_eq!(
        text(&output.stdout),
        "Queued run 1 in group default (0/1 running)\n"
    );
}

#[test]
fn a_clock_time_or_a_date_time_delay_is_waiting() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();

    for delay in ["22:00", "2099-12-15T09:00"] {
        let output = coyote(
            sandbox,
            &["--run", "--json", "--run-delay", delay, "x"],
            None,
            None,
        );

        assert_eq!(
            output.status.code(),
            Some(0),
            "{delay}\n{}",
            describe(&output)
        );
        let record: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(record["status"], "waiting", "{delay}");
    }
}

#[test]
fn an_unparsable_delay_fails_and_queues_nothing() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();

    let output = coyote(
        sandbox,
        &["--run", "--run-delay", "whenever", "x"],
        None,
        None,
    );

    assert_ne!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(!text(&output.stderr).is_empty(), "{}", describe(&output));
    assert!(!sandbox.runs_dir().join("records").exists());
}

#[test]
fn every_run_flag_and_json_are_stripped_from_the_stored_argv() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let work = work_dir(sandbox);
    let first = coyote(sandbox, &["--run", "--run-stashed", "first"], None, None);
    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));
    let prompt = "line one\n  \"double\" 'single' $HOME `tick` \\back\n";
    let work_arg = work.display().to_string();

    let output = coyote(
        sandbox,
        &[
            "--run",
            "--json",
            "--run-stashed",
            "--run-group",
            "default",
            "--run-label=demo",
            "--run-after",
            "1",
            "--run-priority",
            "3",
            "--run-env",
            "FOO=bar",
            "--run-cwd",
            &work_arg,
            "-a",
            "probe",
            prompt,
        ],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(record["id"], 2);
    assert_eq!(record["label"], "demo");
    assert_eq!(record["prompt"], prompt);
    let meta = read_meta(sandbox, 2);
    assert_eq!(meta["argv"], serde_json::json!(["-a", "probe", prompt]));
    assert_eq!(meta["cwd"], work_arg);
}

#[test]
fn a_submit_after_a_known_run_records_the_dependency() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    let first = coyote(sandbox, &["--run", "--run-stashed", "first"], None, None);
    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));

    let output = coyote(
        sandbox,
        &[
            "--run",
            "--json",
            "--run-stashed",
            "--run-after",
            "1",
            "second",
        ],
        None,
        None,
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(record["id"], 2);
    assert_eq!(record["after"], serde_json::json!([1]));
    assert_eq!(record["argv"], serde_json::json!(["second"]));
}

#[test]
fn a_malformed_run_env_or_a_missing_run_cwd_fails_and_queues_nothing() {
    let sandbox = AutostartSandbox::new("cache");
    let sandbox = sandbox.sandbox();
    start_daemon(sandbox);
    let missing = sandbox.config_dir().join("no-such-dir");
    let missing = missing.display().to_string();

    for args in [
        &["--run", "--run-env", "NOEQUALS", "x"][..],
        &["--run", "--run-cwd", &missing, "x"],
    ] {
        let output = coyote(sandbox, args, None, None);

        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}\n{}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}\n{}", describe(&output));
        assert!(
            text(&output.stderr).starts_with("error: "),
            "{args:?}\n{}",
            describe(&output)
        );
    }
    assert!(!sandbox.runs_dir().join("records").exists());
    assert_eq!(default_group(sandbox)["queued"], 0);
}
