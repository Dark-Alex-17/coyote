//! What `--acp-server` writes to stdout over a whole prompt exchange, read
//! from the real process: nothing but JSON-RPC lines, whether the turn is a
//! plain chat under `stream: false` or a run of the active agent's graph.

mod common;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, process, thread};

use common::fake_llm::{FakeLlm, Reply};
use serde_json::Value;

const RUN_DEADLINE: Duration = Duration::from_secs(120);

const EXCHANGE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"name":"test","version":"0.1.0"}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"hi"}]}}"#,
    "\n",
);

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fresh_config_dir(scenario: &str) -> TempDirGuard {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!(
        "coyote-acp-stdout-{scenario}-{}-{unique}",
        process::id()
    ));
    fs::create_dir_all(dir.join("home")).unwrap();
    TempDirGuard(dir)
}

/// A config whose only model is served by `fake`, with `stream: false`.
/// Paths land in single-quoted YAML scalars: double-quoted ones would read
/// the backslashes in a Windows temp path as escapes.
fn write_config(dir: &Path, fake: &FakeLlm) {
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: fake:fake-model\n\
             stream: false\n\
             save_session: false\n\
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
             memory: false\n",
            vault_pass = vault_pass.display(),
            api_base = fake.api_base(),
        ),
    )
    .unwrap();
}

/// A graph agent whose one llm node answers the prompt and whose end node
/// wraps that answer, so its reply differs from anything the model sent.
/// The `session:` block lets it take the session `session/new` opens.
fn write_graph_agent(dir: &Path, name: &str) {
    let agent_dir = dir.join("agents").join(name);
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {name}\n\
             version: \"1.0\"\n\
             description: One llm node.\n\
             initial_state: {{ reply: \"\" }}\n\
             start: ask\n\
             nodes:\n\
             \x20 ask: {{ type: llm, prompt: \"{{{{initial_prompt}}}}\", state_updates: {{ reply: \"{{{{output}}}}\" }}, next: done }}\n\
             \x20 done: {{ type: end, output: \"graph said {{{{reply}}}}\" }}\n\
             session:\n\
             \x20 chat:\n\
             \x20   instructions: Answer.\n"
        ),
    )
    .unwrap();
}

/// Runs `--acp-server` with `args` over `dir`, feeds it the whole exchange
/// and closes stdin, which ends the read loop and the process.
fn run_acp(dir: &Path, args: &[&str]) -> Output {
    let home = dir.join("home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_coyote"));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("COYOTE_") {
            command.env_remove(&key);
        }
    }
    let mut child = command
        .arg("--acp-server")
        .args(args)
        .current_dir(dir)
        .env("COYOTE_CONFIG_DIR", dir)
        .env("COYOTE_CACHE_DIR", dir.join("cache"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("NO_COLOR", "1")
        // Loopback must not be sent through a host proxy.
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("IS_SANDBOX")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(EXCHANGE.as_bytes()).unwrap();
    drop(stdin);

    let deadline = Instant::now() + RUN_DEADLINE;
    let collected = [stdout, stderr].map(|pipe| {
        pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    });
    let [Some(stdout), Some(stderr)] = collected else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("coyote --acp-server {args:?} did not close its output within {RUN_DEADLINE:?}");
    };
    let status = child.wait().unwrap();
    Output {
        status,
        stdout,
        stderr,
    }
}

fn drain(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    rx
}

fn transcript(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Every stdout line parsed as a JSON-RPC 2.0 object; any other byte on
/// stdout fails the case.
fn json_rpc_lines(output: &Output) -> Vec<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with('\n'),
        "stdout must end in a newline:\n{}",
        transcript(output)
    );
    stdout
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("not JSON ({err}): {line:?}\n{}", transcript(output)));
            assert_eq!(value["jsonrpc"], "2.0", "{}", transcript(output));
            value
        })
        .collect()
}

/// The response to the `session/prompt` request, after checking that the
/// exchange produced one response per request and nothing else.
fn prompt_result(output: &Output) -> Value {
    assert!(output.status.success(), "{}", transcript(output));
    let lines = json_rpc_lines(output);
    let ids: Vec<&Value> = lines.iter().map(|line| &line["id"]).collect();
    assert_eq!(ids, [1, 2, 3], "{}", transcript(output));
    lines[2]["result"].clone()
}

#[test]
fn a_prompt_under_stream_false_writes_only_json_rpc_to_stdout() {
    let dir = fresh_config_dir("chat");
    let fake = FakeLlm::start(vec![Reply::Text("plain chat reply".into())]);
    write_config(&dir.0, &fake);

    let output = run_acp(&dir.0, &[]);

    let result = prompt_result(&output);
    assert_eq!(result["stopReason"], "end_turn", "{}", transcript(&output));
    assert_eq!(
        result["output"],
        "plain chat reply",
        "{}",
        transcript(&output)
    );
    let bodies = fake.bodies();
    assert_eq!(bodies.len(), 1, "{}", transcript(&output));
    let request: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(
        request["stream"], true,
        "ACP streams even under `stream: false`"
    );
}

#[test]
fn a_prompt_to_a_graph_agent_returns_the_graph_reply_and_only_json_rpc() {
    let dir = fresh_config_dir("graph");
    let fake = FakeLlm::start(vec![Reply::Text("node answer".into())]);
    write_config(&dir.0, &fake);
    write_graph_agent(&dir.0, "acp-graph");

    let output = run_acp(&dir.0, &["--agent", "acp-graph"]);

    let result = prompt_result(&output);
    assert_eq!(result["stopReason"], "end_turn", "{}", transcript(&output));
    assert_eq!(
        result["output"],
        "graph said node answer",
        "{}",
        transcript(&output)
    );
    assert_eq!(fake.served(), 1, "{}", transcript(&output));
}
