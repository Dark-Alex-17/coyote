//! Black-box coverage of the hidden `--worker-run` flag: the probe prints the protocol
//! version and touches no state, the launch stage leaves an outcome and the run's usage,
//! a malformed worker-run argv fails before clap, the flag stays out of help and
//! completion, and a queued invocation may not carry it.

mod support;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

use support::bin::{Dirs, coyote_command};

const BOX: &str = "coyote-work-0123456789abcdef01234567";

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
            "coyote-worker-run-{label}-{}-{unique}",
            process::id()
        ));
        for dir in ["config", "cache", "home", "tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }

    fn dirs(&self) -> Dirs {
        Dirs {
            config: self.root.join("config"),
            cache: self.root.join("cache"),
            home: self.root.join("home"),
            temp: self.root.join("tmp"),
        }
    }

    fn command(&self) -> Command {
        let mut command = coyote_command(&self.dirs());
        command.env("NO_COLOR", "1").stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn run_in(&self, cwd: &Path, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = self
            .command()
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A child that fails before reading all of stdin closes the pipe; its own
        // output is the failure worth reporting.
        if let Err(err) = child.stdin.take().unwrap().write_all(stdin) {
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        }
        child.wait_with_output().unwrap()
    }

    fn assert_state_dirs_empty(&self, output: &Output) {
        let dirs = self.dirs();
        for dir in [dirs.config, dirs.cache] {
            assert_eq!(entries(&dir), Vec::<PathBuf>::new(), "{}", describe(output));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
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

#[test]
fn worker_run_probe_prints_the_protocol_version_and_leaves_the_state_dirs_empty() {
    let sandbox = Sandbox::new("probe");
    for args in [
        &["--worker-run=probe"][..],
        &["--headless", "--runs-child-of", "7", "--worker-run=probe"],
    ] {
        let output = sandbox.run(args);

        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        assert_eq!(text(&output.stdout), "1\n", "{}", describe(&output));
        assert_eq!(text(&output.stderr), "", "{}", describe(&output));
        sandbox.assert_state_dirs_empty(&output);
    }
}

#[test]
fn a_malformed_worker_run_argv_fails_naming_the_problem_before_clap() {
    let sandbox = Sandbox::new("malformed");
    for (args, reason) in [
        (
            &["--worker-run=bogus", "--worker-task", "t1"][..],
            "launch, exec or probe",
        ),
        (&["--worker-run=launch"], "--worker-task <id> is missing"),
        (
            &["--worker-run=probe", "--worker-task", "t1"],
            "takes no other argument",
        ),
        (&["--worker-run=probe", "hi"], "not a worker-run argument"),
    ] {
        let output = sandbox.run(args);
        let stderr = text(&output.stderr);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(stderr.contains(reason), "{args:?}: {}", describe(&output));
        assert!(
            !stderr.contains("Usage:"),
            "{args:?}: {}",
            describe(&output)
        );
        sandbox.assert_state_dirs_empty(&output);
    }
}

#[test]
fn worker_run_exec_names_the_stage_this_build_cannot_run() {
    let sandbox = Sandbox::new("stages");
    let output = sandbox.run(&[
        "--worker-run=exec",
        "--worker-task",
        "t1",
        "--worker-box",
        BOX,
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("cannot run the exec stage"),
        "{}",
        describe(&output)
    );
    sandbox.assert_state_dirs_empty(&output);
}

fn plan(expires_at_secs: Option<u64>) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "v": 1,
        "profile": "review",
        "steps": [{ "kind": "prompt", "text": "Review the diff." }],
        "session": "w-0123456789abcdef01234567",
        "interaction": "deny",
        "expires_at_secs": expires_at_secs,
        "path_params": {},
    }))
    .unwrap()
}

fn outcome(session: &Path) -> serde_json::Value {
    let file = session.join(".coyote-work").join("t1").join("outcome.json");
    serde_json::from_slice(&fs::read(&file).unwrap()).unwrap()
}

fn launch_args(state: &Path) -> Vec<String> {
    [
        "--headless",
        "--runs-child-of",
        "7",
        "--worker-run=launch",
        "--worker-task",
        "t1",
        "--worker-local",
    ]
    .into_iter()
    .map(str::to_string)
    .chain([state.to_str().unwrap().to_string()])
    .collect()
}

/// The local inner stage is this binary, which cannot run the exec stage yet, so it
/// leaves no outcome and the launch stage writes a failed one.
#[test]
fn worker_run_launch_fails_with_an_outcome_and_usage_when_the_inner_coyote_lacks_the_protocol() {
    let sandbox = Sandbox::new("launch");
    let session = sandbox.root.join("session");
    let state = sandbox.root.join("state");
    for dir in [&session, &state] {
        fs::create_dir_all(dir).unwrap();
    }
    let args = launch_args(&state);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let output = sandbox.run_in(&session, &args, &plan(None));

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("The worker run failed; its outcome says why."),
        "{}",
        describe(&output)
    );
    assert!(!stderr.contains("Review the diff."), "{}", describe(&output));
    let log = fs::read_to_string(sandbox.dirs().cache.join("coyote.log")).unwrap();
    assert!(
        log.contains("The worker run left no outcome this coyote can read"),
        "{log}"
    );
    assert!(!log.contains("Review the diff."), "{log}");
    let outcome = outcome(&session);
    assert_eq!(outcome["status"], "failed", "{outcome}");
    let content = outcome["content"].as_str().unwrap();
    assert!(
        content.contains("does not speak worker run protocol 1"),
        "{content}"
    );
    assert!(!content.contains("Review the diff."), "{content}");
    let usage_file = sandbox
        .dirs()
        .cache
        .join("runs")
        .join("records")
        .join("7")
        .join("usage.json");
    let usage: serde_json::Value = serde_json::from_slice(&fs::read(&usage_file).unwrap()).unwrap();
    assert_eq!(usage["turns"], 0, "{usage}");
    assert_eq!(usage["tool_calls"], 0, "{usage}");
    assert!(usage["input_tokens"].is_null(), "{usage}");
}

#[test]
fn worker_run_launch_of_an_expired_plan_prints_expired_and_exits_zero() {
    let sandbox = Sandbox::new("launch-expired");
    let session = sandbox.root.join("session");
    let state = sandbox.root.join("state");
    for dir in [&session, &state] {
        fs::create_dir_all(dir).unwrap();
    }
    let args = launch_args(&state);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let output = sandbox.run_in(&session, &args, &plan(Some(1)));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "expired\n", "{}", describe(&output));
    assert!(
        !text(&output.stderr).contains("Review the diff."),
        "{}",
        describe(&output)
    );
    assert_eq!(outcome(&session)["status"], "expired");
    assert_eq!(entries(&state), Vec::<PathBuf>::new());
}

#[test]
fn a_misplaced_worker_run_flag_is_refused_rather_than_sent_as_a_prompt() {
    let sandbox = Sandbox::new("misplaced");
    let output = sandbox.run(&["hi", "--worker-run=probe"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("must be the first argument"),
        "{}",
        describe(&output)
    );
}

#[test]
fn worker_run_stays_out_of_help_and_completion() {
    let sandbox = Sandbox::new("hidden");
    let mut outputs = vec![sandbox.run(&["--help"])];
    for shell in ["bash", "zsh", "fish"] {
        outputs.push(sandbox.run(&["--completions", shell]));
    }
    outputs.push(
        sandbox
            .command()
            .env("COMPLETE", "bash")
            .env("_CLAP_COMPLETE_INDEX", "1")
            .env_remove("_CLAP_IFS")
            .args(["--", "coyote", "--worker"])
            .output()
            .unwrap(),
    );

    for output in &outputs {
        assert_eq!(output.status.code(), Some(0), "{}", describe(output));
        assert!(!text(&output.stdout).is_empty(), "{}", describe(output));
        assert!(
            !text(&output.stdout).contains("--worker-run"),
            "{}",
            describe(output)
        );
    }
}

#[test]
fn a_worker_run_inside_a_queued_invocation_is_a_usage_error_and_queues_nothing() {
    let sandbox = Sandbox::new("queued");
    for args in [
        &[
            "runs",
            "submit",
            "--",
            "--worker-run=launch",
            "--worker-task",
            "t1",
            "--worker-box",
            BOX,
        ][..],
        &["runs", "submit", "--label", "x", "--", "--worker-run=probe"],
        &["--run", "--worker-run=launch", "--worker-task", "t1"],
    ] {
        let output = sandbox.run(args);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(
            text(&output.stderr).contains("a queued run cannot carry --worker-run"),
            "{args:?}: {}",
            describe(&output)
        );
        sandbox.assert_state_dirs_empty(&output);
    }
}

#[test]
fn worker_run_argv_edge_shapes_fail_as_usage_errors_before_clap() {
    let sandbox = Sandbox::new("edges");
    for (args, reason) in [
        (&["--worker-run", "probe"][..], "takes its stage after `=`"),
        (&["--worker-run"], "takes its stage after `=`"),
        (&["--worker-run="], "launch, exec or probe"),
        (&["--worker-run=PROBE"], "launch, exec or probe"),
        (
            &["--worker-run=probe", "--worker-run=probe"],
            "more than once",
        ),
        (
            &["--worker-run=launch", "--worker-task"],
            "--worker-task requires a value",
        ),
        (&["--worker-task", "t1"], "--worker-run=<stage> is missing"),
    ] {
        let output = sandbox.run(args);
        let stderr = text(&output.stderr);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(stderr.contains(reason), "{args:?}: {}", describe(&output));
        assert!(
            !stderr.contains("Usage:"),
            "{args:?}: {}",
            describe(&output)
        );
        assert_eq!(text(&output.stdout), "", "{args:?}: {}", describe(&output));
        sandbox.assert_state_dirs_empty(&output);
    }
}

#[test]
fn worker_run_probe_behind_the_wrapper_prefix_without_headless_still_answers() {
    let sandbox = Sandbox::new("child-prefix");
    let output = sandbox.run(&["--runs-child-of", "7", "--worker-run=probe"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "1\n", "{}", describe(&output));
    sandbox.assert_state_dirs_empty(&output);
}

#[test]
fn a_queued_invocation_carrying_worker_run_arguments_anywhere_is_refused() {
    let sandbox = Sandbox::new("queued-anywhere");
    for args in [
        &["runs", "submit", "--", "hi", "--worker-run=probe"][..],
        &["runs", "submit", "--", "--worker-run", "probe"],
        &["runs", "submit", "--", "--worker-task", "t1"],
    ] {
        let output = sandbox.run(args);

        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(
            text(&output.stderr).contains("a queued run cannot carry --worker-run"),
            "{args:?}: {}",
            describe(&output)
        );
        sandbox.assert_state_dirs_empty(&output);
    }
}
