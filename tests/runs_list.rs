//! `coyote --list-runs` and `--run-show` against a real runs daemon, plus
//! the source pin that keeps the runs engine behind the runs module. The
//! daemon suites are unix-only like the submit suite they share a harness
//! with.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::source_scan::{read, repo_root};

/// Files outside `src/runs/` allowed to name the runs `Engine`.
const ENGINE_OUTSIDE_RUNS: [&str; 1] = ["src/tui/runs/feed.rs"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// True when `line` names `Engine` as a whole identifier.
fn names_engine(line: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices("Engine").any(|(at, word)| {
        let before = line[..at].chars().next_back();
        let after = line[at + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

#[test]
fn only_the_runs_module_and_the_tui_feed_name_the_engine() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);

    let offenders: Vec<String> = files
        .iter()
        .filter_map(|file| {
            let relative = file
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if relative.starts_with("src/runs/") || ENGINE_OUTSIDE_RUNS.contains(&relative.as_str())
            {
                return None;
            }
            // The base64 crate's `Engine` trait shares the name.
            let lines: Vec<String> = read(file)
                .lines()
                .enumerate()
                .filter(|(_, line)| names_engine(line) && !line.contains("base64"))
                .map(|(number, line)| format!("{relative}:{}: {}", number + 1, line.trim()))
                .collect();
            (!lines.is_empty()).then(|| lines.join("\n"))
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "the runs engine is reached through runs::actions; these name it:\n{}",
        offenders.join("\n")
    );
    assert!(names_engine("use crate::runs::engine::Engine;"));
    assert!(!names_engine("struct EngineState;"));
}

#[cfg(unix)]
mod daemon {
    use std::fs;
    use std::process::{Output, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::common::fake_llm::{FakeLlm, Reply};
    use crate::common::runs::{AutostartSandbox, RunsSandbox};
    use serde_json::Value;

    const RUN_DEADLINE: Duration = Duration::from_secs(120);
    const POLL: Duration = Duration::from_millis(50);
    const UNFINISHED: [&str; 5] = ["stashed", "waiting", "queued", "running", "paused"];
    const RECORD_KEYS: [&str; 19] = [
        "after",
        "agent",
        "argv",
        "created_at",
        "cwd",
        "ended_at",
        "env",
        "exit_code",
        "group",
        "id",
        "label",
        "log_path",
        "model",
        "priority",
        "prompt",
        "rerun_of",
        "started_at",
        "status",
        "usage",
    ];

    /// `coyote <args>` in `sandbox` with stdout and stderr piped, so stdout
    /// is never a terminal.
    fn coyote(sandbox: &RunsSandbox, args: &[&str]) -> Output {
        sandbox
            .command()
            .args(args)
            // Loopback must not be sent through a host proxy.
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

    fn stash(sandbox: &RunsSandbox, args: &[&str]) {
        let output = coyote(sandbox, &[&["--run", "--run-stashed"][..], args].concat());
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    }

    fn sorted_keys(record: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = record
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn showing_a_missing_run_names_the_runs_that_exist_and_fails() {
        let sandbox = AutostartSandbox::new("cache");
        let sandbox = sandbox.sandbox();
        stash(sandbox, &["first"]);
        stash(sandbox, &["second"]);

        let output = coyote(sandbox, &["--run-show", "99"]);

        assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
        assert_eq!(
            text(&output.stderr),
            "error: no run 99 (runs 1-2 exist; removed runs are gone for good)\n"
        );
        assert_eq!(text(&output.stdout), "");
    }

    #[test]
    fn the_list_json_holds_the_groups_and_each_run_record() {
        let sandbox = AutostartSandbox::new("cache");
        let sandbox = sandbox.sandbox();
        stash(
            sandbox,
            &["--run-label", "demo", "-a", "probe", "review it"],
        );

        let output = coyote(sandbox, &["--list-runs", "--json"]);

        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        let stdout = text(&output.stdout);
        assert_eq!(stdout.lines().count(), 1, "{}", describe(&output));
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(sorted_keys(&report), ["groups", "runs"]);
        assert_eq!(
            report["groups"],
            serde_json::json!({"default": {"status": "running", "parallel": 1}})
        );
        let runs = report["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1, "{stdout}");
        assert_eq!(sorted_keys(&runs[0]), RECORD_KEYS);
        assert_eq!(runs[0]["id"], 1);
        assert_eq!(runs[0]["label"], "demo");
        assert_eq!(runs[0]["status"], "stashed");
    }

    #[test]
    fn a_piped_list_never_cuts_a_long_task() {
        let sandbox = AutostartSandbox::new("cache");
        let sandbox = sandbox.sandbox();
        let label = format!("long-label-{}", "x".repeat(300));
        stash(sandbox, &["--run-label", &label, "go"]);

        let output = coyote(sandbox, &["--list-runs"]);

        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        let stdout = text(&output.stdout);
        let row = stdout
            .lines()
            .find(|line| line.trim_start().starts_with("1 "))
            .unwrap_or_else(|| panic!("no row for run 1:\n{stdout}"));
        assert!(row.contains(&format!("{label}  (none)")), "{stdout}");
    }

    #[test]
    fn a_run_against_a_fake_model_shows_as_a_success() {
        let fake = FakeLlm::start(vec![Reply::Text("All done.".to_string())]);
        let sandbox = AutostartSandbox::new("cache");
        let sandbox = sandbox.sandbox();
        let vault_pass = sandbox.config_dir().join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        fs::write(
            sandbox.config_dir().join("config.yaml"),
            format!(
                "model: fake:fake-model\n\
                 stream: false\n\
                 vault_password_file: '{}'\n\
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
                vault_pass.display(),
                fake.api_base()
            ),
        )
        .unwrap();
        let submit = coyote(sandbox, &["--run", "say hi"]);
        assert_eq!(submit.status.code(), Some(0), "{}", describe(&submit));

        let deadline = Instant::now() + RUN_DEADLINE;
        let record = loop {
            let output = coyote(sandbox, &["--run-show", "1", "--json"]);
            assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
            let record: Value = serde_json::from_slice(&output.stdout).unwrap();
            if !UNFINISHED.contains(&record["status"].as_str().unwrap()) {
                break record;
            }
            assert!(Instant::now() < deadline, "run 1 did not finish: {record}");
            thread::sleep(POLL);
        };

        let shown = coyote(sandbox, &["--run-show", "1"]);
        assert_eq!(record["status"], "success", "{}", describe(&shown));
        assert_eq!(sorted_keys(&record), RECORD_KEYS);
        assert_eq!(shown.status.code(), Some(0), "{}", describe(&shown));
        assert!(
            text(&shown.stdout).starts_with("Run 1  success\n"),
            "{}",
            describe(&shown)
        );
    }
}
