//! The mesh around `coyote --acp-server`, read from the real process: the
//! temporary session `session/new` opens joins the mesh and fires
//! `mesh.started`, and the node stops with `mesh.stopped` whether the client
//! closes stdin or the process is SIGTERM'd while stdin is still open. A
//! signalled server exits within the runs daemon's kill grace, and stdout
//! carries nothing but JSON-RPC throughout.
//!
//! The node joins a loopback listener this test owns, so nothing leaves the
//! machine. Hook commands and the signal are unix-only, so the file is too.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::mesh::{
    MESH_STARTED, MESH_STOPPED, OpenOnDrop, POLL, Probe, SIGTERM_EXIT_LIMIT, SilentRelay,
    terminate_within,
};
use serde_json::Value;

const INITIALIZE: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"name":"test","version":"0.1.0"}}"#;
const SESSION_NEW: &str = r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}"#;
const SESSION_PROMPT: &str = r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"hi"}]}}"#;
const REPLY: &str = "hello from the fake model";
/// How long a response, an exit after end of file, or stdout closing may take.
const RESPONSE_DEADLINE: Duration = Duration::from_secs(30);

/// A running `--acp-server` with stdin held open until `close_stdin` or drop.
/// Its stdout lines arrive through a channel and its stderr collects in a
/// buffer, both read on threads so a full pipe never blocks the server.
/// Dropping it kills the process, so a failed assertion leaves none behind.
struct AcpChild {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout: Vec<String>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl AcpChild {
    fn spawn(probe: &Probe) -> Self {
        let mut child = probe
            .command(&["--acp-server"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stderr);
        let mut pipe = child.stderr.take().unwrap();
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                sink.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            stdout: Vec::new(),
            stderr,
        }
    }

    fn send(&mut self, request: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is still open");
        writeln!(stdin, "{request}").unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Reads stdout until the response to request `id` arrives.
    fn response(&mut self, id: u64, probe: &Probe) -> Value {
        let deadline = Instant::now() + RESPONSE_DEADLINE;
        loop {
            if let Some(response) = self
                .stdout
                .iter()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|value| value["id"] == id)
            {
                return response;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.stdout.push(line),
                Err(err) => panic!(
                    "no response to request {id} ({err:?})\n{}",
                    self.transcript(probe)
                ),
            }
        }
    }

    fn wait_for_markers(&self, needles: &[&str], probe: &Probe) {
        if let Err(why) = probe.wait_for_markers(needles) {
            panic!("{why}\n{}", self.transcript(probe));
        }
    }

    /// Polls for the exit that follows end of file on stdin.
    fn wait_for_exit(&mut self, probe: &Probe) -> ExitStatus {
        let deadline = Instant::now() + RESPONSE_DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                panic!(
                    "still running {RESPONSE_DEADLINE:?} after end of file on stdin\n{}",
                    self.transcript(probe)
                );
            }
            thread::sleep(POLL);
        }
    }

    /// Every stdout line once the stream has closed, each checked to be a
    /// JSON-RPC 2.0 message.
    fn json_rpc_lines(&mut self, probe: &Probe) -> Vec<Value> {
        let deadline = Instant::now() + RESPONSE_DEADLINE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.stdout.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "stdout still open {RESPONSE_DEADLINE:?} after the exit\n{}",
                    self.transcript(probe)
                ),
            }
        }
        self.stdout
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap_or_else(|err| {
                    panic!("not JSON ({err}): {line:?}\n{}", self.transcript(probe))
                });
                assert_eq!(value["jsonrpc"], "2.0", "{}", self.transcript(probe));
                value
            })
            .collect()
    }

    fn transcript(&self, probe: &Probe) -> String {
        format!(
            "stdout:\n{}\nstderr:\n{}\nhooks: {:?}",
            self.stdout.join("\n"),
            String::from_utf8_lossy(&self.stderr.lock().unwrap()),
            probe.markers()
        )
    }
}

impl Drop for AcpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ids(lines: &[Value]) -> Vec<&Value> {
    lines.iter().map(|line| &line["id"]).collect()
}

#[test]
fn sigterm_with_stdin_held_open_exits_within_the_grace_and_stops_the_mesh() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut acp = AcpChild::spawn(&probe);
    acp.send(INITIALIZE);
    acp.send(SESSION_NEW);
    let session = acp.response(2, &probe);
    assert!(
        session.get("result").is_some(),
        "{}",
        acp.transcript(&probe)
    );
    acp.wait_for_markers(&[MESH_STARTED], &probe);

    assert!(
        terminate_within(&mut acp.child, SIGTERM_EXIT_LIMIT),
        "still running {SIGTERM_EXIT_LIMIT:?} after SIGTERM with stdin open\n{}",
        acp.transcript(&probe)
    );
    let status = acp.child.try_wait().unwrap();

    if let Err(why) = probe.wait_for_markers(&[MESH_STOPPED]) {
        panic!("{why}\nexit: {status:?}\n{}", acp.transcript(&probe));
    }
    let lines = acp.json_rpc_lines(&probe);
    assert_eq!(ids(&lines), [1, 2], "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STARTED), 1, "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STOPPED), 1, "{}", acp.transcript(&probe));
}

#[test]
fn session_new_starts_the_mesh_and_end_of_file_stops_it_before_a_clean_exit() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut acp = AcpChild::spawn(&probe);
    acp.send(SESSION_NEW);
    acp.response(2, &probe);
    acp.wait_for_markers(&[MESH_STARTED], &probe);
    acp.close_stdin();
    let status = acp.wait_for_exit(&probe);

    assert!(status.success(), "{status:?}\n{}", acp.transcript(&probe));
    acp.wait_for_markers(&[MESH_STOPPED], &probe);
    let lines = acp.json_rpc_lines(&probe);
    assert_eq!(ids(&lines), [2], "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STARTED), 1, "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STOPPED), 1, "{}", acp.transcript(&probe));
}

#[test]
fn a_prompt_exchange_with_the_mesh_on_writes_only_json_rpc_to_stdout() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut acp = AcpChild::spawn(&probe);
    acp.send(INITIALIZE);
    acp.send(SESSION_NEW);
    acp.send(SESSION_PROMPT);
    acp.response(2, &probe);
    acp.wait_for_markers(&[MESH_STARTED], &probe);
    fs::write(probe.gate(), "open").unwrap();
    let prompt = acp.response(3, &probe);
    acp.close_stdin();
    let status = acp.wait_for_exit(&probe);

    let text = acp.transcript(&probe);
    assert!(status.success(), "{status:?}\n{text}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{text}");
    assert_eq!(prompt["result"]["output"], REPLY, "{text}");
    acp.wait_for_markers(&[MESH_STOPPED], &probe);
    let lines = acp.json_rpc_lines(&probe);
    assert_eq!(ids(&lines), [1, 2, 3], "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STARTED), 1, "{}", acp.transcript(&probe));
    assert_eq!(probe.count(MESH_STOPPED), 1, "{}", acp.transcript(&probe));
}

fn joined_lines(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.starts_with("Joined the mesh as"))
        .count()
}

#[test]
fn a_session_that_ends_before_a_post_join_request_says_it_joined_once_on_stderr() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut acp = AcpChild::spawn(&probe);
    acp.send(INITIALIZE);
    acp.send(SESSION_NEW);
    acp.send(SESSION_PROMPT);
    acp.response(2, &probe);
    acp.wait_for_markers(&[MESH_STARTED], &probe);
    fs::write(probe.gate(), "open").unwrap();
    acp.response(3, &probe);
    acp.close_stdin();
    let status = acp.wait_for_exit(&probe);
    acp.wait_for_markers(&[MESH_STOPPED], &probe);
    let lines = acp.json_rpc_lines(&probe);

    let text = acp.transcript(&probe);
    assert!(status.success(), "{status:?}\n{text}");
    assert_eq!(ids(&lines), [1, 2, 3], "{text}");
    let stderr = String::from_utf8_lossy(&acp.stderr.lock().unwrap()).into_owned();
    assert_eq!(joined_lines(&stderr), 1, "{text}");
}

fn wait_for_count(probe: &Probe, marker: &str, times: usize) {
    let deadline = Instant::now() + common::runs::mesh::MARKER_DEADLINE;
    while probe.count(marker) < times {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {times} x {marker}; hooks so far: {:?}",
            probe.markers()
        );
        thread::sleep(POLL);
    }
}

#[test]
fn loading_a_session_another_run_holds_points_at_flags_not_repl_commands() {
    let probe = Probe::new();
    let relay = SilentRelay::start();

    let first = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    probe.write_config(&first, &relay);
    let saved = probe
        .command(&["--headless", "--save-session", "--session", "held", "hi"])
        .output()
        .unwrap();
    assert!(saved.status.success(), "{saved:?}");
    wait_for_count(&probe, MESH_STOPPED, 1);

    let holder_model = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    probe.write_config(&holder_model, &relay);
    let holder = probe
        .command(&["--headless", "--session", "held", "hi"])
        .spawn()
        .unwrap();
    wait_for_count(&probe, MESH_STARTED, 2);

    let acp_model = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    probe.write_config(&acp_model, &relay);
    let mut acp = AcpChild::spawn(&probe);
    acp.send(INITIALIZE);
    acp.send(r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"held"}}"#);
    let loaded = acp.response(2, &probe);
    acp.send(SESSION_PROMPT);
    let prompt = acp.response(3, &probe);
    let refused_before_reply =
        String::from_utf8_lossy(&acp.stderr.lock().unwrap()).contains("another Coyote process");
    acp.close_stdin();
    let status = acp.wait_for_exit(&probe);
    fs::write(probe.gate(), "open").unwrap();
    let held = holder.wait_with_output().unwrap();

    let text = format!("{}\n--- holder ---\n{held:?}", acp.transcript(&probe));
    assert!(loaded.get("result").is_some(), "{text}");
    assert_eq!(prompt["result"]["output"], REPLY, "{text}");
    assert!(refused_before_reply, "{text}");
    assert!(status.success(), "{status:?}\n{text}");
    let stderr = String::from_utf8_lossy(&acp.stderr.lock().unwrap()).into_owned();
    assert!(stderr.contains("another Coyote process"), "{text}");
    assert!(stderr.contains("--no-mesh"), "{text}");
    assert!(!stderr.contains(".mesh on"), "{text}");
    assert!(
        !stderr.contains("turn mesh off in the other process"),
        "{text}"
    );
    assert_eq!(joined_lines(&stderr), 0, "{text}");
    assert!(held.status.success(), "{text}");
}
