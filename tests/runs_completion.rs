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

/// Top-level commands clap offers next to an optional flag value.
const COMMANDS: &[&str] = &["vault"];

/// The values `COMPLETE=bash` offers for the last of `words` typed after
/// `coyote`. Flags and commands are left out: clap also offers them where a
/// flag's value is optional, as for `--run-kill`.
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
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('-') && !COMMANDS.contains(line))
        .map(ToString::to_string)
        .collect()
}

#[test]
fn with_no_daemon_the_run_flags_complete_to_nothing_and_no_daemon_starts() {
    let sandbox = RunsSandbox::new("cache");

    for flag in [
        "--run-group",
        "--run-group-remove",
        "--run-kill",
        "--run-show",
    ] {
        assert!(
            complete(&sandbox, &[flag, ""]).is_empty(),
            "{flag} offered candidates with no daemon"
        );
    }

    assert!(!sandbox.runs_dir().exists());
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
    for flag in ["--run-kill", "--run-show", "--run-enqueue"] {
        assert_eq!(complete(sandbox, &[flag, ""]), [id.as_str()], "{flag}");
    }
}
