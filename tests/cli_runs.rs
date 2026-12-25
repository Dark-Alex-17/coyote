//! `coyote runs ...` through the built binary against an in-process runs
//! daemon: each verb behaves as the flag it stands for, a submit stores the
//! same invocation as `--run`, and usage errors exit 2.

mod common;

use std::process::{Output, Stdio};

use common::runs::{RunsSandbox, TestRunsDaemon};
use serde_json::Value;

const VERBS: [&str; 18] = [
    "submit",
    "list",
    "show",
    "log",
    "follow",
    "wait",
    "start",
    "pause",
    "kill",
    "rerun",
    "remove",
    "stash",
    "enqueue",
    "clean",
    "groups",
    "group",
    "install-daemon",
    "uninstall-daemon",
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

/// Asserts the verb line and the flag line exit, print and complain alike.
fn assert_same_as_flag(sandbox: &RunsSandbox, verb: &[&str], flag: &[&str]) {
    let by_verb = coyote(sandbox, verb);
    let by_flag = coyote(sandbox, flag);

    assert_eq!(
        by_verb.status.code(),
        by_flag.status.code(),
        "{verb:?}\nverb: {}\nflag: {}",
        describe(&by_verb),
        describe(&by_flag)
    );
    assert_eq!(text(&by_verb.stdout), text(&by_flag.stdout), "{verb:?}");
    assert_eq!(text(&by_verb.stderr), text(&by_flag.stderr), "{verb:?}");
}

fn show(sandbox: &RunsSandbox, id: u64) -> Option<Value> {
    let output = coyote(sandbox, &["--run-show", &id.to_string(), "--json"]);
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).unwrap())
}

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

/// Runs `args` and asserts it succeeded.
fn ok(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    let output = coyote(sandbox, args);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {}",
        describe(&output)
    );
    output
}

/// Asserts a usage error (exit 2) that queued nothing and started no daemon.
fn assert_usage_error(sandbox: &RunsSandbox, output: &Output) {
    assert_eq!(output.status.code(), Some(2), "{}", describe(output));
    assert!(output.stdout.is_empty(), "{}", describe(output));
    assert!(!sandbox.runs_dir().exists(), "{}", describe(output));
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

/// The submit example the README and `runs submit --help` share, run as
/// written (plus `--stashed --json` so nothing starts), queues the invocation
/// after `--`, and leaving the `--` out queues the same one.
#[test]
fn the_readme_and_help_submit_examples_queue_their_invocations() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let submit = |invocation: &[&str]| {
        let mut args = vec!["runs", "submit", "--stashed", "--json", "--label", "x"];
        args.extend_from_slice(invocation);
        submitted(sandbox, &args)
    };

    let with_separator = submit(&["--", "-a", "reviewer", "p"]);
    let without = submit(&["-a", "reviewer", "p"]);
    assert_eq!(with_separator["label"], "x");
    assert_eq!(
        with_separator["argv"],
        serde_json::json!(["-a", "reviewer", "p"])
    );
    assert_eq!(without["argv"], with_separator["argv"]);
    assert_eq!(without["label"], "x");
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

    let listed = coyote(sandbox, &["runs", "list", "--json"]);
    assert!(listed.status.success(), "{}", describe(&listed));
    assert_same_as_flag(
        sandbox,
        &["runs", "list", "--json"],
        &["--list-runs", "--json"],
    );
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
        let never_queued = coyote(sandbox, &["--run-show", "999999", "--json"]);
        for id in [&first, &second] {
            let shown = coyote(sandbox, &["--run-show", id, "--json"]);
            assert!(!shown.status.success(), "run {id} survived {args:?}");
            assert!(
                text(&shown.stderr).contains(&format!("no run {id} (")),
                "{args:?}: {}",
                describe(&shown)
            );
            assert_eq!(shown.status.code(), never_queued.status.code());
            assert_eq!(
                text(&shown.stderr),
                text(&never_queued.stderr).replace("999999", id),
                "{args:?}"
            );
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
        stderr.contains("Examples:\n  coyote runs submit --label x -- -a reviewer"),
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
        submit.contains("coyote runs submit --label x -- -a reviewer \"p\""),
        "{submit}"
    );
    assert!(submit.contains("may be left out"), "{submit}");
}

#[test]
fn each_runs_group_verb_help_shows_an_example() {
    let sandbox = RunsSandbox::new("cache");

    for verb in ["list", "add", "remove", "parallel", "help"] {
        let output = coyote(&sandbox, &["runs", "group", verb, "--help"]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{verb}: {}",
            describe(&output)
        );
        let stdout = text(&output.stdout);
        assert!(
            stdout.contains(&format!("Example:\n  coyote runs group {verb}")),
            "{verb}: {stdout}"
        );
    }
}

/// `coyote --help` lists the three groups, and every group, the `runs group`
/// subgroup and each `help` verb show an example in their `--help`.
#[test]
fn the_top_level_help_lists_the_groups_and_each_group_help_shows_an_example() {
    let sandbox = RunsSandbox::new("cache");

    let top = coyote(&sandbox, &["--help"]);
    assert_eq!(top.status.code(), Some(0), "{}", describe(&top));
    let stdout = text(&top.stdout);
    for group in ["vault", "mcp", "runs"] {
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{group} "))),
            "{group} missing from coyote --help:\n{stdout}"
        );
    }

    let cases: [(&[&str], &str); 8] = [
        (&["vault", "--help"], "coyote vault list"),
        (&["mcp", "--help"], "coyote mcp list"),
        (&["runs", "--help"], "coyote runs submit"),
        (&["runs", "group", "--help"], "coyote runs group add"),
        (&["vault", "help", "--help"], "coyote vault help list"),
        (&["mcp", "help", "--help"], "coyote mcp help add"),
        (&["runs", "help", "--help"], "coyote runs help submit"),
        (
            &["runs", "group", "help", "--help"],
            "coyote runs group help add",
        ),
    ];
    for (args, example) in cases {
        let output = coyote(&sandbox, args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            describe(&output)
        );
        let stdout = text(&output.stdout);
        assert!(
            stdout
                .lines()
                .any(|line| line == "Example:" || line == "Examples:"),
            "{args:?}: {stdout}"
        );
        assert!(stdout.contains(example), "{args:?}: {stdout}");
    }

    let submit = text(&coyote(&sandbox, &["runs", "submit", "--help"]).stdout);
    assert!(
        submit.contains("Example:\n  coyote runs submit --label x -- -a reviewer \"p\""),
        "{submit}"
    );
}

#[test]
fn conflicting_verb_options_exit_two_naming_the_verbs_own_spelling() {
    let sandbox = RunsSandbox::new("cache");

    let submit = coyote(
        &sandbox,
        &["runs", "submit", "--stashed", "--immediate", "--", "p"],
    );
    assert_usage_error(&sandbox, &submit);
    let stderr = text(&submit.stderr);
    assert!(stderr.contains("--stashed"), "{stderr}");
    assert!(stderr.contains("--immediate"), "{stderr}");
    assert!(!stderr.contains("--run-"), "{stderr}");

    let log = coyote(&sandbox, &["runs", "log", "5", "--follow", "--lines", "3"]);
    assert_usage_error(&sandbox, &log);
    let stderr = text(&log.stderr);
    assert!(stderr.contains("--follow"), "{stderr}");
    assert!(stderr.contains("--lines"), "{stderr}");
    assert!(!stderr.contains("--run-"), "{stderr}");
}

#[test]
fn runs_submit_takes_the_run_aliases_and_stores_what_the_flags_store() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    ok(sandbox, &["--run-group-add", "reviews"]);

    let by_flag = submitted(
        sandbox,
        &[
            "--run",
            "--run-label",
            "x",
            "--run-group",
            "reviews",
            "--run-stashed",
            "--run-priority",
            "-3",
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
            "--run-label",
            "x",
            "--run-group",
            "reviews",
            "--run-stashed",
            "--run-priority",
            "-3",
            "--json",
            "--",
            "-a",
            "reviewer",
            "p",
        ][..],
        &[
            "runs",
            "submit",
            "--label",
            "x",
            "--group",
            "reviews",
            "--stashed",
            "--priority",
            "-3",
            "--json",
            "-a",
            "reviewer",
            "p",
        ],
    ] {
        let by_verb = submitted(sandbox, verb);
        for key in ["argv", "label", "group", "priority", "status", "prompt"] {
            assert_eq!(by_verb[key], by_flag[key], "{key} for {verb:?}");
        }
        let argv = by_verb["argv"].to_string();
        for leaked in ["runs", "submit", "--label", "--run-", "--json", "--group"] {
            assert!(!argv.contains(&format!("\"{leaked}")), "{leaked} in {argv}");
        }
    }
    assert_eq!(by_flag["group"], "reviews");
    assert_eq!(by_flag["status"], "stashed");
}

#[test]
fn a_sandbox_word_inside_the_prompt_text_is_queued_as_text() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    let record = submitted(
        sandbox,
        &[
            "runs",
            "submit",
            "--stashed",
            "--json",
            "explain --sandbox please",
        ],
    );

    assert_eq!(
        record["argv"],
        serde_json::json!(["explain --sandbox please"])
    );
}

#[test]
fn sandbox_name_or_fresh_inside_a_submitted_invocation_queues_nothing() {
    let sandbox = RunsSandbox::new("cache");

    for invocation in [
        &["--sandbox-name", "box", "p"][..],
        &["--sandbox", "--fresh", "p"],
        &["--fresh", "p"],
    ] {
        let mut args = vec!["runs", "submit", "--"];
        args.extend_from_slice(invocation);

        let output = coyote(&sandbox, &args);

        assert_usage_error(&sandbox, &output);
        assert!(
            text(&output.stderr).contains("sandbox"),
            "{args:?}: {}",
            describe(&output)
        );
    }
}

#[test]
fn read_only_verbs_print_what_their_flags_print() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let id = stashed_run(sandbox).to_string();
    let id = id.as_str();

    let pairs: [(&[&str], &[&str]); 11] = [
        (&["runs", "show", id], &["--run-show", id]),
        (
            &["runs", "show", id, "--json"],
            &["--run-show", id, "--json"],
        ),
        (&["runs", "show", "999"], &["--run-show", "999"]),
        (&["runs", "log", id], &["--run-log", id]),
        (
            &["runs", "log", id, "--lines", "1"],
            &["--run-log", id, "--run-lines", "1"],
        ),
        (&["runs", "list"], &["--list-runs"]),
        (
            &["runs", "list", "--group", "default", "--all", "--json"],
            &[
                "--list-runs",
                "--run-group",
                "default",
                "--run-all",
                "--json",
            ],
        ),
        (&["runs", "groups"], &["--list-run-groups"]),
        (
            &["runs", "groups", "--json"],
            &["--list-run-groups", "--json"],
        ),
        (&["runs", "group", "list"], &["--list-run-groups"]),
        (
            &["runs", "group", "list", "--json"],
            &["--list-run-groups", "--json"],
        ),
    ];
    for (verb, flag) in pairs {
        assert_same_as_flag(sandbox, verb, flag);
    }
    let missing = coyote(sandbox, &["runs", "show", "999"]);
    assert_ne!(missing.status.code(), Some(0), "{}", describe(&missing));
}

#[test]
fn group_verbs_create_limit_and_delete_groups() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    ok(
        sandbox,
        &["runs", "group", "add", "reviews", "--parallel", "3"],
    );
    assert_eq!(group(sandbox, "reviews").unwrap()["parallel"], 3);

    ok(sandbox, &["runs", "group", "parallel", "reviews", "2"]);
    assert_eq!(group(sandbox, "reviews").unwrap()["parallel"], 2);

    ok(
        sandbox,
        &["runs", "group", "add", "nightly", "--run-parallel", "4"],
    );
    assert_eq!(group(sandbox, "nightly").unwrap()["parallel"], 4);

    ok(sandbox, &["runs", "group", "remove", "reviews"]);
    assert_eq!(group(sandbox, "reviews"), None);

    // Same report as the flag for a group that is not there.
    assert_same_as_flag(
        sandbox,
        &["runs", "group", "remove", "reviews"],
        &["--run-group-remove", "reviews"],
    );
}

#[test]
fn stash_enqueue_rerun_and_remove_change_runs_like_their_flags() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    ok(sandbox, &["runs", "group", "add", "hold"]);
    ok(sandbox, &["runs", "pause", "--group", "hold"]);
    let queued = submitted(
        sandbox,
        &["runs", "submit", "--group", "hold", "--json", "go"],
    )["id"]
        .as_u64()
        .unwrap();
    let qid = queued.to_string();
    assert_eq!(show(sandbox, queued).unwrap()["status"], "queued");

    let stashed = ok(sandbox, &["runs", "stash", &qid]);
    assert_eq!(text(&stashed.stdout), format!("Stashed run {qid}\n"));
    assert_eq!(show(sandbox, queued).unwrap()["status"], "stashed");

    let enqueued = ok(sandbox, &["runs", "enqueue", &qid]);
    assert_eq!(text(&enqueued.stdout), format!("Enqueued run {qid}\n"));
    assert_eq!(show(sandbox, queued).unwrap()["status"], "queued");

    // Enqueueing a run that is already queued reports like the flag.
    assert_same_as_flag(
        sandbox,
        &["runs", "enqueue", &qid],
        &["--run-enqueue", &qid],
    );

    let before = stashed_run(sandbox);
    ok(sandbox, &["runs", "rerun", &qid]);
    let fresh = before + 1;
    let copy = show(sandbox, fresh).expect("rerun queued no copy");
    assert_eq!(copy["argv"], show(sandbox, queued).unwrap()["argv"]);

    let other = stashed_run(sandbox);
    let ids = format!("{qid},{fresh}");
    let removed = coyote(sandbox, &["runs", "remove", &ids, &other.to_string()]);
    assert_eq!(removed.status.code(), Some(0), "{}", describe(&removed));
    for id in [queued, fresh, other] {
        assert!(show(sandbox, id).is_none(), "run {id} survived remove");
    }
    assert!(show(sandbox, before).is_some());
}

#[test]
fn runs_clean_prints_what_run_clean_prints() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    assert_same_as_flag(sandbox, &["runs", "clean"], &["--run-clean"]);
    assert_same_as_flag(
        sandbox,
        &["runs", "clean", "--json"],
        &["--run-clean", "--json"],
    );
    assert_same_as_flag(
        sandbox,
        &["runs", "clean", "--group", "default"],
        &["--run-clean", "--run-group", "default"],
    );
}

#[test]
fn malformed_ids_and_missing_operands_are_usage_errors() {
    let sandbox = RunsSandbox::new("cache");

    for args in [
        &["runs", "show", "abc"][..],
        &["runs", "kill", "3,x"],
        &["runs", "log"],
        &["runs", "rerun"],
        &["runs", "group", "parallel", "reviews"],
    ] {
        let output = coyote(&sandbox, args);
        assert_usage_error(&sandbox, &output);
    }
}

/// Record keys that differ between two identical submits: the id and log
/// path always, timestamps whenever a second boundary falls between them.
fn noisy_keys(a: &Value, b: &Value) -> Vec<String> {
    let mut noise: Vec<String> = a
        .as_object()
        .unwrap()
        .iter()
        .filter(|(key, value)| b.get(key.as_str()) != Some(value))
        .map(|(key, _)| key.clone())
        .collect();
    noise.extend(["id", "log_path", "created_at"].map(String::from));
    noise
}

/// `by_verb` and `by_flag` agree on every key that is not per-submit noise.
fn assert_same_record(noise: &[String], by_verb: &Value, by_flag: &Value, what: &str) {
    let mut keys: Vec<&String> = by_flag.as_object().unwrap().keys().collect();
    keys.extend(by_verb.as_object().unwrap().keys());
    for key in keys {
        if noise.contains(key) {
            continue;
        }
        assert_eq!(
            by_verb.get(key.as_str()),
            by_flag.get(key.as_str()),
            "{key} differs for {what}\nverb: {by_verb}\nflag: {by_flag}"
        );
    }
}

#[test]
fn every_submit_option_and_its_run_alias_store_what_the_flag_stores() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let after = stashed_run(sandbox).to_string();
    let cwd = sandbox.cache_dir().to_string_lossy().into_owned();

    let options: [(&str, &str); 4] = [
        ("after", after.as_str()),
        ("delay", "1h"),
        ("env", "K=V"),
        ("cwd", cwd.as_str()),
    ];
    for (name, value) in options {
        let short = format!("--{name}");
        let alias = format!("--run-{name}");
        let flag = |sandbox: &RunsSandbox| {
            submitted(
                sandbox,
                &["--run", &alias, value, "--run-stashed", "--json", "go"],
            )
        };
        let first = flag(sandbox);
        let noise = noisy_keys(&first, &flag(sandbox));
        for spelling in [&short, &alias] {
            let by_verb = submitted(
                sandbox,
                &[
                    "runs",
                    "submit",
                    spelling,
                    value,
                    "--stashed",
                    "--json",
                    "go",
                ],
            );
            assert_same_record(&noise, &by_verb, &first, spelling);
            assert_eq!(by_verb["argv"], serde_json::json!(["go"]), "{spelling}");
        }
    }
}

#[test]
fn runs_submit_immediate_and_its_alias_exit_like_the_flag() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    let by_flag = coyote(sandbox, &["--run", "--run-immediate", "--json", "go"]);
    for spelling in ["--immediate", "--run-immediate"] {
        let by_verb = coyote(sandbox, &["runs", "submit", spelling, "--json", "go"]);
        assert_eq!(
            by_verb.status.code(),
            by_flag.status.code(),
            "{spelling}\nverb: {}\nflag: {}",
            describe(&by_verb),
            describe(&by_flag)
        );
    }
}

#[test]
fn options_inside_a_started_invocation_are_read_as_the_flag_form_reads_them() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();

    let invocations: [&[&str]; 3] = [
        &["-a", "reviewer", "--", "p"],
        &["-a", "reviewer", "--env", "K=V", "p"],
        &["-a", "reviewer", "--label", "x", "p"],
    ];
    for invocation in invocations {
        let mut flag = vec!["--run", "--run-stashed", "--json"];
        flag.extend_from_slice(invocation);
        let mut verb = vec!["runs", "submit", "--stashed", "--json"];
        verb.extend_from_slice(invocation);

        let by_flag = coyote(sandbox, &flag);
        let by_verb = coyote(sandbox, &verb);

        assert_eq!(
            by_verb.status.code(),
            by_flag.status.code(),
            "{invocation:?}\nverb: {}\nflag: {}",
            describe(&by_verb),
            describe(&by_flag)
        );
        if by_flag.status.success() {
            let by_flag: Value = serde_json::from_slice(&by_flag.stdout).unwrap();
            let by_verb: Value = serde_json::from_slice(&by_verb.stdout).unwrap();
            for key in ["argv", "label", "prompt", "env", "cwd"] {
                assert_eq!(
                    by_verb.get(key),
                    by_flag.get(key),
                    "{key} for {invocation:?}"
                );
            }
        } else {
            assert!(by_verb.stdout.is_empty(), "{}", describe(&by_verb));
        }
    }
}

#[test]
fn log_follow_follow_and_run_follow_print_the_same_finished_log() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let id = submitted(sandbox, &["runs", "submit", "--json", "go"])["id"]
        .as_u64()
        .unwrap()
        .to_string();
    let waited = coyote(sandbox, &["runs", "wait", &id]);
    assert!(
        matches!(waited.status.code(), Some(0 | 1)),
        "{}",
        describe(&waited)
    );

    for verb in [
        &["runs", "follow", id.as_str()][..],
        &["runs", "log", &id, "--follow"],
        &["runs", "log", &id, "-f"],
        &["runs", "log", &id, "--run-follow"],
    ] {
        assert_same_as_flag(sandbox, verb, &["--run-follow", &id]);
    }
}

#[test]
fn targeted_group_actions_and_mixed_id_lists_act_like_their_flags() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    ok(sandbox, &["runs", "group", "add", "hold"]);

    for (verb, flag) in [("pause", "--run-pause"), ("start", "--run-start")] {
        for group_spelling in ["--group", "--run-group"] {
            assert_same_as_flag(
                sandbox,
                &["runs", verb, group_spelling, "hold"],
                &[flag, "--run-group", "hold"],
            );
        }
    }

    // `3,4 5`: commas and spaces mix.
    let ids: Vec<String> = (0..3).map(|_| stashed_run(sandbox).to_string()).collect();
    let joined = format!("{},{}", ids[0], ids[1]);
    let output = ok(sandbox, &["runs", "kill", &joined, &ids[2]]);
    for id in &ids {
        assert!(
            text(&output.stdout).contains(&format!("run {id} ")),
            "{}",
            describe(&output)
        );
        assert!(
            show(sandbox, id.parse().unwrap()).is_none(),
            "run {id} survived"
        );
    }
}

#[test]
fn an_unquoted_runs_are_fast_is_a_usage_error_with_the_quoting_tip() {
    let sandbox = RunsSandbox::new("cache");

    let unquoted = coyote(&sandbox, &["runs", "are", "fast"]);
    assert_usage_error(&sandbox, &unquoted);
    assert!(
        text(&unquoted.stderr).contains("quote it"),
        "{}",
        describe(&unquoted)
    );
}

/// `runs help [verb]` and `runs group help [verb]` print what the same words
/// with `--help` print, and exit 0.
#[test]
fn the_help_verb_prints_the_help_of_the_group_or_the_named_verb() {
    let sandbox = RunsSandbox::new("cache");
    let cases: [(&[&str], &[&str]); 4] = [
        (&["runs", "help", "kill"], &["runs", "kill", "--help"]),
        (&["runs", "help"], &["runs", "--help"]),
        (
            &["runs", "help", "group", "add"],
            &["runs", "group", "add", "--help"],
        ),
        (
            &["runs", "group", "help", "add"],
            &["runs", "group", "add", "--help"],
        ),
    ];

    for (verb, flag) in cases {
        let by_verb = coyote(&sandbox, verb);
        let by_flag = coyote(&sandbox, flag);
        assert_eq!(by_verb.status.code(), Some(0), "{}", describe(&by_verb));
        assert_eq!(by_verb.stdout, by_flag.stdout, "{verb:?}");
    }
    let kill = coyote(&sandbox, &["runs", "help", "kill"]);
    assert!(
        text(&kill.stdout).contains("Examples:\n  coyote runs kill 3 4"),
        "{}",
        describe(&kill)
    );
}
