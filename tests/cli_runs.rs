//! `coyote runs ...` through the built binary against an in-process runs
//! daemon: each verb behaves as the flag it stands for, a submit stores the
//! same invocation as `--run`, and usage errors exit 2.

mod common;

use std::process::{Output, Stdio};

use common::runs::{RunsSandbox, TestRunsDaemon};
use serde_json::Value;

const VERBS: [&str; 16] = [
    "submit", "list", "show", "log", "follow", "wait", "start", "pause", "kill", "rerun", "remove",
    "stash", "enqueue", "clean", "groups", "group",
];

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

/// The run record a `--json` submit prints.
fn submitted(sandbox: &RunsSandbox, args: &[&str]) -> Value {
    let output = coyote(sandbox, args);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stashed_run(sandbox: &RunsSandbox) -> u64 {
    submitted(sandbox, &["--run", "--run-stashed", "--json", "go"])["id"]
        .as_u64()
        .unwrap()
}

#[test]
fn runs_submit_stores_the_invocation_the_flag_form_stores() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    let by_flag = submitted(
        sandbox,
        &[
            "--run",
            "--run-label",
            "x",
            "--run-stashed",
            "--json",
            "-a",
            "reviewer",
            "p",
        ],
    );
    for verb in [
        &[
            "runs",
            "submit",
            "--label",
            "x",
            "--stashed",
            "--json",
            "-a",
            "reviewer",
            "p",
        ][..],
        &[
            "runs",
            "submit",
            "--label",
            "x",
            "--stashed",
            "--json",
            "--",
            "-a",
            "reviewer",
            "p",
        ],
    ] {
        let by_verb = submitted(sandbox, verb);

        assert_eq!(by_verb["argv"], by_flag["argv"], "{verb:?}");
        assert_eq!(by_verb["label"], "x", "{verb:?}");
        assert_eq!(by_verb["label"], by_flag["label"], "{verb:?}");
        assert_eq!(by_verb["prompt"], by_flag["prompt"], "{verb:?}");
    }
    assert_eq!(by_flag["argv"], serde_json::json!(["-a", "reviewer", "p"]));
}

#[test]
fn runs_submit_without_an_invocation_exits_two() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["runs", "submit", "--label", "x"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("INVOCATION"),
        "{}",
        describe(&output)
    );
    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn a_sandbox_inside_a_submitted_invocation_is_refused_and_nothing_is_queued() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["runs", "submit", "--", "--sandbox", "p"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("a queued run cannot launch a sandbox"),
        "{}",
        describe(&output)
    );
    assert!(
        stderr.contains("coyote --sandbox --run ..."),
        "{}",
        describe(&output)
    );
    assert!(output.stdout.is_empty(), "{}", describe(&output));
    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn runs_list_json_prints_what_list_runs_json_prints() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    stashed_run(sandbox);

    let by_verb = coyote(sandbox, &["runs", "list", "--json"]);
    let by_flag = coyote(sandbox, &["--list-runs", "--json"]);

    assert_eq!(by_verb.status.code(), Some(0), "{}", describe(&by_verb));
    assert_eq!(by_verb.status.code(), by_flag.status.code());
    assert_eq!(text(&by_verb.stdout), text(&by_flag.stdout));
    assert_eq!(text(&by_verb.stderr), text(&by_flag.stderr));
}

#[test]
fn runs_kill_takes_ids_by_comma_or_space_and_reports_like_run_kill() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    let mut reports = Vec::new();
    for spelling in [
        &["runs", "kill", "FIRST,SECOND"][..],
        &["runs", "kill", "FIRST", "SECOND"],
        &["--run-kill", "FIRST,SECOND"],
    ] {
        let first = stashed_run(sandbox).to_string();
        let second = stashed_run(sandbox).to_string();
        let args: Vec<String> = spelling
            .iter()
            .map(|arg| arg.replace("FIRST", &first).replace("SECOND", &second))
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();

        let output = coyote(sandbox, &args);

        let masked = text(&output.stdout)
            .replace(&format!("run {first} "), "run FIRST ")
            .replace(&format!("run {second} "), "run SECOND ");
        reports.push((output.status.code(), masked, text(&output.stderr)));
        for id in [&first, &second] {
            let shown = coyote(sandbox, &["--run-show", id, "--json"]);
            assert!(!shown.status.success(), "run {id} survived {args:?}");
        }
    }

    assert_eq!(reports[0].0, Some(0), "{reports:?}");
    assert!(reports[0].1.contains("run FIRST "), "{reports:?}");
    assert!(reports[0].1.contains("run SECOND "), "{reports:?}");
    assert_eq!(reports[0], reports[2]);
    assert_eq!(reports[1], reports[2]);
}

#[test]
fn group_actions_without_ids_behave_as_the_bare_flags() {
    let by_verb_daemon = TestRunsDaemon::start();
    let by_flag_daemon = TestRunsDaemon::start();

    for (verb, flag) in [
        ("wait", "--run-wait"),
        ("pause", "--run-pause"),
        ("start", "--run-start"),
        ("kill", "--run-kill"),
    ] {
        let by_verb = coyote(by_verb_daemon.sandbox(), &["runs", verb]);
        let by_flag = coyote(by_flag_daemon.sandbox(), &[flag]);

        assert_eq!(
            by_verb.status.code(),
            by_flag.status.code(),
            "{verb}: {}",
            describe(&by_verb)
        );
        assert_eq!(text(&by_verb.stdout), text(&by_flag.stdout), "{verb}");
        assert_eq!(text(&by_verb.stderr), text(&by_flag.stderr), "{verb}");
    }
}

#[test]
fn an_unquoted_prompt_starting_with_runs_exits_two_with_the_quoting_tip() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["runs", "the", "tests"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("tip: to send a prompt that starts with \"runs\", quote it"),
        "{stderr}"
    );
    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn a_bare_runs_prints_its_help_as_a_usage_error() {
    let sandbox = RunsSandbox::new("cache");

    let output = coyote(&sandbox, &["runs"]);

    // clap reports a missing subcommand under arg_required_else_help as a
    // usage error: help on stderr, exit 2.
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = text(&output.stderr);
    for verb in VERBS {
        assert!(
            stderr
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing from the runs help:\n{stderr}"
        );
    }
    assert!(
        stderr.contains("Examples:\n  coyote runs submit --label review -- -a reviewer"),
        "{stderr}"
    );
}

#[test]
fn each_runs_verb_help_has_an_about_line_and_an_example() {
    let sandbox = RunsSandbox::new("cache");

    for verb in VERBS {
        let output = coyote(&sandbox, &["runs", verb, "--help"]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{verb}: {}",
            describe(&output)
        );
        let stdout = text(&output.stdout);
        assert!(stdout.contains("Example"), "{verb}: {stdout}");
        assert!(
            stdout.contains(&format!("coyote runs {verb}")),
            "{verb}: {stdout}"
        );
        assert!(!stdout.contains("--run-"), "{verb}: {stdout}");
        let about = stdout.lines().next().unwrap_or_default();
        assert!(!about.trim().is_empty(), "{verb}: {stdout}");
    }
    let submit = text(&coyote(&sandbox, &["runs", "submit", "--help"]).stdout);
    assert!(
        submit.contains("coyote runs submit --label review -- -a reviewer"),
        "{submit}"
    );
    assert!(submit.contains("may be left out"), "{submit}");
}
