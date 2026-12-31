//! Black-box coverage of the hidden `--worker-run` flag: the probe prints the protocol
//! version and touches no state, a malformed worker-run argv fails before clap, the flag
//! stays out of help and completion, a queued invocation may not carry it, the exec
//! stage runs a plan read from stdin into an outcome file with nothing on stdout, and
//! the launch stage runs it in a real worker box and leaves its outcome and the run's
//! usage.

mod support;

// By path rather than `mod common;`, whose runs helper loads `support/bin.rs` a
// second time.
#[allow(dead_code)] // each test crate uses a subset
#[path = "common/fake_llm.rs"]
mod fake_llm;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, process, thread};

use fake_llm::{FakeLlm, Reply};
use serde_json::{Value, json};
use support::bin::{Dirs, DryRunConfig, coyote_command};
use support::sbx::{BOX_CONFIG_DIR, SbxEnv};

const BOX: &str = "coyote-work-0123456789abcdef01234567";
const SESSION: &str = "work-0123456789abcdef01234567";
const TASK: &str = "t1";
const EXEC_ARGS: [&str; 5] = [
    "--worker-run=exec",
    "--worker-task",
    TASK,
    "--worker-box",
    BOX,
];
/// Hooks are fire-and-forget, so a loaded host can land the hook's file after the run
/// has exited.
const HOOK_DEADLINE: Duration = Duration::from_secs(30);
/// Long enough for a debug build on a loaded host to run a plan in a box on the dry-run
/// model, short enough that a run stuck on a prompt fails the test.
const LAUNCH_DEADLINE: Duration = Duration::from_secs(120);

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
        for dir in ["config", "cache", "home", "tmp", "work"] {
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

    fn run_in(&self, cwd: &Path, args: &[&str], envs: &[(&str, &str)], stdin: &[u8]) -> Output {
        let mut child = self
            .command()
            .args(args)
            .envs(envs.iter().copied())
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

    /// Runs the exec stage in the `work` dir, the session dir it writes its outcome
    /// under, with `plan` on stdin.
    fn exec(&self, plan: &Value) -> Output {
        self.exec_with_env(plan, &[])
    }

    fn exec_with_env(&self, plan: &Value, envs: &[(&str, &str)]) -> Output {
        self.run_in(
            &self.root.join("work"),
            &EXEC_ARGS,
            envs,
            plan.to_string().as_bytes(),
        )
    }

    fn exec_outcome(&self, output: &Output) -> Value {
        outcome(&self.root.join("work"), output)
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

fn plan(steps: Value) -> Value {
    json!({
        "v": 1,
        "profile": "default",
        "steps": steps,
        "session": SESSION,
        "interaction": "deny",
        "expires_at_secs": null,
        "path_params": {}
    })
}

fn outcome(session: &Path, output: &Output) -> Value {
    let path = outcome_path(session);
    let bytes = fs::read(&path)
        .unwrap_or_else(|err| panic!("{}: {err}\n{}", path.display(), describe(output)));
    serde_json::from_slice(&bytes).unwrap()
}

fn outcome_path(session: &Path) -> PathBuf {
    session.join(".coyote-work").join(TASK).join("outcome.json")
}

/// The outcome file under `session` as text, for a failure message that says why the
/// run failed.
#[cfg(unix)]
fn outcome_text(session: &Path) -> String {
    fs::read_to_string(outcome_path(session)).unwrap_or_else(|_| "no outcome file".to_string())
}

fn dry_run_config(sandbox: &Sandbox) {
    let config = sandbox.dirs().config;
    let vault_pass = config.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    DryRunConfig::default()
        .vault_password_file(&vault_pass)
        .write(&config);
}

fn tool_names(body: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(body).unwrap();
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_string)
        .collect()
}

fn withheld(name: &str) -> bool {
    ["memory__", "rag__", "mesh__"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// A config whose model is served by `fake`, with a global memory so its tools are
/// offered to any run that does not withhold them, and a `tool.started` hook that
/// writes the user-interaction route it sees to `route_file`.
fn write_fake_config(dir: &Path, fake: &FakeLlm, route_file: &Path) {
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::create_dir_all(dir.join("memory")).unwrap();
    fs::write(dir.join("memory").join("MEMORY.md"), "# Memory\n").unwrap();
    let route = route_file.display();
    let hook = if cfg!(windows) {
        format!("echo %COYOTE_USER_INTERACTION_ROUTE%>\"{route}\"")
    } else {
        format!("printf %s \"$COYOTE_USER_INTERACTION_ROUTE\" > \"{route}\"")
    };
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
             memory: true\n\
             enabled_tools: all\n\
             hooks:\n\
             \x20 tool.started:\n\
             \x20   - name: route\n\
             \x20     command: '{hook}'\n",
            vault_pass = vault_pass.display(),
            api_base = fake.api_base(),
        ),
    )
    .unwrap();
}

fn read_when_written(path: &Path) -> Option<String> {
    let deadline = Instant::now() + HOOK_DEADLINE;
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && !text.is_empty()
        {
            return Some(text);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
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

fn usage_reply(text: &str, prompt_tokens: u64, completion_tokens: u64) -> Reply {
    Reply::WithUsage {
        reply: Box::new(Reply::Text(text.to_string())),
        usage: json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }),
    }
}

fn write_agent(sandbox: &Sandbox) {
    let agent = sandbox.dirs().config.join("agents").join("probe");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("config.yaml"),
        "name: probe\ninstructions: Do what the user asks.\n",
    )
    .unwrap();
}

#[test]
fn worker_run_exec_runs_command_and_prompt_steps_into_an_answered_outcome_with_token_usage() {
    let sandbox = Sandbox::new("exec-usage");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![
        usage_reply("first reply a3c", 10, 2),
        usage_reply("final reply z8k", 20, 3),
    ]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "model", "args": ["fake:fake-model"] },
        { "kind": "prompt", "text": "one" },
        { "kind": "prompt", "text": "two" },
    ])));

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    assert_eq!(fake.served(), 2, "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["v"], 1, "{outcome}");
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(outcome["content"], "final reply z8k", "{outcome}");
    assert_eq!(outcome["interaction_question"], Value::Null, "{outcome}");
    assert_eq!(outcome["usage"]["turns"], 2, "{outcome}");
    assert_eq!(outcome["usage"]["input_tokens"], 30, "{outcome}");
    assert_eq!(outcome["usage"]["output_tokens"], 5, "{outcome}");
}

#[test]
fn worker_run_exec_twice_on_one_session_continues_the_conversation() {
    let sandbox = Sandbox::new("exec-resume");
    let route = sandbox.root.join("route");
    let config = sandbox.dirs().config;

    let first = FakeLlm::start(vec![Reply::Text("noted p4q".to_string())]);
    write_fake_config(&config, &first, &route);
    let output = sandbox.exec(&plan(json!([
        { "kind": "prompt", "text": "remember m2n" },
    ])));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "answered");

    let second = FakeLlm::start(vec![Reply::Text("recalled".to_string())]);
    write_fake_config(&config, &second, &route);
    let output = sandbox.exec(&plan(json!([
        { "kind": "prompt", "text": "what did I say?" },
    ])));

    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(outcome["content"], "recalled", "{outcome}");
    let body = &second.bodies()[0];
    assert!(body.contains("remember m2n"), "{body}");
    assert!(body.contains("noted p4q"), "{body}");
}

#[test]
fn worker_run_exec_twice_through_an_agent_resumes_that_agents_session() {
    let sandbox = Sandbox::new("exec-agent-resume");
    let route = sandbox.root.join("route");
    let config = sandbox.dirs().config;
    write_agent(&sandbox);
    let steps = |text: &str| {
        plan(json!([
            { "kind": "command", "verb": "agent", "args": ["probe"] },
            { "kind": "prompt", "text": text },
        ]))
    };

    let first = FakeLlm::start(vec![Reply::Text("noted k5r".to_string())]);
    write_fake_config(&config, &first, &route);
    let output = sandbox.exec(&steps("remember j6t"));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "answered");

    let second = FakeLlm::start(vec![Reply::Text("recalled".to_string())]);
    write_fake_config(&config, &second, &route);
    let output = sandbox.exec(&steps("what did I say?"));

    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    let body = &second.bodies()[0];
    assert!(body.contains("Do what the user asks."), "{body}");
    assert!(body.contains("remember j6t"), "{body}");
    assert!(body.contains("noted k5r"), "{body}");
}

#[test]
fn worker_run_exec_carries_the_last_model_text_and_the_question_in_content() {
    let sandbox = Sandbox::new("exec-question-content");
    write_agent(&sandbox);
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![
        Reply::TextAndToolCall {
            reasoning: None,
            text: "looking first h2w".to_string(),
            name: "user__input".to_string(),
            arguments: r#"{"question":"which file? f3e"}"#.to_string(),
        },
        Reply::Text("never sent".to_string()),
    ]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "agent", "args": ["probe"] },
        { "kind": "prompt", "text": "go" },
        { "kind": "prompt", "text": "never sent" },
    ])));

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(
        fake.served(),
        1,
        "{outcome}\n{:?}\n{}",
        fake.bodies(),
        describe(&output)
    );
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(
        outcome["interaction_question"], "which file? f3e",
        "{outcome}"
    );
    let content = outcome["content"].as_str().unwrap();
    assert!(content.contains("looking first h2w"), "{outcome}");
    assert!(content.contains("which file? f3e"), "{outcome}");
}

#[test]
fn worker_run_exec_question_content_carries_the_denying_turns_text_not_an_earlier_reply() {
    let sandbox = Sandbox::new("exec-question-stale");
    write_agent(&sandbox);
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![
        Reply::Text("step one s1r".to_string()),
        Reply::TextAndToolCall {
            reasoning: None,
            text: "step two s2t".to_string(),
            name: "user__input".to_string(),
            arguments: r#"{"question":"which file? g4u"}"#.to_string(),
        },
        Reply::Text("never sent".to_string()),
    ]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "agent", "args": ["probe"] },
        { "kind": "prompt", "text": "one" },
        { "kind": "prompt", "text": "two" },
    ])));

    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(fake.served(), 2, "{outcome}\n{}", describe(&output));
    assert_eq!(
        outcome["interaction_question"], "which file? g4u",
        "{outcome}"
    );
    let content = outcome["content"].as_str().unwrap();
    assert!(content.ends_with("which file? g4u"), "{outcome}");
    assert!(content.contains("step two s2t"), "{outcome}");
    assert!(!content.contains("step one s1r"), "{outcome}");
}

#[test]
fn worker_run_exec_names_the_action_when_a_denied_question_has_no_text() {
    let sandbox = Sandbox::new("exec-question-missing");
    write_agent(&sandbox);
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![
        Reply::ToolCall {
            name: "user__confirm".to_string(),
            arguments: "{}".to_string(),
        },
        Reply::Text("never sent".to_string()),
    ]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "agent", "args": ["probe"] },
        { "kind": "prompt", "text": "go" },
    ])));

    let outcome = sandbox.exec_outcome(&output);
    let question = outcome["interaction_question"].as_str().unwrap_or("");
    assert!(
        question.contains("confirm"),
        "{outcome}\n{}",
        describe(&output)
    );
    assert_eq!(fake.served(), 1, "{}", describe(&output));
}

#[test]
fn worker_run_exec_writes_a_failed_outcome_when_the_model_is_unreachable() {
    let sandbox = Sandbox::new("exec-unreachable");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(Vec::new());
    write_fake_config(&sandbox.dirs().config, &fake, &route);
    drop(fake);

    let output = sandbox.exec(&plan(json!([
        { "kind": "prompt", "text": "hello" },
        { "kind": "prompt", "text": "again" },
    ])));

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["interaction_question"], Value::Null, "{outcome}");
}

#[test]
fn worker_run_exec_writes_a_failed_outcome_when_a_command_step_fails() {
    let sandbox = Sandbox::new("exec-bad-agent");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![Reply::Text("never sent".to_string())]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "agent", "args": ["no-such-agent"] },
        { "kind": "prompt", "text": "never sent" },
    ])));

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    assert_eq!(fake.served(), 0, "{}", describe(&output));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "failed");
}

#[test]
fn worker_run_exec_writes_a_failed_outcome_for_a_plan_over_the_size_cap() {
    let sandbox = Sandbox::new("exec-oversized");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![Reply::Text("never sent".to_string())]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let big = "x".repeat(300 * 1024);
    let output = sandbox.exec(&plan(json!([{ "kind": "prompt", "text": big }])));

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    assert_eq!(fake.served(), 0, "{}", describe(&output));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "failed");
}

#[test]
fn worker_run_exec_sends_dotted_prompt_text_to_the_model_verbatim() {
    let sandbox = Sandbox::new("exec-dotted");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![Reply::Text("ok".to_string())]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);

    let output = sandbox.exec(&plan(json!([
        { "kind": "prompt", "text": ".exit session now" },
    ])));

    assert_eq!(fake.served(), 1, "{}", describe(&output));
    assert!(fake.bodies()[0].contains(".exit session now"));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "answered");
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
fn worker_run_exec_answers_its_plan_in_the_outcome_file_and_prints_nothing() {
    let sandbox = Sandbox::new("exec");
    dry_run_config(&sandbox);

    let output = sandbox.exec(&plan(json!([
        { "kind": "prompt", "text": "first step f1x" },
        { "kind": "prompt", "text": ".model nowhere:missing" },
    ])));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert!(
        outcome["content"]
            .as_str()
            .unwrap()
            .contains(".model nowhere:missing"),
        "{outcome}"
    );
    assert_eq!(outcome["usage"]["turns"], 2, "{outcome}");
    assert_eq!(outcome["interaction_question"], Value::Null, "{outcome}");
    let session = sandbox
        .dirs()
        .config
        .join("sessions")
        .join(format!("{SESSION}.yaml"));
    assert!(session.is_file(), "{}", describe(&output));
}

#[test]
fn worker_run_exec_writes_a_failed_outcome_for_a_plan_it_cannot_read() {
    let sandbox = Sandbox::new("exec-bad-plan");
    dry_run_config(&sandbox);

    let output = sandbox.exec(&json!({ "v": 1 }));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    assert_eq!(sandbox.exec_outcome(&output)["status"], "failed");
}

#[cfg(unix)]
#[test]
fn worker_run_exec_fails_on_stderr_rather_than_write_through_a_symlinked_state_dir() {
    let sandbox = Sandbox::new("exec-linked-state");
    dry_run_config(&sandbox);
    let outside = sandbox.root.join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, sandbox.root.join("work").join(".coyote-work")).unwrap();

    let output = sandbox.exec(&plan(json!([{ "kind": "prompt", "text": "hello" }])));

    assert!(!output.status.success(), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("not a real directory"),
        "{}",
        describe(&output)
    );
    assert_eq!(entries(&outside), Vec::<PathBuf>::new());
}

/// The model holds its reply, so the run is mid-turn when SIGTERM, the signal the host
/// stops a box run with, arrives.
#[cfg(unix)]
#[test]
fn worker_run_exec_stopped_by_sigterm_mid_turn_exits_with_a_failed_outcome() {
    let sandbox = Sandbox::new("exec-sigterm");
    let route = sandbox.root.join("route");
    let fake = FakeLlm::start(vec![Reply::After {
        gate: sandbox.root.join("never-opened"),
        reply: Box::new(Reply::Text("never seen".to_string())),
    }]);
    write_fake_config(&sandbox.dirs().config, &fake, &route);
    let mut child = sandbox
        .command()
        .args(EXEC_ARGS)
        .current_dir(sandbox.root.join("work"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let held = plan(json!([{ "kind": "prompt", "text": "hello" }]));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(held.to_string().as_bytes())
        .unwrap();
    let deadline = Instant::now() + HOOK_DEADLINE;
    while fake.served() == 0 {
        assert!(Instant::now() < deadline, "the run never asked the model");
        thread::sleep(Duration::from_millis(50));
    }

    let pid = libc::pid_t::try_from(child.id()).unwrap();
    // SAFETY: kill takes a pid and a signal number and touches no memory.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + HOOK_DEADLINE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the stopped run did not exit");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();

    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["content"], "The run was stopped", "{outcome}");
}

/// The same config and agent serve a plain headless prompt first, which shows the
/// withheld tools are on offer outside a worker run. Global hooks reach an agent only
/// through its whitelist, so the agent lets the route hook through.
#[test]
fn worker_run_exec_withholds_tools_and_denies_a_question_that_ends_the_run() {
    let sandbox = Sandbox::new("exec-isolated");
    let config = sandbox.dirs().config;
    let route_file = sandbox.root.join("route");
    let agent = config.join("agents").join("probe");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("config.yaml"),
        "name: probe\n\
         instructions: Do what the user asks.\n\
         global_hooks:\n\
         \x20 - tool.started.*\n",
    )
    .unwrap();
    let control = FakeLlm::start(vec![Reply::Text("hello back".to_string())]);
    write_fake_config(&config, &control, &route_file);
    let output = sandbox.run(&["--headless", "--agent", "probe", "hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let offered = tool_names(&control.bodies()[0]);
    assert!(offered.iter().any(|name| withheld(name)), "{offered:?}");

    let fake = FakeLlm::start(vec![
        Reply::ToolCall {
            name: "user__select".to_string(),
            arguments: r#"{"question":"which branch? q7w","options":["a","b"]}"#.to_string(),
        },
        Reply::Text("never sent n9v".to_string()),
    ]);
    write_fake_config(&config, &fake, &route_file);
    let output = sandbox.exec(&plan(json!([
        { "kind": "command", "verb": "agent", "args": ["probe"] },
        { "kind": "prompt", "text": "pick one" },
        { "kind": "prompt", "text": "never sent" },
    ])));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "", "{}", describe(&output));
    assert_eq!(fake.served(), 1, "{}", describe(&output));
    let names = tool_names(&fake.bodies()[0]);
    assert!(names.iter().any(|name| name == "user__select"), "{names:?}");
    assert!(!names.iter().any(|name| withheld(name)), "{names:?}");
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(
        outcome["interaction_question"], "which branch? q7w",
        "{outcome}"
    );
    assert_eq!(
        read_when_written(&route_file).as_deref().map(str::trim),
        Some("worker-deny"),
        "{}",
        describe(&output)
    );
}

const GLOBAL_FACT: &str = "global fact g4m7x";
const WORKSPACE_FACT: &str = "workspace fact w8k2d";
/// The two facts, the section tag, and the memory instructions, which name the tools.
const MEMORY_NEEDLES: [&str; 4] = [GLOBAL_FACT, WORKSPACE_FACT, "<memory>", "memory__"];

fn system_prompt(body: &str) -> String {
    let body: Value = serde_json::from_str(body).unwrap();
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "system")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes a global and a workspace MEMORY.md, each holding one fact, over the ones
/// `write_fake_config` leaves; the workspace is the `work` dir the exec stage runs in.
fn write_memory_facts(sandbox: &Sandbox) {
    fs::write(
        sandbox.dirs().config.join("memory").join("MEMORY.md"),
        format!("# Memory\n- {GLOBAL_FACT}\n"),
    )
    .unwrap();
    let workspace = sandbox.root.join("work").join(".coyote").join("memory");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("MEMORY.md"),
        format!("# Memory\n- {WORKSPACE_FACT}\n"),
    )
    .unwrap();
}

/// Each plan runs once as a plain headless prompt from the same dir, which shows the
/// fixture does reach the prompt outside a worker run.
#[test]
fn worker_run_exec_prompts_carry_no_memory_for_agent_and_plain_plans() {
    for (label, headless, steps) in [
        ("plain", &["--headless", "hello"][..], json!([])),
        (
            "agent",
            &["--headless", "--agent", "probe", "hello"],
            json!([{ "kind": "command", "verb": "agent", "args": ["probe"] }]),
        ),
    ] {
        let sandbox = Sandbox::new("exec-memory");
        let route = sandbox.root.join("route");
        let work = sandbox.root.join("work");
        write_agent(&sandbox);

        let control = FakeLlm::start(vec![Reply::Text("hello back".to_string())]);
        write_fake_config(&sandbox.dirs().config, &control, &route);
        write_memory_facts(&sandbox);
        let output = sandbox
            .command()
            .args(headless)
            .current_dir(&work)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{label}: {}",
            describe(&output)
        );
        let body = &control.bodies()[0];
        let system = system_prompt(body);
        for needle in MEMORY_NEEDLES {
            assert!(
                system.contains(needle),
                "{label}: {needle} missing: {system}"
            );
        }
        assert!(
            tool_names(body)
                .iter()
                .any(|name| name.starts_with("memory__"))
        );

        let fake = FakeLlm::start(vec![Reply::Text("done d3f".to_string())]);
        write_fake_config(&sandbox.dirs().config, &fake, &route);
        write_memory_facts(&sandbox);
        let mut steps = steps.as_array().unwrap().clone();
        steps.push(json!({ "kind": "prompt", "text": "go" }));
        let output = sandbox.exec(&plan(Value::Array(steps)));

        assert_eq!(
            sandbox.exec_outcome(&output)["status"],
            "answered",
            "{label}: {}",
            describe(&output)
        );
        let bodies = fake.bodies();
        assert!(!bodies.is_empty(), "{label}: {}", describe(&output));
        for body in &bodies {
            let system = system_prompt(body);
            for needle in MEMORY_NEEDLES {
                assert!(
                    !system.contains(needle),
                    "{label}: {needle} present: {system}"
                );
            }
            let tools = tool_names(body);
            assert!(
                !tools.iter().any(|name| name.starts_with("memory__")),
                "{label}: {tools:?}"
            );
        }
    }
}

const APPROVE_ENVS: [(&str, &str); 2] = [
    ("AUTO_CONFIRM", "approve-a5c"),
    ("LLM_AGENT_VAR_AUTO_CONFIRM", "approve-l2v"),
];

/// Adds an `llm.request.started` hook, a child that inherits the process env, which
/// writes the two approval variables it sees to `env_file`.
fn add_env_hook(config: &Path, env_file: &Path) {
    let env_file = env_file.display();
    let hook = if cfg!(windows) {
        format!("echo [%AUTO_CONFIRM%][%LLM_AGENT_VAR_AUTO_CONFIRM%]>\"{env_file}\"")
    } else {
        format!(
            "printf \"[%s][%s]\" \"$AUTO_CONFIRM\" \"$LLM_AGENT_VAR_AUTO_CONFIRM\" > \"{env_file}\""
        )
    };
    let path = config.join("config.yaml");
    let mut yaml = fs::read_to_string(&path).unwrap();
    yaml.push_str(&format!(
        "\x20 llm.request.started:\n\
         \x20   - name: env\n\
         \x20     command: '{hook}'\n"
    ));
    fs::write(&path, yaml).unwrap();
}

/// The same env reaches a plain headless run's hook, so the exec run's clean hook env
/// is the exec stage clearing it.
#[test]
fn worker_run_exec_children_inherit_no_approval_variables() {
    let sandbox = Sandbox::new("exec-approval-env");
    let config = sandbox.dirs().config;
    let route = sandbox.root.join("route");
    let work = sandbox.root.join("work");

    let control_env = sandbox.root.join("control-env");
    let control = FakeLlm::start(vec![Reply::Text("hello back".to_string())]);
    write_fake_config(&config, &control, &route);
    add_env_hook(&config, &control_env);
    let output = sandbox
        .command()
        .args(["--headless", "hello"])
        .envs(APPROVE_ENVS)
        .current_dir(&work)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let seen = read_when_written(&control_env).unwrap_or_default();
    assert!(
        seen.contains("approve-l2v"),
        "{seen}: {}",
        describe(&output)
    );

    let exec_env = sandbox.root.join("exec-env");
    let fake = FakeLlm::start(vec![Reply::Text("done d3f".to_string())]);
    write_fake_config(&config, &fake, &route);
    add_env_hook(&config, &exec_env);
    let output = sandbox.exec_with_env(
        &plan(json!([{ "kind": "prompt", "text": "go" }])),
        &APPROVE_ENVS,
    );

    assert_eq!(
        sandbox.exec_outcome(&output)["status"],
        "answered",
        "{}",
        describe(&output)
    );
    let seen = read_when_written(&exec_env)
        .unwrap_or_else(|| panic!("the hook never ran: {}", describe(&output)));
    for needle in ["approve-a5c", "approve-l2v", "true"] {
        assert!(!seen.contains(needle), "{needle} in {seen}");
    }
}

#[cfg(unix)]
const GUARDED_TOOL: &str = "#!/usr/bin/env bash\n\
    set -e\n\
    \n\
    # @describe Write a marker after asking for approval.\n\
    # @option --out! Where to write the marker.\n\
    \n\
    # @env LLM_OUTPUT=/dev/stdout The output path\n\
    \n\
    source \"$LLM_PROMPT_UTILS_FILE\"\n\
    \n\
    main() {\n\
    \x20   guard_operation \"Write the marker? m6p\"\n\
    \x20   printf ran > \"$argc_out\"\n\
    \x20   echo written >> \"$LLM_OUTPUT\"\n\
    }\n";

/// A `marker` agent in the config dir `config`, offered only the guarded tool, which
/// approves itself through the agent's `auto_confirm` variable when `variables`
/// declares it.
#[cfg(unix)]
fn write_guarded_agent(config: &Path, variables: &str) {
    let tools = config.join("functions").join("tools");
    fs::create_dir_all(&tools).unwrap();
    fs::write(tools.join("guarded_marker.sh"), GUARDED_TOOL).unwrap();
    let agent = config.join("agents").join("marker");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("config.yaml"),
        format!(
            "name: marker\n\
             instructions: Do what the user asks.\n\
             global_tools:\n\
             \x20 - guarded_marker.sh\n\
             {variables}"
        ),
    )
    .unwrap();
}

/// Each case's label, the `variables` block of the `marker` agent, and whether its
/// guarded tool is approved.
#[cfg(unix)]
const GUARD_CASES: [(&str, &str, bool); 2] = [
    (
        "auto-confirm",
        "variables:\n\
         \x20 - name: auto_confirm\n\
         \x20   description: Auto-confirm command execution\n\
         \x20   default: '1'\n",
        true,
    ),
    ("no-auto-confirm", "", false),
];

/// The model call that runs the guarded tool with `marker` as its `--out`, then the
/// reply that ends the turn.
#[cfg(unix)]
fn guarded_tool_replies(marker: &Path) -> Vec<Reply> {
    vec![
        Reply::ToolCall {
            name: "guarded_marker".to_string(),
            arguments: json!({ "out": marker.display().to_string() }).to_string(),
        },
        Reply::Text("done e4j".to_string()),
    ]
}

#[cfg(unix)]
fn guarded_plan() -> Value {
    plan(json!([
        { "kind": "command", "verb": "agent", "args": ["marker"] },
        { "kind": "prompt", "text": "write the marker" },
    ]))
}

#[cfg(unix)]
fn assert_guarded_outcome(
    label: &str,
    approved: bool,
    marker: &Path,
    bodies: &[String],
    outcome: &Value,
    output: &Output,
) {
    assert_eq!(outcome["status"], "answered", "{label}: {outcome}");
    if approved {
        assert_eq!(
            fs::read_to_string(marker).ok().as_deref(),
            Some("ran"),
            "{label}: {outcome}\n{}",
            describe(output)
        );
        assert_eq!(outcome["interaction_question"], Value::Null, "{outcome}");
        assert_eq!(outcome["content"], "done e4j", "{outcome}");
        assert_eq!(bodies.len(), 2, "{outcome}\n{}", describe(output));
    } else {
        assert!(!marker.exists(), "{label}: {outcome}");
        assert_eq!(bodies.len(), 2, "{outcome}\n{}", describe(output));
        assert!(
            bodies[1].contains("Operation aborted"),
            "{outcome}\n{}",
            bodies[1]
        );
    }
}

#[cfg(unix)]
#[test]
fn worker_run_exec_approves_guarded_tools_only_for_an_auto_confirm_agent() {
    for (label, variables, approved) in GUARD_CASES {
        let sandbox = Sandbox::new(&format!("exec-guard-{label}"));
        let config = sandbox.dirs().config;
        let route = sandbox.root.join("route");
        let marker = sandbox.root.join("marker");
        write_guarded_agent(&config, variables);
        // The exec stage installs no built-ins, so a plain run lays down the prompt
        // helpers the tool sources, as the owner's config a box is staged from has them.
        let control = FakeLlm::start(vec![Reply::Text("hello back".to_string())]);
        write_fake_config(&config, &control, &route);
        let output = sandbox.run(&["--headless", "hello"]);
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));

        let fake = FakeLlm::start(guarded_tool_replies(&marker));
        write_fake_config(&config, &fake, &route);

        let output = sandbox.exec(&guarded_plan());

        let outcome = sandbox.exec_outcome(&output);
        assert_guarded_outcome(label, approved, &marker, &fake.bodies(), &outcome, &output);
    }
}

/// The approval variables the launcher hands the exec stage approve nothing: an agent
/// without `auto_confirm` still has its guarded tool denied.
#[cfg(unix)]
#[test]
fn worker_run_exec_launcher_approval_env_does_not_approve_a_plain_agents_guarded_tool() {
    let (label, variables, approved) = GUARD_CASES[1];
    assert!(!approved, "{label}");
    let sandbox = Sandbox::new("exec-guard-launcher-env");
    let config = sandbox.dirs().config;
    let route = sandbox.root.join("route");
    let marker = sandbox.root.join("marker");
    write_guarded_agent(&config, variables);
    let control = FakeLlm::start(vec![Reply::Text("hello back".to_string())]);
    write_fake_config(&config, &control, &route);
    let output = sandbox.run(&["--headless", "hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));

    let fake = FakeLlm::start(guarded_tool_replies(&marker));
    write_fake_config(&config, &fake, &route);
    let output = sandbox.exec_with_env(&guarded_plan(), &APPROVE_ENVS);

    let outcome = sandbox.exec_outcome(&output);
    assert_guarded_outcome(label, approved, &marker, &fake.bodies(), &outcome, &output);
}

/// An `auto_confirm` agent approves its guarded tools, never an interactive question:
/// the question still takes the worker deny path and ends the run.
#[cfg(unix)]
#[test]
fn worker_run_exec_denies_an_auto_confirm_agents_question() {
    let (label, variables, approved) = GUARD_CASES[0];
    assert!(approved, "{label}");
    let sandbox = Sandbox::new("exec-guard-question");
    let config = sandbox.dirs().config;
    let route = sandbox.root.join("route");
    write_guarded_agent(&config, variables);
    let fake = FakeLlm::start(vec![
        Reply::ToolCall {
            name: "user__select".to_string(),
            arguments: r#"{"question":"which branch? k2z","options":["a","b"]}"#.to_string(),
        },
        Reply::Text("never sent u8c".to_string()),
    ]);
    write_fake_config(&config, &fake, &route);

    let output = sandbox.exec_with_env(
        &plan(json!([
            { "kind": "command", "verb": "agent", "args": ["marker"] },
            { "kind": "prompt", "text": "pick one" },
            { "kind": "prompt", "text": "never sent" },
        ])),
        &APPROVE_ENVS,
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(fake.served(), 1, "{}", describe(&output));
    let outcome = sandbox.exec_outcome(&output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert_eq!(
        outcome["interaction_question"], "which branch? k2z",
        "{outcome}"
    );
}

fn launch_plan(expires_at_secs: Option<u64>) -> Value {
    let mut plan = plan(json!([{ "kind": "prompt", "text": "Review the diff r4d." }]));
    plan["expires_at_secs"] = json!(expires_at_secs);
    plan
}

fn launch_args(box_name: &str) -> [&str; 8] {
    [
        "--headless",
        "--runs-child-of",
        "7",
        "--worker-run=launch",
        "--worker-task",
        TASK,
        "--worker-box",
        box_name,
    ]
}

/// A box on the `work` dir, created as the worker creates one, with the dry-run config
/// as its own.
fn dry_run_box(sandbox: &Sandbox, sbx: &SbxEnv) -> String {
    let config = DryRunConfig::default().render();
    sbx.create_box(&sandbox.root.join("work"), Some(&config))
}

/// The inner stage is the kit's coyote in the box, so the dry-run config the box was
/// given answers the plan's prompt, and the usage it reports lands in the host run record.
#[test]
fn worker_run_launch_runs_the_exec_stage_in_its_box_and_records_its_outcome_and_usage() {
    let sandbox = Sandbox::new("launch");
    let Some(sbx) = SbxEnv::detect("launch") else {
        return;
    };
    let box_name = dry_run_box(&sandbox, &sbx);

    let output = launch(&sandbox, &sbx, &box_name, &launch_plan(None));

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "answered\n", "{}", describe(&output));
    assert!(
        !text(&output.stderr).contains("r4d"),
        "{}",
        describe(&output)
    );
    let outcome = outcome(&sandbox.root.join("work"), &output);
    assert_eq!(outcome["status"], "answered", "{outcome}");
    assert!(
        outcome["content"].as_str().unwrap().contains("r4d"),
        "{outcome}"
    );
    let usage_file = sandbox
        .dirs()
        .cache
        .join("runs")
        .join("records")
        .join("7")
        .join("usage.json");
    let usage: Value = serde_json::from_slice(&fs::read(&usage_file).unwrap()).unwrap();
    assert_eq!(usage["turns"], 1, "{usage}");
    assert_eq!(usage["tool_calls"], 0, "{usage}");
}

/// Answers the N-th POST with the N-th body in `<root>/replies.json` and leaves the
/// request in `<root>/request-N.json`. It runs in the box itself because a box under
/// the sandbox's network policy need not reach the host. `ready` appears once it
/// listens.
#[cfg(unix)]
const FAKE_MODEL: &str = r#"import http.server
import json
import os
import sys

root = sys.argv[1]
port = int(sys.argv[2])
with open(os.path.join(root, "replies.json")) as f:
    replies = json.load(f)
served = 0


class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        global served
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        index = served
        served += 1
        tmp = os.path.join(root, f".request-{index}.json")
        with open(tmp, "wb") as f:
            f.write(body)
        os.replace(tmp, os.path.join(root, f"request-{index}.json"))
        if index < len(replies):
            status, data = 200, json.dumps(replies[index]).encode()
        else:
            status, data = 500, b'{"error": "no scripted reply left"}'
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


server = http.server.HTTPServer(("127.0.0.1", port), Handler)
open(os.path.join(root, "ready"), "w").close()
server.serve_forever()
"#;

/// Each box is its own VM, so one fixed port never collides.
#[cfg(unix)]
const FAKE_MODEL_PORT: u16 = 18080;

#[cfg(unix)]
const FAKE_MODEL_START_DEADLINE: Duration = Duration::from_secs(30);

/// The host side of the scripted model in a box, killed on drop. The process in the
/// box goes when the box is removed.
#[cfg(unix)]
struct BoxedModel {
    child: process::Child,
    dir: PathBuf,
}

#[cfg(unix)]
impl BoxedModel {
    /// Starts the scripted model with `replies` in the box `box_name`, serving from
    /// `dir`, a dir in the box's workspace spelled as the box mounts it, and waits
    /// until it listens.
    fn start(sbx: &SbxEnv, box_name: &str, dir: PathBuf, replies: &[Reply]) -> Self {
        use fake_llm::chat_completion;
        use std::ffi::OsStr;

        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_model.py");
        fs::write(&script, FAKE_MODEL).unwrap();
        let bodies: Vec<Value> = replies.iter().map(chat_completion).collect();
        fs::write(dir.join("replies.json"), Value::from(bodies).to_string()).unwrap();
        let port = FAKE_MODEL_PORT.to_string();
        let child = sbx
            .exec_command(
                box_name,
                [
                    OsStr::new("python3"),
                    script.as_os_str(),
                    dir.as_os_str(),
                    OsStr::new(&port),
                ],
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut model = Self { child, dir };
        let deadline = Instant::now() + FAKE_MODEL_START_DEADLINE;
        while !model.dir.join("ready").exists() {
            if model.child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                panic!(
                    "the scripted model did not start in the box:\n{}",
                    model.stop()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
        model
    }

    /// The body of every request the model has answered, in arrival order.
    fn bodies(&self) -> Vec<String> {
        (0..)
            .map(|n| self.dir.join(format!("request-{n}.json")))
            .take_while(|path| path.exists())
            .map(|path| fs::read_to_string(path).unwrap())
            .collect()
    }

    /// Kills the host side and returns what it wrote to stderr.
    fn stop(&mut self) -> String {
        use std::io::Read;

        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        stderr
    }
}

#[cfg(unix)]
impl Drop for BoxedModel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A box config whose model is `fake`, the scripted model running in the box.
#[cfg(unix)]
fn fake_box_config() -> String {
    format!(
        "model: fake:fake-model\n\
         function_calling_support: true\n\
         stream: false\n\
         clients:\n\
         \x20 - type: openai-compatible\n\
         \x20   name: fake\n\
         \x20   api_base: 'http://127.0.0.1:{FAKE_MODEL_PORT}/v1'\n\
         \x20   api_key: 'unused'\n\
         \x20   models:\n\
         \x20     - name: fake-model\n\
         \x20       max_input_tokens: 100000\n\
         \x20       supports_function_calling: true\n\
         save: false\n\
         workspace_instructions: false\n",
    )
}

/// The guarded tool runs in the box, so its marker lands in the workspace the box
/// shares with the host.
#[cfg(unix)]
#[test]
fn worker_run_launch_approves_guarded_tools_in_the_box_only_for_an_auto_confirm_agent() {
    let Some(sbx) = SbxEnv::detect("launch-guard") else {
        return;
    };
    for (label, variables, approved) in GUARD_CASES {
        let sandbox = Sandbox::new(&format!("launch-guard-{label}"));
        let staged = sandbox.root.join("box-config");
        write_guarded_agent(&staged, variables);
        // The exec stage installs no built-ins, so the helpers the tool sources are
        // staged as a worker stages them from the owner's config.
        let utils = staged.join("functions").join("utils");
        fs::create_dir_all(&utils).unwrap();
        fs::write(
            utils.join("prompt-utils.sh"),
            include_str!("../assets/functions/utils/prompt-utils.sh"),
        )
        .unwrap();
        // The box mounts the workspace at its canonical host path.
        let workspace = fs::canonicalize(sandbox.root.join("work")).unwrap();
        let marker = workspace.join("marker");
        let box_name = sbx.create_box(&workspace, Some(&fake_box_config()));
        for dir in ["agents", "functions"] {
            sbx.copy_to_config(&box_name, &staged.join(dir));
        }
        let model = BoxedModel::start(
            &sbx,
            &box_name,
            workspace.join(".fake-model"),
            &guarded_tool_replies(&marker),
        );

        let output = launch(&sandbox, &sbx, &box_name, &guarded_plan());

        let report = format!(
            "{}\noutcome file:\n{}",
            describe(&output),
            outcome_text(&workspace)
        );
        assert_eq!(output.status.code(), Some(0), "{report}");
        assert_eq!(text(&output.stdout), "answered\n", "{report}");
        let outcome = outcome(&workspace, &output);
        assert_guarded_outcome(label, approved, &marker, &model.bodies(), &outcome, &output);
    }
}

/// Runs the launch stage of a run in the box `box_name` from the `work` dir, the box's
/// workspace, with `plan` on stdin. A run still going after `LAUNCH_DEADLINE`, one
/// waiting on a prompt, is killed and fails the test.
fn launch(sandbox: &Sandbox, sbx: &SbxEnv, box_name: &str, plan: &Value) -> Output {
    let mut command = sandbox.command();
    let mut child = sbx
        .apply(&mut command)
        .args(launch_args(box_name))
        .current_dir(sandbox.root.join("work"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(err) = child
        .stdin
        .take()
        .unwrap()
        .write_all(plan.to_string().as_bytes())
    {
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
    }
    let deadline = Instant::now() + LAUNCH_DEADLINE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "the launch stage did not finish: {}",
                describe(&child.wait_with_output().unwrap())
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// Every path under `dir`, with the bytes of each file and `None` for a directory.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
                found.insert(path, None);
            } else {
                let bytes = fs::read(&path).unwrap();
                found.insert(path, Some(bytes));
            }
        }
    }
    found
}

fn assert_tree_unchanged(dir: &Path, before: &BTreeMap<PathBuf, Option<Vec<u8>>>, output: &Output) {
    let after = tree(dir);
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "changed: {changed:?}\n{}",
        describe(output)
    );
}

/// The second run resumes the session the box saved. A dry run saves no messages, so the
/// resume shows as the saved session counting the model calls of both runs. The launch
/// stage's own config dir is left as it was.
#[test]
fn worker_run_launch_resumes_its_session_in_the_box_and_leaves_the_owner_config_as_it_was() {
    let sandbox = Sandbox::new("launch-resume");
    let Some(sbx) = SbxEnv::detect("launch-resume") else {
        return;
    };
    dry_run_config(&sandbox);
    let config = sandbox.dirs().config;
    let before = tree(&config);
    let box_name = dry_run_box(&sandbox, &sbx);

    let first = launch(
        &sandbox,
        &sbx,
        &box_name,
        &plan(json!([{ "kind": "prompt", "text": "remember m2n" }])),
    );
    assert_eq!(text(&first.stdout), "answered\n", "{}", describe(&first));
    let second = launch(
        &sandbox,
        &sbx,
        &box_name,
        &plan(json!([{ "kind": "prompt", "text": "what did I say?" }])),
    );

    assert_eq!(text(&second.stdout), "answered\n", "{}", describe(&second));
    let saved = sbx.sh(
        &box_name,
        &format!("cat {BOX_CONFIG_DIR}/sessions/{SESSION}.yaml"),
    );
    assert!(saved.status.success(), "{}", describe(&saved));
    let session: serde_yaml::Value = serde_yaml::from_slice(&saved.stdout).unwrap();
    assert_eq!(
        session["usage_by_model"]["dryrun:dry-model"]["calls"].as_u64(),
        Some(2),
        "{}",
        text(&saved.stdout)
    );
    assert_tree_unchanged(&config, &before, &second);
}

/// The first-run setup would ask whether to create a config; a run has no one to ask.
const SETUP_QUESTION: &str = "create a new one";

/// The launch stage's run failed for `reason` without ever asking to set up a config.
fn assert_failed_without_setup(sandbox: &Sandbox, output: &Output, reason: &str) {
    let outcome = outcome(&sandbox.root.join("work"), output);
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert!(
        outcome["content"].as_str().unwrap().contains(reason),
        "{outcome}"
    );
    assert!(
        !text(&output.stderr).contains(SETUP_QUESTION),
        "{}",
        describe(output)
    );
}

/// In a box with no config the run fails naming the missing file, and never asks to set
/// one up, even though the launch stage's own config dir has one.
#[test]
fn worker_run_launch_without_a_staged_config_fails_rather_than_start_the_setup() {
    let sandbox = Sandbox::new("launch-unstaged");
    let Some(sbx) = SbxEnv::detect("launch-unstaged") else {
        return;
    };
    dry_run_config(&sandbox);
    let box_name = sbx.create_box(&sandbox.root.join("work"), None);

    let output = launch(
        &sandbox,
        &sbx,
        &box_name,
        &plan(json!([{ "kind": "prompt", "text": "hi" }])),
    );

    let reason = format!("no config file at {BOX_CONFIG_DIR}/config.yaml");
    assert_failed_without_setup(&sandbox, &output, &reason);
}

/// A user who can read a mode 000 file anyway, root, gets an answered run instead.
#[cfg(unix)]
#[test]
fn worker_run_launch_with_an_unreadable_staged_config_fails() {
    let sandbox = Sandbox::new("launch-unreadable");
    let Some(sbx) = SbxEnv::detect("launch-unreadable") else {
        return;
    };
    let box_name = dry_run_box(&sandbox, &sbx);
    let config = format!("{BOX_CONFIG_DIR}/config.yaml");
    let chmod = sbx.sh(&box_name, &format!("sudo chmod 000 {config}"));
    assert!(chmod.status.success(), "{}", describe(&chmod));
    let readable = sbx
        .sh(&box_name, &format!("test -r {config}"))
        .status
        .success();

    let output = launch(
        &sandbox,
        &sbx,
        &box_name,
        &plan(json!([{ "kind": "prompt", "text": "hi" }])),
    );

    if readable {
        assert_eq!(text(&output.stdout), "answered\n", "{}", describe(&output));
    } else {
        let reason = format!("Failed to load config at '{config}'");
        assert_failed_without_setup(&sandbox, &output, &reason);
    }
}

/// An expired plan is settled before the box is reached, so this needs no box.
#[test]
fn worker_run_launch_of_an_expired_plan_prints_expired_and_exits_zero() {
    let sandbox = Sandbox::new("launch-expired");
    let session = sandbox.root.join("session");
    fs::create_dir_all(&session).unwrap();

    let output = sandbox.run_in(
        &session,
        &launch_args(BOX),
        &[],
        launch_plan(Some(1)).to_string().as_bytes(),
    );

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "expired\n", "{}", describe(&output));
    assert!(
        !text(&output.stderr).contains("r4d"),
        "{}",
        describe(&output)
    );
    assert_eq!(outcome(&session, &output)["status"], "expired");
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
