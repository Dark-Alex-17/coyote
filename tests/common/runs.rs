//! The shared harness of the runs suites: a throwaway config and cache dir,
//! the one env-scrubbed `coyote` command every runs test spawns, and a runs
//! daemon that is stopped when its handle drops, so none outlives its test.

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, Signal, System};

// Pulled in by path because the runs suites declare `mod common;` but not
// `mod support;`.
#[path = "../support/bin.rs"]
mod bin;
#[cfg(unix)]
pub mod mesh;

use bin::{Dirs, isolate};

pub const START_TIMEOUT: Duration = Duration::from_secs(30);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The built binary's path, for a test that copies or links it.
pub fn binary() -> &'static str {
    bin::path()
}
/// Longer than the client's own minute-long wait for the autostart lock, so
/// a client that gives up reports why before the harness kills it.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(90);
const PIPE_CLOSE_GRACE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// A temp root holding `config/`, `home/` and the cache dir, removed on
/// drop. The root's name is kept short so the daemon's socket fits inside
/// the runs dir.
pub struct RunsSandbox {
    root: PathBuf,
    cache_dir: PathBuf,
}

impl RunsSandbox {
    pub fn new(cache_subdir: &str) -> Self {
        let root = env::temp_dir().join(format!(
            "crt-{}-{}",
            process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        Self {
            cache_dir: root.join(cache_subdir),
            root,
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.cache_dir.join("runs")
    }

    /// The built binary with every inherited `COYOTE_*` variable dropped
    /// and the config, cache and home dirs pointed into this sandbox.
    pub fn command(&self) -> Command {
        self.command_running(Path::new(binary()))
    }

    /// `command`, but running `program`, such as a copy of the binary.
    pub fn command_running(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        isolate(
            &mut command,
            &Dirs {
                config: self.config_dir(),
                cache: self.cache_dir.clone(),
                home: self.root.join("home"),
                temp: env::temp_dir(),
            },
        );
        command
            .current_dir(&self.root)
            .env("NO_COLOR", "1")
            .env_remove("IS_SANDBOX");
        command
    }
}

impl Drop for RunsSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn daemon_info_pid(runs_dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(runs_dir.join("daemon.json")).ok()?;
    let info: serde_json::Value = serde_json::from_str(&text).ok()?;
    info["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok())
}

/// A run's `meta.json` with `argv` and `cwd` and nothing else set: no
/// agent, model, label or prompt, no dependencies and an empty env. A test
/// edits the returned value before writing it with `write_run_meta`.
pub fn run_meta(argv: &[&str], cwd: &Path) -> serde_json::Value {
    serde_json::json!({
        "agent": null,
        "model": null,
        "prompt": null,
        "argv": argv,
        "cwd": cwd,
        "label": null,
        "after": [],
        "rerun_of": null,
        "priority": 0,
        "env": {"inherited": 0, "excluded": [], "deferred": []},
        "submitter_pid": process::id(),
    })
}

/// Writes `meta` as `runs_dir/records/<id>/meta.json`, where a run's
/// `--runs-exec` process reads it.
pub fn write_run_meta(runs_dir: &Path, id: u64, meta: &serde_json::Value) -> PathBuf {
    let record = runs_dir.join("records").join(id.to_string());
    fs::create_dir_all(&record).unwrap();
    let file = record.join("meta.json");
    fs::write(&file, serde_json::to_vec_pretty(meta).unwrap()).unwrap();
    file
}

/// True when `pid` names a live process. A zombie is dead: an autostarted
/// daemon is no test's child, so the system reaps it, not the test.
pub fn pid_alive(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    system
        .process(pid)
        .is_some_and(|process| process.status() != ProcessStatus::Zombie)
}

/// Sends `pid` a stop request (SIGTERM where there is one), kills it if
/// it is still up after `STOP_TIMEOUT`, and waits until it is gone.
pub fn stop_pid(pid: u32) {
    let target = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing(),
    );
    let Some(process) = system.process(target) else {
        return;
    };
    if process.kill_with(Signal::Term) != Some(true) {
        process.kill();
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    while pid_alive(pid) && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    if pid_alive(pid) {
        process.kill();
        let deadline = Instant::now() + STOP_TIMEOUT;
        while pid_alive(pid) && Instant::now() < deadline {
            thread::sleep(POLL);
        }
    }
    if pid_alive(pid) {
        eprintln!("runs test harness: pid {pid} is still alive after a kill; it is orphaned");
    }
}

/// Waits up to `timeout` for `child`, spawned with piped stdout and stderr,
/// and collects its output. The pipes are drained on their own threads, so a
/// process that inherited them and outlives the child fails the test instead
/// of hanging it.
pub fn output_within(child: &mut Child, timeout: Duration) -> Output {
    output_within_grace(child, timeout, PIPE_CLOSE_GRACE)
}

/// `output_within`, with `grace` as how long the pipes may stay open after
/// the child exits.
pub fn output_within_grace(child: &mut Child, timeout: Duration, grace: Duration) -> Output {
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let pipes_closed = Instant::now() + grace;
            panic!(
                "the coyote client did not exit within {timeout:?}\nstdout: {}\nstderr: {}",
                captured(join_by(stdout, pipes_closed)),
                captured(join_by(stderr, pipes_closed))
            );
        }
        thread::sleep(POLL);
    };
    let pipes_closed = Instant::now() + grace;
    match (join_by(stdout, pipes_closed), join_by(stderr, pipes_closed)) {
        (Some(stdout), Some(stderr)) => Output {
            status,
            stdout,
            stderr,
        },
        _ => panic!(
            "the coyote client exited with {status}, but its stdout or stderr was still open \
             {grace:?} later: a process it started, such as a runs daemon, holds it"
        ),
    }
}

fn join_by(reader: thread::JoinHandle<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(POLL);
    }
    Some(reader.join().unwrap())
}

fn captured(bytes: Option<Vec<u8>>) -> String {
    bytes.map_or_else(
        || "<still open>".to_owned(),
        |bytes| String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        bytes
    })
}

/// A sandbox whose `coyote` invocations may start a runs daemon on their
/// own. Dropping it stops every daemon `daemon.json` or `daemon.pid` names,
/// plus any pid passed to `watch`, removes a socket a killed daemon left
/// outside the sandbox, and then removes the sandbox.
pub struct AutostartSandbox {
    sandbox: RunsSandbox,
    watched: Vec<u32>,
}

impl AutostartSandbox {
    pub fn new(cache_subdir: &str) -> Self {
        Self {
            sandbox: RunsSandbox::new(cache_subdir),
            watched: Vec::new(),
        }
    }

    pub fn sandbox(&self) -> &RunsSandbox {
        &self.sandbox
    }

    /// Also stops `pid` on drop, for a daemon whose record a test replaces.
    pub fn watch(&mut self, pid: u32) {
        self.watched.push(pid);
    }

    pub fn run(&self, args: &[&str]) -> Output {
        let mut child = self
            .sandbox
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        output_within(&mut child, CLIENT_TIMEOUT)
    }

    pub fn run_concurrently(&self, count: usize, args: &[&str]) -> Vec<Output> {
        let mut children: Vec<Child> = (0..count)
            .map(|_| {
                self.sandbox
                    .command()
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        children
            .iter_mut()
            .map(|child| output_within(child, CLIENT_TIMEOUT))
            .collect()
    }
}

impl Drop for AutostartSandbox {
    fn drop(&mut self) {
        let runs_dir = self.sandbox.runs_dir();
        let recorded: Option<u32> = fs::read_to_string(runs_dir.join("daemon.pid"))
            .ok()
            .and_then(|pid| pid.trim().parse().ok());
        let mut pids = self.watched.clone();
        pids.extend(daemon_info_pid(&runs_dir));
        pids.extend(recorded);
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            stop_pid(pid);
        }
        #[cfg(unix)]
        if let Some(socket) = saved_socket_path(&runs_dir) {
            let _ = fs::remove_file(socket);
        }
    }
}

/// The socket path the daemon saved in `runs/pueue.yml`.
#[cfg(unix)]
pub fn saved_socket_path(runs_dir: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(runs_dir.join("pueue.yml")).ok()?;
    let settings: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    settings["shared"]["unix_socket_path"]
        .as_str()
        .map(PathBuf::from)
}

/// A `coyote --runs-daemon` process in its own sandbox. Dropping it sends
/// SIGTERM (Unix), kills it if it is still up after `STOP_TIMEOUT`, and
/// reaps it.
pub struct TestRunsDaemon {
    child: Child,
    sandbox: Arc<RunsSandbox>,
}

impl TestRunsDaemon {
    pub fn start() -> Self {
        Self::start_in(RunsSandbox::new("cache"))
    }

    /// Starts the daemon and waits until it serves: `daemon.json` names
    /// this child, and its socket accepts on Unix or its pid file names it
    /// elsewhere.
    pub fn start_in(sandbox: RunsSandbox) -> Self {
        let child = sandbox
            .command()
            .arg("--runs-daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self {
            child,
            sandbox: Arc::new(sandbox),
        };
        let runs_dir = daemon.sandbox.runs_dir();
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if daemon.is_serving() {
                return daemon;
            }
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!(
                    "the runs daemon exited with {status} before serving; its log:\n{}",
                    daemon.log()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the runs daemon in {} did not serve within {START_TIMEOUT:?}; its log:\n{}",
                runs_dir.display(),
                daemon.log()
            );
            thread::sleep(POLL);
        }
    }

    /// The leftover files of an earlier daemon on the same dir never pass
    /// for this one: a stale socket file refuses connections.
    fn is_serving(&self) -> bool {
        let runs_dir = self.sandbox.runs_dir();
        if daemon_info_pid(&runs_dir) != Some(self.child.id()) {
            return false;
        }
        #[cfg(unix)]
        {
            saved_socket_path(&runs_dir)
                .is_some_and(|socket| std::os::unix::net::UnixStream::connect(socket).is_ok())
        }
        #[cfg(not(unix))]
        {
            fs::read_to_string(runs_dir.join("daemon.pid"))
                .is_ok_and(|pid| pid == self.child.id().to_string())
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn sandbox(&self) -> &RunsSandbox {
        &self.sandbox
    }

    /// Keeps the sandbox past this handle's drop, so a test can read what
    /// the stopped daemon left behind.
    pub fn shared_sandbox(&self) -> Arc<RunsSandbox> {
        Arc::clone(&self.sandbox)
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.sandbox.runs_dir().join("daemon.log")).unwrap_or_default()
    }

    /// Sends SIGTERM (Unix) or terminates the process (elsewhere) and waits
    /// for it to exit. Panics, after killing it, if it outlives
    /// `STOP_TIMEOUT`. Off Unix the stop is a hard kill, so the exit status
    /// says nothing about how the daemon shuts down.
    pub fn terminate(&mut self) -> ExitStatus {
        self.request_stop();
        match self.wait_for_exit(STOP_TIMEOUT) {
            Some(status) => status,
            None => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "the runs daemon outlived {STOP_TIMEOUT:?} after a stop request; its log:\n{}",
                    self.log()
                );
            }
        }
    }

    fn request_stop(&mut self) {
        #[cfg(unix)]
        {
            let pid = libc::pid_t::try_from(self.child.id()).unwrap();
            // SAFETY: kill takes no pointers; the child has not been reaped,
            // so the pid is still ours.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(POLL);
        }
    }

    /// A killed daemon leaves its socket behind, and a fallback socket
    /// lives outside the sandbox.
    fn remove_leftover_socket(&self) {
        #[cfg(unix)]
        if let Some(socket) = saved_socket_path(&self.sandbox.runs_dir()) {
            let _ = fs::remove_file(socket);
        }
    }
}

impl Drop for TestRunsDaemon {
    fn drop(&mut self) {
        let mut stopped_on_request = false;
        if self.child.try_wait().ok().flatten().is_none() {
            self.request_stop();
            match self.wait_for_exit(STOP_TIMEOUT) {
                Some(status) => stopped_on_request = status.success(),
                None => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                }
            }
        }
        // A daemon that stops on SIGTERM removes its own socket, and a test
        // relies on that being left to it.
        if !stopped_on_request {
            self.remove_leftover_socket();
        }
    }
}
