//! The mesh around a one-shot headless run with a session, as a black box:
//! `mesh.enabled: true` joins for the run and leaves at its end, firing
//! `mesh.started` and `mesh.stopped` inside the run's `agent.*` pair, while
//! stdout carries only the reply (or the one `--json` report). A run without a
//! session never joins. SIGTERM mid-turn ends the run as an aborted turn and
//! still stops the node, well inside the runs daemon's kill grace, and a runs
//! child goes through the same path.
//!
//! The model is a fake served from this process whose reply is held until the
//! node is up, so the join never races the end of the run. The node's
//! `mesh.rnsd.port` points at a loopback listener this test owns, held
//! silent, so nothing leaves the machine. Hook commands and the signal are
//! unix-only, so the file is too.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::RunsSandbox;
use serde_json::Value;

const REPLY: &str = "hello from the fake model";
const SESSION: &str = "s";
/// Hooks are fire-and-forget, and a loaded host can take a while to join.
const MARKER_DEADLINE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);
/// How long a SIGTERM'd run may take to exit: the runs daemon's kill grace.
const SIGTERM_EXIT_LIMIT: Duration = Duration::from_secs(5);

const AGENT_STARTED: &str = "AGENT_STARTED";
const AGENT_COMPLETED: &str = "AGENT_COMPLETED";
const AGENT_INTERRUPTED: &str = "AGENT_INTERRUPTED";
const AGENT_FAILED: &str = "AGENT_FAILED";
const MESH_STARTED: &str = "MESH_STARTED";
const MESH_STOPPED: &str = "MESH_STOPPED";

/// A loopback TCP listener that accepts every connection and holds it open,
/// silently, so the node's `mesh.rnsd.port` join has something to connect to.
struct SilentRelay {
    port: u16,
}

impl SilentRelay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        });
        Self { port }
    }
}

/// Creates the fake's gate file when dropped, so a held reply is released
/// even when an assertion panics and the fake's thread can be joined.
struct OpenOnDrop(PathBuf);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "open");
    }
}

/// A sandbox of the run's own, removed on drop: its config dir also holds the
/// fake's gate and the hook log.
struct Probe {
    sandbox: RunsSandbox,
}

impl Probe {
    fn new() -> Self {
        Self {
            sandbox: RunsSandbox::new("cache"),
        }
    }

    fn config_dir(&self) -> PathBuf {
        self.sandbox.config_dir()
    }

    fn gate(&self) -> PathBuf {
        self.config_dir().join("reply-gate")
    }

    fn hook_log(&self) -> PathBuf {
        self.config_dir().join("hooks.log")
    }

    /// A config whose model is `fake`, with every hook appending its marker to
    /// one log in firing order and the mesh on against `relay`. The `agent.*`
    /// hooks fire only for a run under an agent, so the config carries a
    /// `probe` agent that admits every global hook.
    fn write_config(&self, fake: &FakeLlm, relay: &SilentRelay) {
        let config_dir = self.config_dir();
        let agent_dir = config_dir.join("agents").join("probe");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            "name: probe\ninstructions: probe-agent-instructions\nglobal_hooks:\n  - \"*\"\n",
        )
        .unwrap();
        let vault_pass = config_dir.join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        let hooks: String = [
            ("agent.started", AGENT_STARTED),
            ("agent.completed", AGENT_COMPLETED),
            ("agent.interrupted", AGENT_INTERRUPTED),
            ("agent.failed", AGENT_FAILED),
            ("mesh.started", MESH_STARTED),
            ("mesh.stopped", MESH_STOPPED),
        ]
        .iter()
        .map(|(event, marker)| {
            format!(
                "\x20 {event}:\n\
                 \x20   - name: mark\n\
                 \x20     command: 'echo {marker} >> \"{log}\"'\n",
                log = self.hook_log().display()
            )
        })
        .collect();
        fs::write(
            config_dir.join("config.yaml"),
            format!(
                "model: fake:fake-model\n\
                 function_calling_support: true\n\
                 stream: true\n\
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
                 memory: false\n\
                 hooks:\n\
                 {hooks}\
                 mesh:\n\
                 \x20 enabled: true\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {port}}}\n",
                vault_pass = vault_pass.display(),
                api_base = fake.api_base(),
                port = relay.port,
            ),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let cache_dir = self.sandbox.cache_dir();
        let mut cmd = self.sandbox.command();
        cmd.args(args)
            .env("XDG_CACHE_HOME", cache_dir)
            // The rnsd stats reader looks in /etc/reticulum before HOME; this
            // points a debug build at a dir of the test's own.
            .env("COYOTE_TEST_RNSD_CONFIG_DIR", cache_dir.join("rnsd"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn markers(&self) -> Vec<String> {
        fs::read_to_string(self.hook_log())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count(&self, marker: &str) -> usize {
        self.markers().iter().filter(|line| *line == marker).count()
    }

    /// Polls the hook log until every one of `needles` is in it.
    fn wait_for_markers(&self, needles: &[&str]) -> Result<(), String> {
        let deadline = Instant::now() + MARKER_DEADLINE;
        while !needles.iter().all(|needle| self.count(needle) > 0) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for {needles:?}; hooks so far: {:?}",
                    self.markers()
                ));
            }
            thread::sleep(POLL);
        }
        Ok(())
    }
}

/// Kills `child` and fails with what it printed and the hooks so far.
fn fail_with(mut child: Child, probe: &Probe, why: &str) -> ! {
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    panic!("{why}\n{}", transcript(&output, probe));
}

fn transcript(output: &Output, probe: &Probe) -> String {
    format!(
        "status: {:?}\nstdout: {}\nstderr: {}\nhooks: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        probe.markers()
    )
}

/// A mesh run whose reply is held until the node is up: starts the fake and
/// the relay, runs `args`, waits for `mesh.started`, then releases the reply
/// and waits for the exit and the hooks the end of the run fires.
fn run_with_mesh_up(args: &[&str]) -> (Output, Probe) {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let child = probe.command(args).spawn().unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    fs::write(probe.gate(), "open").unwrap();
    let output = child.wait_with_output().unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STOPPED]) {
        panic!("{why}\n{}", transcript(&output, &probe));
    }
    (output, probe)
}

#[test]
fn a_session_run_starts_and_stops_the_mesh_and_prints_only_the_reply() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.count(MESH_STARTED), 1, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn the_mesh_starts_inside_the_agent_pair() {
    let (output, probe) =
        run_with_mesh_up(&["--headless", "--agent", "probe", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_STARTED, MESH_STARTED, MESH_STOPPED, AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    // Each hook runs as its own process, so the lines can land in any order; the
    // firing order is pinned by the bracket tests in src/main.rs.
    let mut markers = probe.markers();
    markers.sort();
    let mut expected = [AGENT_STARTED, MESH_STARTED, MESH_STOPPED, AGENT_COMPLETED];
    expected.sort();
    assert_eq!(markers, expected, "{text}");
}

#[test]
fn a_json_session_run_prints_exactly_one_report() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--json", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut reports = serde_json::Deserializer::from_str(&stdout).into_iter::<Value>();
    let report = reports
        .next()
        .expect("no report on stdout")
        .unwrap_or_else(|err| panic!("stdout is not a report: {err}\n{text}"));
    assert!(reports.next().is_none(), "more than one report\n{text}");
    assert_eq!(report["result"], REPLY, "{text}");
    assert_eq!(probe.count(MESH_STARTED), 1, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn a_runs_child_starts_and_stops_the_mesh_the_same_way() {
    let (output, probe) = run_with_mesh_up(&[
        "--headless",
        "--runs-child-of",
        "7",
        "--session",
        SESSION,
        "hi",
    ]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn a_run_without_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let output = probe
        .command(&["--headless", "--agent", "probe", "hi"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.markers(), [AGENT_STARTED, AGENT_COMPLETED], "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .to_lowercase()
            .contains("mesh"),
        "{text}"
    );
}

#[test]
fn sigterm_mid_turn_exits_as_an_aborted_turn_and_stops_the_mesh() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut child = probe
        .command(&["--headless", "--agent", "probe", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let pid = i32::try_from(child.id()).unwrap();
    // SAFETY: kill takes a pid and a signal number and no pointers.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if signalled.elapsed() > SIGTERM_EXIT_LIMIT {
            fail_with(
                child,
                &probe,
                "still running past the kill grace after SIGTERM",
            );
        }
        thread::sleep(POLL);
    }
    let exited_after = signalled.elapsed();
    let output = child.wait_with_output().unwrap();

    let text = transcript(&output, &probe);
    assert!(
        exited_after <= SIGTERM_EXIT_LIMIT,
        "{exited_after:?}\n{text}"
    );
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED, AGENT_INTERRUPTED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(AGENT_COMPLETED), 0, "{text}");
}

/// Every file under `dir`, recursively, relative to it.
fn files_under(dir: &std::path::Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    found
}

fn session_files(probe: &Probe) -> Vec<String> {
    files_under(&probe.config_dir())
        .into_iter()
        .filter(|path| path.contains("sessions") && path.ends_with(&format!("{SESSION}.yaml")))
        .collect()
}

#[test]
fn usage_probe_an_execute_run_with_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text("echo probe".to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let output = probe
        .command(&["--agent", "probe", "--session", SESSION, "-e", "say hi"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.markers(), [AGENT_STARTED, AGENT_COMPLETED], "{text}");
}

#[test]
fn usage_probe_a_macro_run_with_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);
    let macros = probe.config_dir().join("macros");
    fs::create_dir_all(&macros).unwrap();
    fs::write(macros.join("hello.yaml"), "steps:\n  - hi\n").unwrap();

    let output = probe
        .command(&["--agent", "probe", "--session", SESSION, "--macro", "hello"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.markers(), [AGENT_STARTED, AGENT_COMPLETED], "{text}");
}

#[test]
fn usage_probe_sigterm_mid_turn_stops_a_runs_child_the_same_way() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let mut child = probe
        .command(&[
            "--headless",
            "--runs-child-of",
            "7",
            "--agent",
            "probe",
            "--session",
            SESSION,
            "hi",
        ])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let pid = i32::try_from(child.id()).unwrap();
    // SAFETY: kill takes a pid and a signal number and no pointers.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if signalled.elapsed() > SIGTERM_EXIT_LIMIT {
            fail_with(child, &probe, "runs child still running after SIGTERM");
        }
        thread::sleep(POLL);
    }
    let output = child.wait_with_output().unwrap();

    let text = transcript(&output, &probe);
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED, AGENT_INTERRUPTED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
    assert_eq!(probe.count(AGENT_COMPLETED), 0, "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(REPLY),
        "{text}"
    );
}

#[test]
fn usage_probe_a_saving_mesh_run_saves_its_session_only_when_the_turn_succeeds() {
    // Ok: the session is saved after the mesh stops.
    let (output, probe) =
        run_with_mesh_up(&["--headless", "--save-session", "--session", SESSION, "hi"]);
    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    let saved = session_files(&probe);
    assert_eq!(saved.len(), 1, "{saved:?}\n{text}");

    // Signal: the aborted turn saves nothing.
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);
    let mut child = probe
        .command(&["--headless", "--save-session", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let pid = i32::try_from(child.id()).unwrap();
    // SAFETY: kill takes a pid and a signal number and no pointers.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if signalled.elapsed() > SIGTERM_EXIT_LIMIT {
            fail_with(child, &probe, "still running after SIGTERM");
        }
        thread::sleep(POLL);
    }
    let output = child.wait_with_output().unwrap();
    let text = transcript(&output, &probe);
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert!(session_files(&probe).is_empty(), "{text}");
}
