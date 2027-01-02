//! What the headless mesh suites share: a run sandbox whose config turns the
//! mesh on and has every hook append its marker to one log, a loopback relay
//! for the node to join so nothing leaves the machine, and a SIGTERM that
//! waits out the runs daemon's kill grace.

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::super::fake_llm::FakeLlm;
use super::RunsSandbox;

/// Hooks are fire-and-forget, and a loaded host can take a while to join.
pub const MARKER_DEADLINE: Duration = Duration::from_secs(30);
pub const POLL: Duration = Duration::from_millis(20);
/// How long a SIGTERM'd run may take to exit: the runs daemon's kill grace.
pub const SIGTERM_EXIT_LIMIT: Duration = Duration::from_secs(5);

pub const AGENT_STARTED: &str = "AGENT_STARTED";
pub const AGENT_COMPLETED: &str = "AGENT_COMPLETED";
pub const AGENT_INTERRUPTED: &str = "AGENT_INTERRUPTED";
pub const AGENT_FAILED: &str = "AGENT_FAILED";
pub const MESH_STARTED: &str = "MESH_STARTED";
pub const MESH_STOPPED: &str = "MESH_STOPPED";

/// A loopback TCP listener that accepts every connection and holds it open,
/// silently, so the node's `mesh.rnsd.port` join has something to connect to.
pub struct SilentRelay {
    port: u16,
}

impl SilentRelay {
    pub fn start() -> Self {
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
pub struct OpenOnDrop(pub PathBuf);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "open");
    }
}

/// A sandbox of the run's own, removed on drop: its config dir also holds the
/// fake's gate and the hook log.
pub struct Probe {
    sandbox: RunsSandbox,
}

impl Probe {
    pub fn new() -> Self {
        Self {
            sandbox: RunsSandbox::new("cache"),
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.sandbox.config_dir()
    }

    pub fn gate(&self) -> PathBuf {
        self.config_dir().join("reply-gate")
    }

    pub fn hook_log(&self) -> PathBuf {
        self.config_dir().join("hooks.log")
    }

    /// A config whose model is `fake`, with every hook appending its marker to
    /// one log in firing order and the mesh on against `relay`. The `agent.*`
    /// hooks fire only for a run under an agent, so the config carries a
    /// `probe` agent that admits every global hook.
    pub fn write_config(&self, fake: &FakeLlm, relay: &SilentRelay) {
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

    /// The sandboxed binary with `args`, stdin closed and stdout and stderr
    /// piped.
    pub fn command(&self, args: &[&str]) -> Command {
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

    pub fn markers(&self) -> Vec<String> {
        fs::read_to_string(self.hook_log())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn count(&self, marker: &str) -> usize {
        self.markers().iter().filter(|line| *line == marker).count()
    }

    /// Polls the hook log until every one of `needles` is in it.
    pub fn wait_for_markers(&self, needles: &[&str]) -> Result<(), String> {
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

/// Sends `child` SIGTERM and polls for its exit; false when it is still
/// running `limit` after the signal.
pub fn terminate_within(child: &mut Child, limit: Duration) -> bool {
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    // SAFETY: kill takes a pid and a signal number and no pointers.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if signalled.elapsed() > limit {
            return false;
        }
        thread::sleep(POLL);
    }
    true
}
