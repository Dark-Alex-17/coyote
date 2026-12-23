//! The hidden `--runs-exec` wrapper run as a black box: it reads a run's
//! `meta.json` fixture, resolves the deferred env specs, runs the child and
//! timestamps its output, which is the run's log. No daemon is involved.
//! The child stand-ins and the hooks are sh scripts, so the file is
//! unix-only.
#![cfg(unix)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::{RunsSandbox, run_meta, write_run_meta};
use serde_json::{Value, json};

const RUN_ID: u64 = 7;
const RUN_DEADLINE: Duration = Duration::from_secs(120);
/// Hooks are fire-and-forget, so their output can land after the run exits.
const HOOK_DEADLINE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);
const KILL_GRACE_MS: u64 = 300;

/// Writes a config whose only model is served by `fake`, a `probe` agent
/// that may call the built-in user tools, and `config_extra` verbatim.
fn write_config(sandbox: &RunsSandbox, fake: &FakeLlm, config_extra: &str) {
    let dir = sandbox.config_dir();
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: fake:fake-model\n\
             function_calling_support: true\n\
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
             \x20       supports_function_calling: true\n\
             save: false\n\
             workspace_instructions: false\n\
             memory: false\n\
             {config_extra}",
            vault_pass = vault_pass.display(),
            api_base = fake.api_base(),
        ),
    )
    .unwrap();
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
}

/// A run's working dir inside the sandbox, resolved the way `pwd` prints it.
fn work_dir(sandbox: &RunsSandbox) -> PathBuf {
    let dir = sandbox.config_dir().join("work");
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// An executable sh script standing in for the run child.
fn child_script(sandbox: &RunsSandbox, name: &str, body: &str) -> PathBuf {
    let script = sandbox.config_dir().join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn record_dir(sandbox: &RunsSandbox) -> PathBuf {
    sandbox.runs_dir().join("records").join(RUN_ID.to_string())
}

/// `coyote` with `args`, in a session of its own, as part of run `RUN_ID`.
fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Command {
    let mut command = sandbox.command();
    command
        .args(args)
        .env("COYOTE_RUN_ID", RUN_ID.to_string())
        .env("COYOTE_JOB_KILL_GRACE_MS", KILL_GRACE_MS.to_string())
        // Loopback must not be sent through a host proxy.
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    common::pty::detached(&mut command);
    command
}

fn runs_exec(sandbox: &RunsSandbox) -> Command {
    coyote(sandbox, &["--runs-exec"])
}

/// Kills the session group of a process that outlives its test.
struct GroupGuard(i32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        // SAFETY: killpg only sends a signal; a group already gone is ESRCH.
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

fn finish(command: &mut Command) -> Output {
    let child = command.spawn().unwrap();
    let _guard = GroupGuard(child.id() as i32);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(child.wait_with_output()));
    let output = rx
        .recv_timeout(RUN_DEADLINE)
        .unwrap_or_else(|_| panic!("coyote outlived {RUN_DEADLINE:?}"));
    output.unwrap()
}

fn transcript(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The text after the `HH:MM:SS ` prefix, or `None` for a line without one.
fn unstamped(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let stamped = bytes.len() >= 9
        && [0, 1, 3, 4, 6, 7]
            .iter()
            .all(|&i| bytes[i].is_ascii_digit())
        && bytes[2] == b':'
        && bytes[5] == b':'
        && bytes[8] == b' ';
    stamped.then(|| &line[9..])
}

fn stdout_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn read_usage(sandbox: &RunsSandbox) -> Option<Value> {
    let text = fs::read_to_string(record_dir(sandbox).join("usage.json")).ok()?;
    Some(serde_json::from_str(&text).unwrap())
}

/// Variables `/bin/sh` sets on its own, whatever environment it starts in.
const SHELL_SET_VARS: [&str; 4] = ["PWD", "SHLVL", "_", "OLDPWD"];

/// Runs the wrapper over `meta` with a child that dumps its environment,
/// and returns the child's variables minus `SHELL_SET_VARS`.
fn child_env_of(sandbox: &RunsSandbox, meta: &Value) -> BTreeMap<String, String> {
    // The child of an empty-base run has no PATH, so env is named in full.
    let child = child_script(sandbox, "dump-env.sh", "/usr/bin/env");
    write_run_meta(&sandbox.runs_dir(), RUN_ID, meta);

    let output = finish(
        runs_exec(sandbox)
            .env("COYOTE_RUNS_CHILD_EXE", &child)
            .env("MODE", "fast")
            .env("SENTINEL", "leaked"),
    );

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    stdout_lines(&output)
        .iter()
        .filter_map(|line| unstamped(line)?.split_once('='))
        .filter(|(name, _)| !SHELL_SET_VARS.contains(name))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn confirm_then_text(text: &str) -> FakeLlm {
    FakeLlm::start(vec![
        Reply::ToolCall {
            name: "user__confirm".to_string(),
            arguments: r#"{"question":"Deploy to production?"}"#.to_string(),
        },
        Reply::Text(text.to_string()),
    ])
}

#[test]
fn the_run_log_carries_timestamped_narration_and_text_and_the_usage_counts_the_tool_call() {
    let sandbox = RunsSandbox::new("cache");
    let fake = confirm_then_text("all deployed");
    write_config(&sandbox, &fake, "");
    let meta = run_meta(
        &["--agent", "probe", "Ask me before deploying"],
        &work_dir(&sandbox),
    );
    write_run_meta(&sandbox.runs_dir(), RUN_ID, &meta);

    let output = finish(&mut runs_exec(&sandbox));

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    assert_eq!(fake.served(), 2, "{text}");
    let lines = stdout_lines(&output);
    assert!(
        lines.iter().all(|line| unstamped(line).is_some()),
        "every log line is stamped:\n{text}"
    );
    assert!(
        lines
            .iter()
            .filter_map(|line| unstamped(line))
            .any(|line| line.starts_with("Call user__confirm ")),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .filter_map(|line| unstamped(line))
            .any(|line| line == "all deployed"),
        "{text}"
    );
    let usage = read_usage(&sandbox).unwrap_or_else(|| panic!("no usage.json\n{text}"));
    assert_eq!(usage["tool_calls"], json!(1), "{usage}");
    assert!(
        usage["turns"].as_u64().is_some_and(|turns| turns >= 1),
        "{usage}"
    );
    assert!(
        !record_dir(&sandbox).join("child.pgid").exists(),
        "child.pgid is removed when the run ends"
    );
}

#[test]
fn a_nested_coyote_in_a_run_neither_narrates_nor_writes_usage() {
    let sandbox = RunsSandbox::new("cache");
    let fake = confirm_then_text("nested done");
    write_config(&sandbox, &fake, "");
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["unused"], &work_dir(&sandbox)),
    );

    let output = finish(&mut coyote(
        &sandbox,
        &["--headless", "--agent", "probe", "Ask me before deploying"],
    ));

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    assert_eq!(fake.served(), 2, "{text}");
    assert!(text.contains("nested done"), "{text}");
    assert!(!text.contains("Call user__confirm"), "{text}");
    assert_eq!(read_usage(&sandbox), None, "{text}");
}

#[test]
fn a_missing_vault_secret_fails_the_run_before_the_child_starts() {
    let sandbox = RunsSandbox::new("cache");
    let fake = FakeLlm::start(vec![]);
    write_config(&sandbox, &fake, "");
    let marker = sandbox.config_dir().join("child-ran");
    let child = child_script(
        &sandbox,
        "marker.sh",
        &format!("touch '{}'", marker.display()),
    );
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env"]["deferred"] = json!(["GH_TOKEN=vault:runs_exec_missing_secret"]);
    write_run_meta(&sandbox.runs_dir(), RUN_ID, &meta);

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    let text = transcript(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors: Vec<&str> = stderr.lines().collect();
    assert_eq!(errors.len(), 1, "{text}");
    assert!(
        errors[0].starts_with("error: could not resolve GH_TOKEN: "),
        "{text}"
    );
    assert!(!marker.exists(), "the child must not start\n{text}");
}

#[test]
fn a_cmd_spec_sets_the_variable_for_the_child() {
    let sandbox = RunsSandbox::new("cache");
    let fake = FakeLlm::start(vec![Reply::Text("spec done".to_string())]);
    let captured = sandbox.config_dir().join("captured-x");
    let hooks = format!(
        "hooks:\n\
         \x20 turn.started:\n\
         \x20   - name: capture\n\
         \x20     command: 'printf %s \"$X\" > \"{}\"'\n",
        captured.display()
    );
    write_config(&sandbox, &fake, &hooks);
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env"]["deferred"] = json!(["X=cmd:echo hi"]);
    write_run_meta(&sandbox.runs_dir(), RUN_ID, &meta);

    let output = finish(&mut runs_exec(&sandbox));

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    let deadline = Instant::now() + HOOK_DEADLINE;
    while !captured.exists() && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    assert_eq!(
        fs::read_to_string(&captured).ok().as_deref(),
        Some("hi"),
        "{text}"
    );
}

#[test]
fn an_empty_base_child_gets_only_its_literals_deferred_values_and_the_run_locators() {
    let sandbox = RunsSandbox::new("cache");
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env_base"] = json!("empty");
    meta["env"]["literal_names"] = json!(["MODE"]);
    meta["env"]["deferred"] = json!(["TOKEN=cmd:echo resolved"]);

    let env = child_env_of(&sandbox, &meta);

    let names: BTreeSet<&str> = env.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "COYOTE_CACHE_DIR",
            "COYOTE_CONFIG_DIR",
            "COYOTE_RUN_ID",
            "MODE",
            "TOKEN",
        ]),
        "{env:?}"
    );
    assert_eq!(env["MODE"], "fast");
    assert_eq!(env["TOKEN"], "resolved");
    assert_eq!(env["COYOTE_RUN_ID"], RUN_ID.to_string());
    assert_eq!(
        env["COYOTE_CACHE_DIR"],
        sandbox.cache_dir().to_str().unwrap()
    );
    assert_eq!(
        env["COYOTE_CONFIG_DIR"],
        sandbox.config_dir().to_str().unwrap()
    );
}

#[test]
fn a_submitter_base_child_inherits_the_wrapper_environment() {
    let sandbox = RunsSandbox::new("cache");
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env"]["deferred"] = json!(["TOKEN=cmd:echo resolved"]);

    let env = child_env_of(&sandbox, &meta);

    assert_eq!(
        env.get("SENTINEL").map(String::as_str),
        Some("leaked"),
        "{env:?}"
    );
    assert_eq!(env.get("MODE").map(String::as_str), Some("fast"), "{env:?}");
    assert_eq!(
        env.get("TOKEN").map(String::as_str),
        Some("resolved"),
        "{env:?}"
    );
    assert!(env.contains_key("HOME"), "{env:?}");
}

/// The fixture `write_run_meta` writes is the shape the wrapper reads: the
/// child gets the fixture's argv after the run flags, runs in its cwd, and
/// reads the stored stdin; each of its lines is stamped and its exit code
/// is the wrapper's.
#[test]
fn the_wrapper_runs_the_fixture_argv_in_its_cwd_with_the_stored_stdin() {
    let sandbox = RunsSandbox::new("cache");
    let cwd = work_dir(&sandbox);
    let child = child_script(
        &sandbox,
        "echo.sh",
        "echo \"args: $*\"\necho \"cwd: $(pwd)\"\ncat\nexit 3",
    );
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["--agent", "probe", "say hi"], &cwd),
    );
    fs::write(record_dir(&sandbox).join("stdin"), "line one\nline two").unwrap();

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    let text = transcript(&output);
    assert_eq!(output.status.code(), Some(3), "{text}");
    let lines: Vec<String> = stdout_lines(&output)
        .iter()
        .map(|line| {
            unstamped(line)
                .unwrap_or_else(|| panic!("unstamped line {line:?}\n{text}"))
                .to_string()
        })
        .collect();
    assert_eq!(
        lines,
        [
            format!("args: --headless --runs-child-of {RUN_ID} --agent probe say hi"),
            format!("cwd: {}", cwd.display()),
            "line one".to_string(),
            "line two".to_string(),
        ],
        "{text}"
    );
}

#[test]
fn a_child_killed_by_a_signal_is_reported_as_128_plus_the_signal() {
    let sandbox = RunsSandbox::new("cache");
    let child = child_script(&sandbox, "suicide.sh", "kill -KILL $$");
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["hello"], &work_dir(&sandbox)),
    );

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    assert_eq!(
        output.status.code(),
        Some(128 + 9),
        "{}",
        transcript(&output)
    );
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL);
    }
    true
}

#[test]
fn sigterm_stops_a_child_that_ignores_it_and_exits_143() {
    let sandbox = RunsSandbox::new("cache");
    let child = child_script(
        &sandbox,
        "stubborn.sh",
        "trap '' TERM\necho ready\nsleep 60",
    );
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["hello"], &work_dir(&sandbox)),
    );
    let pgid_file = record_dir(&sandbox).join("child.pgid");

    let mut wrapper: Child = runs_exec(&sandbox)
        .env("COYOTE_RUNS_CHILD_EXE", &child)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _wrapper_group = GroupGuard(wrapper.id() as i32);
    assert!(
        wait_until(Instant::now() + RUN_DEADLINE, || pgid_file.exists()),
        "child.pgid never appeared"
    );
    let pgid: i32 = fs::read_to_string(&pgid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _child_group = GroupGuard(pgid);
    assert!(group_alive(pgid), "the child's group runs");
    assert_ne!(
        pgid,
        wrapper.id() as i32,
        "the child has a group of its own"
    );

    // SAFETY: kill only sends a signal; the wrapper is our unreaped child.
    unsafe { libc::kill(wrapper.id() as i32, libc::SIGTERM) };
    let signalled = Instant::now();
    let limit = Duration::from_millis(KILL_GRACE_MS) + Duration::from_secs(2);
    let mut status = None;
    wait_until(signalled + limit, || {
        status = wrapper.try_wait().unwrap();
        status.is_some()
    });

    let status = status.unwrap_or_else(|| panic!("the wrapper outlived {limit:?} after SIGTERM"));
    assert_eq!(status.code(), Some(143), "{status:?} {:?}", status.signal());
    assert!(
        wait_until(Instant::now() + Duration::from_secs(2), || !group_alive(
            pgid
        )),
        "a process of the child's group survived"
    );
    assert!(!pgid_file.exists(), "child.pgid is removed after the stop");
}

/// The child's stderr is part of the run log too: every line of it is
/// stamped, including each line of one multi-line write.
#[test]
fn every_stderr_line_of_the_child_is_stamped() {
    let sandbox = RunsSandbox::new("cache");
    let child = child_script(
        &sandbox,
        "stderr.sh",
        "printf 'err one\\nerr two\\nerr three\\n' >&2\nprintf 'out one\\nout two\\n'",
    );
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["hello"], &work_dir(&sandbox)),
    );

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    let unstamp_all = |bytes: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(|line| {
                unstamped(line)
                    .unwrap_or_else(|| panic!("unstamped line {line:?}\n{text}"))
                    .to_string()
            })
            .collect()
    };
    assert_eq!(
        unstamp_all(&output.stderr),
        ["err one", "err two", "err three"],
        "{text}"
    );
    assert_eq!(
        unstamp_all(&output.stdout),
        ["out one", "out two"],
        "{text}"
    );
}

/// A `cmd:` spec that fails is an unresolvable variable like a missing
/// vault secret: one error line naming the key, exit 1, no child.
#[test]
fn a_failing_cmd_spec_fails_the_run_before_the_child_starts() {
    let sandbox = RunsSandbox::new("cache");
    let marker = sandbox.config_dir().join("child-ran");
    let child = child_script(
        &sandbox,
        "marker.sh",
        &format!("touch '{}'", marker.display()),
    );
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env"]["deferred"] = json!(["TOKEN=cmd:exit 7"]);
    write_run_meta(&sandbox.runs_dir(), RUN_ID, &meta);

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    let text = transcript(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors: Vec<&str> = stderr.lines().collect();
    assert_eq!(errors.len(), 1, "{text}");
    assert!(
        errors[0].starts_with("error: could not resolve TOKEN: "),
        "{text}"
    );
    assert!(!marker.exists(), "the child must not start\n{text}");
}

/// Resolved env values reach the child but never the run log.
#[test]
fn a_resolved_cmd_value_is_not_written_to_the_run_log() {
    let sandbox = RunsSandbox::new("cache");
    let child = child_script(&sandbox, "quiet.sh", "echo child ran");
    let mut meta = run_meta(&["hello"], &work_dir(&sandbox));
    meta["env"]["deferred"] = json!(["SECRET=cmd:echo s3cr3t-value-zz"]);
    write_run_meta(&sandbox.runs_dir(), RUN_ID, &meta);

    let output = finish(runs_exec(&sandbox).env("COYOTE_RUNS_CHILD_EXE", &child));

    let text = transcript(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("child ran"), "{text}");
    assert!(!text.contains("s3cr3t-value-zz"), "{text}");
}

/// SIGINT is trapped like SIGTERM: the child is stopped and the wrapper
/// exits 143.
#[test]
fn sigint_stops_the_child_and_exits_143() {
    let sandbox = RunsSandbox::new("cache");
    let child = child_script(&sandbox, "sleeper.sh", "sleep 60");
    write_run_meta(
        &sandbox.runs_dir(),
        RUN_ID,
        &run_meta(&["hello"], &work_dir(&sandbox)),
    );
    let pgid_file = record_dir(&sandbox).join("child.pgid");

    let mut wrapper: Child = runs_exec(&sandbox)
        .env("COYOTE_RUNS_CHILD_EXE", &child)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _wrapper_group = GroupGuard(wrapper.id() as i32);
    assert!(
        wait_until(Instant::now() + RUN_DEADLINE, || pgid_file.exists()),
        "child.pgid never appeared"
    );
    let pgid: i32 = fs::read_to_string(&pgid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _child_group = GroupGuard(pgid);

    // SAFETY: kill only sends a signal; the wrapper is our unreaped child.
    unsafe { libc::kill(wrapper.id() as i32, libc::SIGINT) };
    let limit = Duration::from_millis(KILL_GRACE_MS) + Duration::from_secs(2);
    let mut status = None;
    wait_until(Instant::now() + limit, || {
        status = wrapper.try_wait().unwrap();
        status.is_some()
    });

    let status = status.unwrap_or_else(|| panic!("the wrapper outlived {limit:?} after SIGINT"));
    assert_eq!(status.code(), Some(143), "{status:?} {:?}", status.signal());
    assert!(
        wait_until(Instant::now() + Duration::from_secs(2), || !group_alive(
            pgid
        )),
        "a process of the child's group survived"
    );
    assert!(!pgid_file.exists(), "child.pgid is removed after the stop");
}
