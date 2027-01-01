//! A task end to end on a real rnsd: a REPL session sends it to a running
//! `coyote --worker` that has granted the sender work, the worker answers `accepted`,
//! and the run it queues lands in the sender's work group with no task text in the
//! run's argv or the runs list. The run's child has no terminal to prompt on. SIGTERM
//! then stops the worker and frees its lock.
//!
//! Every worker profile here is boxed, so the worker prepares a real sbx box for each
//! session from the dev kit `COYOTE_SANDBOX_KIT` names. A task is answered by
//! `coyote --worker-run` in its box on the dry-run model, and a follow-up on the same
//! thread resumes the session its box saved.
//!
//! Skipped when no `rnsd` is on the PATH; a test that starts a worker is also skipped
//! without a signed-in sbx and a dev kit (`support::sbx`).

#![cfg(unix)]

mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use std::{env, process};

use expectrl::{Any, Eof, Expect, Regex};
use support::bin::{Dirs, DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Target, answer_cursor_queries,
    spawn_repl_with_columns, strip_escapes, wait_for,
};
use support::rnsd::RnsdRelay;
use support::sbx::{SbxEnv, stub_stock_kits};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const UP_LINE: &str = "Worker up at session address ";
const STOPPED_LINE: &str = "Worker stopped.";
const TASK_TEXT: &str = "tally the zebra ledger by quarter";
const STAMP: &str = "2025-01-01T00:00:00Z";
const WAIT: Duration = Duration::from_secs(90);
/// A wait that may span building a box from the dev kit, which takes minutes the first
/// time.
const BOX_WAIT: Duration = Duration::from_secs(900);
/// How long the sender's inbox is watched for a reply after the first: many times the
/// worker's one-second scheduler tick, which is also when it sends any reply it owes.
const REPLY_SETTLE: Duration = Duration::from_secs(12);
/// Wide enough that no command line scrolls the editor sideways.
const COLUMNS: u16 = 240;

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// Config, home and temp dirs under one short root, so the runs daemon's socket path
/// stays within the platform's limit. Stops the runs daemon the worker started, then
/// removes the root, on drop. The worker and REPLs using a node are declared after it,
/// so they drop, and are waited for, first.
struct Node {
    root: PathBuf,
}

impl Node {
    fn new(label: &str) -> Self {
        let root = env::temp_dir().join(format!(
            "cwt-{label}-{}-{}",
            process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in ["config", "home", "tmp", "rnsd-config", "xdg"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("config").join("vault-pass"), "test-password\n").unwrap();
        Self { root }
    }

    fn dirs(&self) -> Dirs {
        Dirs {
            config: self.root.join("config"),
            cache: self.root.join("tmp").join("coyote"),
            home: self.root.join("home"),
            temp: self.root.join("tmp"),
        }
    }

    fn write_config(&self, mesh: &str) {
        let config = self.dirs().config;
        stub_stock_kits(&config);
        DryRunConfig::default()
            .vault_password_file(&config.join("vault-pass"))
            .setting("function_calling_support: true")
            .append(mesh)
            .write(&config);
    }

    fn write_trust(&self, text: &str) {
        let dir = self.dirs().config.join("mesh");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("trust.yaml"), text).unwrap();
    }

    fn command(&self) -> Command {
        let dirs = self.dirs();
        let mut command = coyote_command(&dirs);
        command
            .env("XDG_CACHE_HOME", &dirs.temp)
            // The vault keeps its data file under here, so it is never the developer's.
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            // The rnsd stats reader looks in /etc/reticulum before HOME; a debug build
            // reads this dir instead, so the test never reads the developer's rnsd.
            .env("COYOTE_TEST_RNSD_CONFIG_DIR", self.root.join("rnsd-config"))
            .env_remove("IS_SANDBOX")
            .current_dir(&dirs.home);
        command
    }

    /// SIGTERM to the runs daemon `daemon.json` names, then SIGKILL if it outlives ten
    /// seconds.
    fn stop_runs_daemon(&self) {
        let daemon = self.dirs().cache.join("runs").join("daemon.json");
        let pid = fs::read_to_string(daemon)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|info| info["pid"].as_i64())
            .and_then(|pid| libc::pid_t::try_from(pid).ok());
        let Some(pid) = pid else { return };
        // SAFETY: kill takes a pid and a signal number and touches no memory.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        // SAFETY: as above; signal 0 only probes whether the pid is alive.
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        // SAFETY: as above.
        if unsafe { libc::kill(pid, 0) } == 0 {
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // A daemon still starting records itself, and a run's wrapper its record, after
        // a first removal, bringing the root back; so each pass stops whatever daemon is
        // recorded, and the root only counts as gone once it stays gone a while.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.stop_runs_daemon();
            let _ = fs::remove_dir_all(&self.root);
            thread::sleep(Duration::from_millis(250));
            if !self.root.exists() || Instant::now() >= deadline {
                break;
            }
        }
        if self.root.exists() {
            let message = format!("the node left {} behind", self.root.display());
            if thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

/// The sender's REPL config: a mesh node that announces and writes its identity hash
/// to `identity_log` once it is up.
fn sender_mesh(rnsd_port: u16, identity_log: &Path) -> String {
    format!(
        "save_session: false\n\
         hooks:\n\
         \x20 mesh.started:\n\
         \x20   - name: mark\n\
         \x20     command: 'echo \"$COYOTE_MESH_IDENTITY\" > \"{}\"'\n\
         mesh:\n\
         \x20 enabled: true\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {rnsd_port}}}\n",
        identity_log.display()
    )
}

fn sender_repl(sender: &Node) -> Target {
    let mut command = sender.command();
    command
        .args(["--repl", "--session", "probe"])
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR");
    let mut session = spawn_repl_with_columns(command, COLUMNS);
    wait_for(&mut session, SESSION_PROMPT);
    session
}

fn exit_repl(session: &mut Target) {
    session.send(".exit\r").unwrap();
    session.expect(Eof).unwrap();
    session.get_process().wait().unwrap();
}

/// Waits up to `WAIT` for `path` to hold a 32 character hash.
fn hash_in(path: &Path) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.trim().len() == 32 {
            return text.trim().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "no identity in {path:?}: {text:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// A trust list knowing `identity` with every session of theirs trusted, and holding
/// `grant` under its delegations when given.
fn trust_list(identity: &str, grant: Option<&str>) -> String {
    let mut text = format!(
        "version: 2\nidentities:\n  {identity}:\n    added_at: {STAMP}\n    last_seen_at: {STAMP}\n    label: null\n    note: null\n    all_destinations: true\n"
    );
    if let Some(grant) = grant {
        text.push_str(&format!("delegations:\n  {identity}:\n{grant}"));
    }
    text
}

/// A running worker and the stderr lines it has printed so far.
struct Worker {
    child: Child,
    received: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Worker {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .arg("--worker")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (lines, received) = mpsc::channel();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                let _ = lines.send(line);
            }
        });
        let mut worker = Self {
            child,
            received,
            seen: Vec::new(),
        };
        worker.line_starting(UP_LINE);
        worker
    }

    fn line_starting(&mut self, prefix: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(line) = self.seen.iter().find(|line| line.starts_with(prefix)) {
                return line.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.received.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!("no line starting {prefix:?}: {:#?}", self.seen);
                }
            }
        }
    }

    /// The destination and identity hashes the up line names.
    fn hashes(&mut self) -> (String, String) {
        let line = self.line_starting(UP_LINE);
        let rest = &line[UP_LINE.len()..];
        let destination = rest[..32].to_string();
        let identity = rest
            .split("(user ID ")
            .nth(1)
            .map(|tail| tail[..32].to_string())
            .unwrap_or_else(|| panic!("no identity in {line:?}"));
        (destination, identity)
    }

    fn terminate(&mut self) -> (Option<i32>, Vec<String>) {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: kill takes a pid and a signal number and touches no memory.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("the worker outlived SIGTERM: {:#?}", self.seen);
            }
            thread::sleep(Duration::from_millis(50));
        };
        let left = Instant::now() + Duration::from_secs(5);
        while let Ok(line) = self
            .received
            .recv_timeout(left.saturating_duration_since(Instant::now()))
        {
            self.seen.push(line);
        }
        (status.code(), std::mem::take(&mut self.seen))
    }
}

/// Kills a worker a failed assertion left running, so it starts no runs daemon after
/// its node's dirs are gone.
impl Drop for Worker {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Runs `line` and returns what it printed through the next prompt. The editor
/// repaints the prompt for every key typed, so Enter goes only once the whole line is
/// echoed, and only a prompt painted after a cursor position query ends the output.
fn command(session: &mut Target, line: &str) -> String {
    session.send(line).unwrap();
    let echoed: Vec<String> = line
        .chars()
        .map(|c| fancy_regex::escape(&c.to_string()).into_owned())
        .collect();
    wait_for(session, &echoed.join(r"(\x1b\[[0-9;]*m)*"));
    session.send("\r").unwrap();
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([Regex(SESSION_PROMPT), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for the prompt after {line:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        asked |= answer_cursor_queries(session, &involved);
        let prompt = captures.get(0).unwrap_or_default() != CURSOR_POSITION_QUERY_BYTES;
        seen.extend_from_slice(&involved);
        if prompt && asked {
            return strip_escapes(&seen);
        }
    }
}

/// Runs `line` until its output contains `needle`, for up to `wait`.
fn command_until(session: &mut Target, line: &str, needle: &str, wait: Duration) -> String {
    let deadline = Instant::now() + wait;
    loop {
        let out = command(session, line);
        if out.contains(needle) {
            return out;
        }
        assert!(
            Instant::now() < deadline,
            "{line}: no {needle:?} in {out:?}"
        );
        thread::sleep(Duration::from_secs(1));
    }
}

/// Sends `text` as a task on the `open` profile until the sender's session takes it. A
/// task goes only to a worker whose card lists work, and the card comes from the status
/// request; a send refused for want of it sends nothing, so it is retried.
fn send_task(session: &mut Target, worker_destination: &str, text: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        command(
            session,
            &format!(".mesh people status {worker_destination}"),
        );
        let sent = command(
            session,
            &format!(".mesh task send {worker_destination} \"{text}\" --profile open --yes"),
        );
        if sent.contains("`.mesh task list` follows it") {
            return;
        }
        assert!(Instant::now() < deadline, "never sent: {sent}");
        thread::sleep(Duration::from_secs(1));
    }
}

/// The argv the worker's one run was recorded with, which its child is started with.
fn run_argv(worker: &Node) -> Vec<String> {
    let records = worker.dirs().cache.join("runs").join("records");
    let [record] = fs::read_dir(&records)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap_or_else(|found| panic!("not one run in {records:?}: {found:?}"));
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(record.join("meta.json")).unwrap()).unwrap();
    serde_json::from_value(meta["argv"].clone()).unwrap()
}

/// The worker's runs list as JSON, once it holds a run, which waits on the run's box.
fn listed_runs(worker: &Node) -> serde_json::Value {
    let deadline = Instant::now() + BOX_WAIT;
    loop {
        let output = worker
            .command()
            .args(["runs", "list", "--all", "--json"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if output.status.success() {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if report["runs"]
                .as_array()
                .is_some_and(|runs| !runs.is_empty())
            {
                return report;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no run listed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        thread::sleep(Duration::from_millis(200));
    }
}

/// A stand-in for the run's child under `COYOTE_RUNS_CHILD_EXE`, and the files it writes.
struct HeldChild {
    script: PathBuf,
    /// Its argv, one argument a line, written last.
    argv: PathBuf,
    /// What it found of a terminal: whether stdin is one, whether `/dev/tty` opens and
    /// whether stdin reaches its end, one answer a line.
    terminal: PathBuf,
}

/// The script holds until the node's root is gone.
fn held_child(node: &Node) -> HeldChild {
    use std::os::unix::fs::PermissionsExt;

    let child = HeldChild {
        script: node.root.join("child.sh"),
        argv: node.root.join("argv"),
        terminal: node.root.join("terminal"),
    };
    fs::write(
        &child.script,
        format!(
            "#!/bin/sh\n\
             {{ [ -t 0 ] && echo stdin-tty || echo stdin-not-tty\n\
             (: < /dev/tty) 2>/dev/null && echo tty-opens || echo no-tty\n\
             cat > /dev/null && echo stdin-ends; }} > '{terminal}'\n\
             printf '%s\\n' \"$@\" > '{argv}.tmp' && mv '{argv}.tmp' '{argv}'\n\
             while [ -d '{root}' ]; do sleep 0.1; done\n",
            terminal = child.terminal.display(),
            argv = child.argv.display(),
            root = node.root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&child.script, fs::Permissions::from_mode(0o755)).unwrap();
    child
}

/// Waits up to `BOX_WAIT` for the held child to write its argv to `path`.
fn recorded_argv(path: &Path) -> Vec<String> {
    let deadline = Instant::now() + BOX_WAIT;
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            return text.lines().map(str::to_string).collect();
        }
        assert!(Instant::now() < deadline, "the run's child never started");
        thread::sleep(Duration::from_millis(100));
    }
}

/// Runs `.mesh task list` until a row of its table reads `accepted`, for up to
/// `BOX_WAIT`, and returns the id in that row's first column.
fn accepted_task_id(session: &mut Target) -> String {
    let deadline = Instant::now() + BOX_WAIT;
    loop {
        let listed = command(session, ".mesh task list");
        if let Some(id) = accepted_row_id(&listed) {
            return id;
        }
        assert!(Instant::now() < deadline, "no accepted task: {listed}");
        thread::sleep(Duration::from_secs(1));
    }
}

fn accepted_row_id(listed: &str) -> Option<String> {
    // The footer names every state, so only the state column's cell counts. The async
    // `[mesh:work] ... accepted task ...` notice can land in the output with or without
    // the task table, so only table rows count.
    let row = listed.lines().find(|line| {
        line.contains(" accepted ") && !line.trim_start().starts_with("[mesh:work]")
    })?;
    let id = row
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_.-".contains(c)))
        .find(|cell| !cell.is_empty())
        .unwrap();
    assert!(id.len() >= 8, "no task id in {row:?}");
    Some(id.to_string())
}

/// Lists the sender's inbox for `REPLY_SETTLE`, failing as soon as it holds anything
/// but the `accepted` reply, the started notice and one `failed` reply, in that order.
/// A reply to a task already answered lands there as an ordinary message, so a later
/// message with any disposition or none would show.
fn hold_one_failed_reply(session: &mut Target) {
    let deadline = Instant::now() + REPLY_SETTLE;
    loop {
        let inbox = command(session, ".mesh messaging inbox");
        let mut messages: Vec<Vec<&str>> = Vec::new();
        for line in inbox.lines() {
            if line.contains(" . from ") {
                messages.push(Vec::new());
            }
            if let Some(message) = messages.last_mut() {
                message.push(line);
            }
        }
        let kinds: Vec<String> = messages
            .iter()
            .map(|message| {
                let found: Vec<&str> = message
                    .iter()
                    .filter_map(|line| line.trim().strip_prefix("disposition: "))
                    .filter_map(|rest| rest.split(' ').next())
                    .collect();
                found.join(",")
            })
            .collect();
        assert_eq!(kinds, ["accepted", "", "failed"], "{inbox}");
        assert!(
            messages[1]
                .iter()
                .any(|line| line.contains("started the task")),
            "{inbox}"
        );
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// The state task `id` is in on the worker's queue file.
fn queued_state(worker: &Node, id: &str) -> serde_json::Value {
    let path = worker
        .dirs()
        .cache
        .join("mesh")
        .join("work")
        .join("queue.json");
    let queue: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    queue["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == id)
        .unwrap_or_else(|| panic!("no task {id} in {queue}"))["state"]
        .clone()
}

/// Waits up to `BOX_WAIT` for task `id` to be a tombstone. Only a terminal task whose
/// reply is marked sent may become one, and the scheduler retires it in the same pass
/// that marks the reply sent, so a terminal state seen on the way must carry the
/// cancelled reply.
fn wait_for_tombstone(worker: &Node, id: &str) {
    let deadline = Instant::now() + BOX_WAIT;
    loop {
        let state = queued_state(worker, id);
        match state["kind"].as_str() {
            Some("tombstone") => return,
            Some("terminal") => {
                assert_eq!(state["reply"], serde_json::json!({"failed": "cancelled"}));
            }
            _ => {}
        }
        assert!(Instant::now() < deadline, "never retired: {state}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// The sender's record of task `id`, from whichever `pending-<instance>.jsonl` holds it.
fn pending_record(sender: &Node, id: &str) -> serde_json::Value {
    pending_records(sender)
        .into_iter()
        .find(|record| record["id"] == id)
        .unwrap_or_else(|| panic!("no pending record for task {id}: {:?}", sender.dirs().cache))
}

/// Every record in the sender's `pending-<instance>.jsonl` files.
fn pending_records(sender: &Node) -> Vec<serde_json::Value> {
    let mesh = sender.dirs().cache.join("mesh");
    let mut records = Vec::new();
    for entry in fs::read_dir(&mesh).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("pending-") && name.ends_with(".jsonl") {
            for line in fs::read_to_string(&path).unwrap().lines() {
                if !line.trim().is_empty() {
                    records.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
                }
            }
        }
    }
    records
}

/// A reply's `content` followed by the text of its staged `summary.md` file part. A long
/// reply keeps only a truncated `content`; its full text arrives as that part.
fn full_reply_text(sender: &Node, reply: &serde_json::Value) -> String {
    let mut text = reply["content"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_owned();
    for part in reply["parts"].as_array().into_iter().flatten() {
        if part["type"] != "file" || part["name"] != "summary.md" {
            continue;
        }
        let staged = Path::new(part["staged"].as_str().unwrap_or_else(|| panic!("{reply}")));
        let path = if staged.is_absolute() {
            staged.to_path_buf()
        } else {
            sender.dirs().cache.join(staged)
        };
        text.push('\n');
        text.push_str(
            &fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path:?}: {err}: {reply}")),
        );
    }
    text
}

#[test]
fn a_granted_task_is_accepted_and_queued_in_the_senders_work_group() {
    let Some(relay) = RnsdRelay::start("worker-task") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let Some(sbx) = SbxEnv::detect("worker-task") else {
        return;
    };
    let sender = Node::new("s");
    let identity_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &identity_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&identity_log);
    exit_repl(&mut minting);

    let worker = Node::new("w");
    worker.write_config(&format!(
        "mesh:\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: [hi]}}]}}\n",
        relay.port
    ));
    worker.write_trust(&trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    granted_at: {STAMP}\n"
        )),
    ));
    let child = held_child(&worker);
    let mut running = Worker::spawn(
        sbx.apply(&mut worker.command())
            .env("COYOTE_RUNS_CHILD_EXE", &child.script),
    );
    let (worker_destination, worker_identity) = running.hashes();

    sender.write_trust(&trust_list(&worker_identity, None));
    let mut session = sender_repl(&sender);
    send_task(&mut session, &worker_destination, TASK_TEXT);
    let task_id = accepted_task_id(&mut session);

    let report = listed_runs(&worker);
    let group = format!("work-{}", &sender_identity[..8]);
    let runs = report["runs"].as_array().unwrap();
    assert!(
        runs.iter().any(|run| run["group"] == group.as_str()),
        "no run in {group}: {report}"
    );
    assert!(!report.to_string().contains(TASK_TEXT), "{report}");
    assert!(!group.contains(&task_id), "{group}");
    for run in runs {
        assert!(!run["label"].to_string().contains(&task_id), "{report}");
    }
    let plain = worker
        .command()
        .args(["runs", "list", "--all"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let plain = String::from_utf8_lossy(&plain.stdout).into_owned();
    assert!(plain.contains(&group), "{plain}");
    let started = recorded_argv(&child.argv);
    let recorded = run_argv(&worker);
    assert!(started.ends_with(&recorded), "{started:?} vs {recorded:?}");
    let task_flag = recorded.iter().position(|arg| arg == "--worker-task");
    assert_eq!(
        task_flag.and_then(|at| recorded.get(at + 1)),
        Some(&task_id),
        "{recorded:?}"
    );
    assert!(!plain.contains(TASK_TEXT), "{plain}");
    for argv in [&started, &recorded] {
        assert!(!argv.iter().any(|arg| arg.contains(TASK_TEXT)), "{argv:?}");
    }
    // With no terminal to fall back on, a script's guard_operation prompt fails closed.
    assert_eq!(
        fs::read_to_string(&child.terminal).unwrap(),
        "stdin-not-tty\nno-tty\nstdin-ends\n"
    );

    exit_repl(&mut session);
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
    let lock = worker
        .dirs()
        .cache
        .join("mesh")
        .join("work")
        .join("worker.lock");
    File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .try_lock()
        .expect("the stopped worker left its lock free");
}

#[test]
fn a_task_to_a_repl_session_is_refused_even_with_a_work_grant() {
    let Some(relay) = RnsdRelay::start("repl-task") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let sender = Node::new("rs");
    let sender_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &sender_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&sender_log);
    exit_repl(&mut minting);

    let target = Node::new("rt");
    let target_log = target.root.join("identity.log");
    let target_dest_log = target.root.join("destination.log");
    // A worker block in the REPL's config grants nothing: only `--worker` takes work.
    target.write_config(&format!(
        "save_session: false\n\
         hooks:\n\
         \x20 mesh.started:\n\
         \x20   - name: mark\n\
         \x20     command: 'echo \"$COYOTE_MESH_DESTINATION\" > \"{}\"; echo \"$COYOTE_MESH_IDENTITY\" > \"{}\"'\n\
         mesh:\n\
         \x20 enabled: true\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: [hi]}}]}}\n",
        target_dest_log.display(),
        target_log.display(),
        relay.port
    ));
    target.write_trust(&trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    granted_at: {STAMP}\n"
        )),
    ));
    let mut target_session = sender_repl(&target);
    let target_identity = hash_in(&target_log);
    let target_destination = hash_in(&target_dest_log);

    sender.write_trust(&trust_list(&target_identity, None));
    let mut session = sender_repl(&sender);
    // The card is fetched first, so the refusal below is about what it lists, not
    // about having no card.
    let status = command_until(
        &mut session,
        &format!(".mesh people status {target_destination}"),
        "caps:",
        WAIT,
    );
    let caps = status
        .lines()
        .find(|line| line.trim_start().starts_with("caps:"))
        .unwrap();
    assert!(
        !caps.contains("work"),
        "a REPL session offers work: {status}"
    );
    let sent = command(
        &mut session,
        &format!(".mesh task send {target_destination} \"{TASK_TEXT}\" --profile open --yes"),
    );
    assert!(
        !sent.contains("`.mesh task list` follows it"),
        "a REPL session took the task: {sent}"
    );
    assert!(sent.contains("nothing was sent"), "{sent}");
    let listed = command(&mut session, ".mesh task list");
    assert!(!listed.contains(" accepted "), "{listed}");
    let records = target.dirs().cache.join("runs").join("records");
    let runs = fs::read_dir(&records).map(|dir| dir.count()).unwrap_or(0);
    assert_eq!(runs, 0, "the REPL target queued a run under {records:?}");

    exit_repl(&mut session);
    exit_repl(&mut target_session);
}

/// An ungranted requester is never shown `work` on the card, so its own session would
/// refuse the task unsent. The grant is held while the sender reads the card and
/// revoked before the send, so the task crosses the wire and meets the worker's grant
/// check, which re-reads the trust list on every task.
#[test]
fn a_task_from_a_trusted_identity_without_a_work_grant_queues_no_run() {
    let Some(relay) = RnsdRelay::start("ungranted-task") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let Some(sbx) = SbxEnv::detect("ungranted-task") else {
        return;
    };
    let sender = Node::new("us");
    let identity_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &identity_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&identity_log);
    exit_repl(&mut minting);

    let worker = Node::new("uw");
    worker.write_config(&format!(
        "mesh:\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: [hi]}}]}}\n",
        relay.port
    ));
    let granted = trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    granted_at: {STAMP}\n"
        )),
    );
    worker.write_trust(&granted);
    let child = held_child(&worker);
    let log = worker.root.join("worker.log");
    let mut running = Worker::spawn(
        sbx.apply(&mut worker.command())
            .env("COYOTE_RUNS_CHILD_EXE", &child.script)
            .env("COYOTE_LOG_PATH", &log)
            .env("COYOTE_LOG_LEVEL", "debug"),
    );
    let (worker_destination, worker_identity) = running.hashes();

    sender.write_trust(&trust_list(&worker_identity, None));
    let mut session = sender_repl(&sender);
    let deadline = Instant::now() + WAIT;
    let sent = loop {
        loop {
            let status = command(
                &mut session,
                &format!(".mesh people status {worker_destination}"),
            );
            let caps = status
                .lines()
                .find(|line| line.trim_start().starts_with("caps:"));
            if caps.is_some_and(|caps| caps.contains("work")) {
                break;
            }
            assert!(Instant::now() < deadline, "no work on the card: {status}");
            thread::sleep(Duration::from_secs(1));
        }
        // Trusted, but holding no work delegation any more.
        worker.write_trust(&trust_list(&sender_identity, None));
        let sent = command(
            &mut session,
            &format!(".mesh task send {worker_destination} \"{TASK_TEXT}\" --profile open --yes"),
        );
        if !sent.contains("nothing was sent") {
            break sent;
        }
        // A background card fetch landed after the grant was dropped, so the sender
        // holds a card without `work`; grant again and redo the round.
        assert!(Instant::now() < deadline, "{sent}");
        worker.write_trust(&granted);
    };
    assert!(sent.contains("invalid data"), "{sent}");
    let refusal = format!("from {} ", &sender_identity[..8]);
    // The intake answers a task it is not accepting with the `Kind` refusal; with work
    // enabled and the sender still trusted, only the missing grant leaves it there.
    let deadline = Instant::now() + WAIT;
    loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        if text.lines().any(|line| {
            line.contains(&refusal)
                && line
                    .trim_end()
                    .ends_with("refused by the work inbox with InvalidData: Kind")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the worker's grant check never refused the task: {text}"
        );
        thread::sleep(Duration::from_millis(200));
    }
    let settle = Instant::now() + Duration::from_secs(15);
    while Instant::now() < settle {
        let listed = command(&mut session, ".mesh task list");
        assert!(
            !listed.contains(" accepted "),
            "ungranted task accepted: {listed}"
        );
        thread::sleep(Duration::from_secs(1));
    }
    let records = worker.dirs().cache.join("runs").join("records");
    let runs = fs::read_dir(&records).map(|dir| dir.count()).unwrap_or(0);
    assert_eq!(runs, 0, "an ungranted task queued a run under {records:?}");
    assert!(
        !child.argv.exists(),
        "an ungranted task started a run's child"
    );
    assert!(
        running.child.try_wait().unwrap().is_none(),
        "the worker died"
    );

    exit_repl(&mut session);
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
}

#[test]
fn a_run_killed_from_the_runs_cli_ends_its_task_failed_cancelled_with_one_reply() {
    let Some(relay) = RnsdRelay::start("killed-task") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let Some(sbx) = SbxEnv::detect("killed-task") else {
        return;
    };
    let sender = Node::new("ks");
    let identity_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &identity_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&identity_log);
    exit_repl(&mut minting);

    let worker = Node::new("kw");
    worker.write_config(&format!(
        "mesh:\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: [hi]}}]}}\n",
        relay.port
    ));
    worker.write_trust(&trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    label: ledger-desk\n    granted_at: {STAMP}\n"
        )),
    ));
    let child = held_child(&worker);
    let mut running = Worker::spawn(
        sbx.apply(&mut worker.command())
            .env("COYOTE_RUNS_CHILD_EXE", &child.script),
    );
    let (worker_destination, worker_identity) = running.hashes();

    sender.write_trust(&trust_list(&worker_identity, None));
    let mut session = sender_repl(&sender);
    send_task(&mut session, &worker_destination, TASK_TEXT);
    let task_id = accepted_task_id(&mut session);
    // Killing only once the run has started makes the started notice part of every
    // run of this test, so the inbox it ends with is the same each time.
    command_until(
        &mut session,
        ".mesh messaging inbox",
        "started the task",
        BOX_WAIT,
    );

    let group = format!("work-{}", &sender_identity[..8]);
    let report = listed_runs(&worker);
    let run_id = report["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["group"] == group.as_str())
        .and_then(|run| run["id"].as_u64())
        .unwrap_or_else(|| panic!("no run in {group}: {report}"));
    let killed = worker
        .command()
        .args(["runs", "kill", &run_id.to_string()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(killed.status.success(), "{killed:?}");

    command_until(
        &mut session,
        ".mesh task list",
        "failed: cancelled",
        BOX_WAIT,
    );
    command_until(
        &mut session,
        ".mesh messaging inbox",
        "disposition: failed (",
        BOX_WAIT,
    );
    hold_one_failed_reply(&mut session);
    wait_for_tombstone(&worker, &task_id);
    let pending = pending_record(&sender, &task_id);
    assert_eq!(pending["state"], "answered", "{pending}");
    assert_eq!(pending["reply"]["disposition"], "failed", "{pending}");
    assert_eq!(
        pending["reply"]["fields"]["work"]["failure"], "cancelled",
        "{pending}"
    );

    let report = listed_runs(&worker);
    let run = report["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"] == run_id)
        .unwrap_or_else(|| panic!("run {run_id} gone: {report}"));
    assert_eq!(run["status"], "killed", "{report}");
    assert_eq!(run["group"], group.as_str(), "{report}");
    let plain = worker
        .command()
        .args(["runs", "list", "--all"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let plain = String::from_utf8_lossy(&plain.stdout).into_owned();
    let row = plain
        .lines()
        .find(|line| line.trim_start().starts_with(&format!("{run_id} ")))
        .unwrap_or_else(|| panic!("no row for run {run_id}: {plain}"));
    assert!(row.contains("killed"), "{row}");
    assert!(row.contains("ledger-desk"), "{row}");
    assert!(row.contains(&format!("task {task_id}")), "{row}");

    // A restarted worker resends only a reply it never marked sent, so this one stays
    // the only reply the sender ever gets.
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
    let mut running = Worker::spawn(
        sbx.apply(&mut worker.command())
            .env("COYOTE_RUNS_CHILD_EXE", &child.script),
    );
    hold_one_failed_reply(&mut session);
    assert_eq!(queued_state(&worker, &task_id)["kind"], "tombstone");
    assert_eq!(pending_record(&sender, &task_id), pending);

    exit_repl(&mut session);
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
}

const FOLLOW_UP_TEXT: &str = "now by month";

/// Every path under `dir`, with the bytes of each file and `None` for a directory.
fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = std::collections::BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
                found.insert(path, None);
            } else if path.is_file() {
                found.insert(path.clone(), Some(fs::read(&path).unwrap()));
            }
        }
    }
    found
}

/// Prints every text file under `dir`, for a failed boxed run.
fn dump_tree(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    for (path, bytes) in tree(dir) {
        if let Some(bytes) = bytes {
            eprintln!(
                "=== {}\n{}",
                path.display(),
                String::from_utf8_lossy(&bytes)
            );
        }
    }
}

/// Prints what explains a boxed task's reply that is not `answered`: the worker's runs
/// list, its stderr up to SIGTERM and its runs tree. The worker is stopped.
fn dump_unanswered(running: &mut Worker, worker: &Node) {
    let listed = worker
        .command()
        .args(["runs", "list", "--all", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    eprintln!(
        "=== runs list --all --json\n{}{}",
        String::from_utf8_lossy(&listed.stdout),
        String::from_utf8_lossy(&listed.stderr)
    );
    let (code, seen) = running.terminate();
    eprintln!("=== worker stderr (exit {code:?})\n{}", seen.join("\n"));
    dump_tree(&worker.dirs().cache.join("runs"));
}

/// Waits up to `BOX_WAIT` for the record of the task sent as `text` to hold its final
/// reply.
fn answered_record(sender: &Node, text: &str) -> serde_json::Value {
    let deadline = Instant::now() + BOX_WAIT;
    loop {
        let record = pending_records(sender)
            .into_iter()
            .find(|record| record["question"].as_str() == Some(text))
            .filter(|record| {
                matches!(
                    record["reply"]["disposition"].as_str(),
                    Some("answered" | "failed")
                )
            });
        if let Some(record) = record {
            return record;
        }
        assert!(Instant::now() < deadline, "{text:?} was never answered");
        thread::sleep(Duration::from_millis(200));
    }
}

/// A task on a boxed profile is answered by `coyote --worker-run` in a real sbx box
/// built from the dev kit, on the dry-run model.
#[test]
fn a_task_on_a_boxed_profile_is_answered_from_a_real_sbx_box() {
    let Some(relay) = RnsdRelay::start("boxed-task") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let Some(sbx) = SbxEnv::detect("boxed-task") else {
        return;
    };
    let sender = Node::new("bs");
    let identity_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &identity_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&identity_log);
    exit_repl(&mut minting);

    let worker = Node::new("bw");
    worker.write_config(&format!(
        "mesh:\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: [hi]}}]}}\n",
        relay.port
    ));
    worker.write_trust(&trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    granted_at: {STAMP}\n"
        )),
    ));
    let mut running = Worker::spawn(sbx.apply(&mut worker.command()));
    let (worker_destination, worker_identity) = running.hashes();

    sender.write_trust(&trust_list(&worker_identity, None));
    let mut session = sender_repl(&sender);
    send_task(&mut session, &worker_destination, TASK_TEXT);

    let record = answered_record(&sender, TASK_TEXT);
    if record["reply"]["disposition"] != "answered" {
        dump_unanswered(&mut running, &worker);
    }
    assert_eq!(record["reply"]["disposition"], "answered", "{record}");

    exit_repl(&mut session);
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
}

/// The model calls the session of thread `thread` has saved in its box, which must be
/// the worker's only work session.
fn saved_model_calls(sbx: &SbxEnv, worker: &Node, thread: &str) -> u64 {
    let index = worker
        .dirs()
        .cache
        .join("mesh")
        .join("work")
        .join("sessions.json");
    let index: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    let sessions = index["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{index}");
    assert_eq!(sessions[0]["thread"], thread, "{index}");
    let box_name = sessions[0]["box_name"].as_str().unwrap();
    let key = sessions[0]["key"].as_str().unwrap();
    let saved = sbx.sh(
        box_name,
        &format!("cat /home/agent/.config/coyote/sessions/w-{key}.yaml"),
    );
    let text = String::from_utf8_lossy(&saved.stdout);
    assert!(
        saved.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let session: serde_yaml::Value = serde_yaml::from_slice(&saved.stdout).unwrap();
    session["usage_by_model"]["dryrun:dry-model"]["calls"]
        .as_u64()
        .unwrap_or_else(|| panic!("{text}"))
}

/// The run is `coyote --worker-run` in the session's box, on the dry-run model, which
/// answers with the messages it was sent: the task's text, through `{{prompt}}`. A
/// second task in the same thread resumes the session the box saved, in the same box.
/// The dry-run model saves no messages to a session, so the resume shows as the saved
/// session's model calls going on counting from the first run's. The worker's config
/// dir is left as it was.
#[test]
fn a_boxed_task_is_answered_and_a_follow_up_on_its_thread_resumes_its_session() {
    let Some(relay) = RnsdRelay::start("boxed-thread") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let Some(sbx) = SbxEnv::detect("boxed-thread") else {
        return;
    };
    let sender = Node::new("ts");
    let identity_log = sender.root.join("identity.log");
    sender.write_config(&sender_mesh(relay.port, &identity_log));
    let mut minting = sender_repl(&sender);
    let sender_identity = hash_in(&identity_log);
    exit_repl(&mut minting);

    let worker = Node::new("tw");
    worker.write_config(&format!(
        "mesh:\n\
         \x20 announce: true\n\
         \x20 rnsd: {{port: {}}}\n\
         \x20 worker: {{enabled: true, profiles: [{{name: open, macro: ['{{{{prompt}}}}']}}]}}\n",
        relay.port
    ));
    worker.write_trust(&trust_list(
        &sender_identity,
        Some(&format!(
            "  - kind: work\n    profiles: all\n    granted_at: {STAMP}\n"
        )),
    ));
    let mut running = Worker::spawn(sbx.apply(&mut worker.command()));
    let (worker_destination, worker_identity) = running.hashes();
    let config = worker.dirs().config;
    let before = tree(&config);

    sender.write_trust(&trust_list(&worker_identity, None));
    let mut session = sender_repl(&sender);
    send_task(&mut session, &worker_destination, TASK_TEXT);

    let first = answered_record(&sender, TASK_TEXT);
    let reply = &first["reply"];
    if reply["disposition"] != "answered" {
        dump_unanswered(&mut running, &worker);
    }
    assert_eq!(reply["disposition"], "answered", "{reply}");
    let text = full_reply_text(&sender, reply);
    assert!(text.contains(TASK_TEXT), "{reply}");
    assert!(!text.contains(FOLLOW_UP_TEXT), "{reply}");
    let thread_id = first["thread"].as_str().unwrap();
    let first_calls = saved_model_calls(&sbx, &worker, thread_id);
    assert!(first_calls > 0);

    command_until(
        &mut session,
        &format!(
            ".mesh task send {worker_destination} \"{FOLLOW_UP_TEXT}\" --profile open --thread {thread_id} --yes"
        ),
        "`.mesh task list` follows it",
        WAIT,
    );
    let second = answered_record(&sender, FOLLOW_UP_TEXT);
    if second["reply"]["disposition"] != "answered" {
        dump_unanswered(&mut running, &worker);
    }
    assert_eq!(second["reply"]["disposition"], "answered", "{second}");
    assert!(
        full_reply_text(&sender, &second["reply"]).contains(FOLLOW_UP_TEXT),
        "{second}"
    );
    let second_calls = saved_model_calls(&sbx, &worker, thread_id);
    assert!(
        second_calls > first_calls,
        "{first_calls} then {second_calls}"
    );
    let after = tree(&config);
    // The worker itself records when it last saw the sender; the run has no mesh state.
    let trust = config.join("mesh").join("trust.yaml");
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| **path != trust)
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "changed in {config:?}: {changed:?}");

    exit_repl(&mut session);
    let (code, seen) = running.terminate();
    assert_eq!(code, Some(0), "{seen:#?}");
    assert!(seen.iter().any(|line| line == STOPPED_LINE), "{seen:#?}");
}
