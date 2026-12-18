//! Shell completion of the run flags through clap's `COMPLETE=` protocol:
//! group names and run ids come from a serving daemon, and with none the
//! completers offer nothing and start nothing.

mod common;

use std::process::{Output, Stdio};

use common::runs::{RunsSandbox, TestRunsDaemon};
use serde_json::Value;

fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Output {
    sandbox
        .command()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Top-level command groups. Clap offers them where a flag's value is optional.
const GROUP_WORDS: &[&str] = &["vault", "mcp", "runs"];

/// Run flags whose value is optional (`num_args = 0..`).
const OPTIONAL_VALUE_FLAGS: [&str; 4] = ["--run-kill", "--run-wait", "--run-start", "--run-pause"];

/// Run flags whose value is required.
const REQUIRED_VALUE_FLAGS: [&str; 4] =
    ["--run-show", "--run-log", "--run-follow", "--run-enqueue"];

/// The `coyote runs` verbs.
const RUNS_VERBS: [&str; 16] = [
    "submit", "list", "show", "log", "follow", "wait", "start", "pause", "kill", "rerun", "remove",
    "stash", "enqueue", "clean", "groups", "group",
];

/// `coyote runs` lines whose last word completes to run ids or groups.
const RUNS_VALUE_POSITIONS: [&[&str]; 4] = [
    &["runs", "kill", ""],
    &["runs", "show", ""],
    &["runs", "list", "--group", ""],
    &["runs", "group", "remove", ""],
];

/// The values `COMPLETE=bash` offers for the last of `words` typed after
/// `coyote`, sorted. Flags are left out: clap also offers them where a flag's
/// value is optional, as for `--run-kill`.
fn complete(sandbox: &RunsSandbox, words: &[&str]) -> Vec<String> {
    let output = sandbox
        .command()
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", words.len().to_string())
        .env_remove("_CLAP_IFS")
        .args(["--", "coyote"])
        .args(words)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", describe(&output));
    let mut values: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('-'))
        .map(ToString::to_string)
        .collect();
    values.sort();
    values
}

/// `values` plus the group words, sorted the way `complete` returns them.
fn with_group_words(values: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = values
        .iter()
        .chain(GROUP_WORDS)
        .map(ToString::to_string)
        .collect();
    all.sort();
    all
}

#[test]
fn with_no_daemon_the_run_flags_offer_no_run_ids_and_no_daemon_starts() {
    let sandbox = RunsSandbox::new("cache");

    for flag in ["--run-group", "--run-group-remove"]
        .into_iter()
        .chain(REQUIRED_VALUE_FLAGS)
    {
        assert_eq!(
            complete(&sandbox, &[flag, ""]),
            Vec::<String>::new(),
            "{flag}"
        );
    }
    for flag in OPTIONAL_VALUE_FLAGS {
        assert_eq!(
            complete(&sandbox, &[flag, ""]),
            with_group_words(&[]),
            "{flag}"
        );
    }

    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn with_no_daemon_the_runs_verbs_complete_to_nothing_and_no_daemon_starts() {
    let sandbox = RunsSandbox::new("cache");

    for words in RUNS_VALUE_POSITIONS {
        assert_eq!(complete(&sandbox, words), Vec::<String>::new(), "{words:?}");
    }

    assert!(!sandbox.runs_dir().exists());
}

#[test]
fn runs_completes_its_verbs() {
    let sandbox = RunsSandbox::new("cache");

    let verbs = complete(&sandbox, &["runs", ""]);

    for verb in RUNS_VERBS {
        assert!(verbs.iter().any(|offered| offered == verb), "{verbs:?}");
    }
    let group_verbs = complete(&sandbox, &["runs", "group", ""]);
    for verb in ["list", "add", "remove", "parallel"] {
        assert!(
            group_verbs.iter().any(|offered| offered == verb),
            "{group_verbs:?}"
        );
    }
}

#[test]
fn a_serving_daemon_offers_its_groups_and_run_ids() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let added = coyote(sandbox, &["--run-group-add", "reviews"]);
    assert!(added.status.success(), "{}", describe(&added));
    let submitted = coyote(sandbox, &["--run", "--run-stashed", "--json", "first"]);
    assert!(submitted.status.success(), "{}", describe(&submitted));
    let record: Value = serde_json::from_slice(&submitted.stdout).unwrap();
    let id = record["id"].as_u64().unwrap().to_string();

    assert_eq!(
        complete(sandbox, &["--run-group", ""]),
        ["default", "reviews"]
    );
    assert_eq!(complete(sandbox, &["--run-group", "rev"]), ["reviews"]);
    assert_eq!(
        complete(sandbox, &["--run-group-remove", ""]),
        ["default", "reviews"]
    );
    for flag in REQUIRED_VALUE_FLAGS {
        assert_eq!(complete(sandbox, &[flag, ""]), [id.as_str()], "{flag}");
    }
    for flag in OPTIONAL_VALUE_FLAGS {
        assert_eq!(
            complete(sandbox, &[flag, ""]),
            with_group_words(&[id.as_str()]),
            "{flag}"
        );
    }
}

#[test]
fn a_serving_daemon_offers_its_groups_and_run_ids_to_the_runs_verbs() {
    let daemon = TestRunsDaemon::start();
    let sandbox = daemon.sandbox();
    let added = coyote(sandbox, &["runs", "group", "add", "reviews"]);
    assert!(added.status.success(), "{}", describe(&added));
    let submitted = coyote(sandbox, &["runs", "submit", "--stashed", "--json", "first"]);
    assert!(submitted.status.success(), "{}", describe(&submitted));
    let record: Value = serde_json::from_slice(&submitted.stdout).unwrap();
    let id = record["id"].as_u64().unwrap().to_string();
    let submitted = coyote(sandbox, &["runs", "submit", "--json", "second"]);
    assert!(submitted.status.success(), "{}", describe(&submitted));
    let record: Value = serde_json::from_slice(&submitted.stdout).unwrap();
    let finished_id = record["id"].as_u64().unwrap().to_string();
    let waited = coyote(sandbox, &["runs", "wait", &finished_id]);
    assert!(
        matches!(waited.status.code(), Some(0 | 1)),
        "{}",
        describe(&waited)
    );
    let mut every_id = vec![id.clone(), finished_id];
    every_id.sort();

    assert_eq!(complete(sandbox, &["runs", "kill", ""]), [id.as_str()]);
    assert_eq!(complete(sandbox, &["runs", "show", ""]), every_id);
    assert_eq!(
        complete(sandbox, &["runs", "list", "--group", ""]),
        ["default", "reviews"]
    );
    assert_eq!(
        complete(sandbox, &["runs", "group", "remove", ""]),
        ["default", "reviews"]
    );
    assert_eq!(
        complete(sandbox, &["runs", "group", "parallel", "rev"]),
        ["reviews"]
    );
}
