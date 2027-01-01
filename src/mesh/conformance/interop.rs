//! Interop against the pinned Python Reticulum/LXMF reference, spawned as a subprocess.
//!
//! `Reference` runs `scripts/mesh-interop/reference_peer.py` and talks to it over JSON lines;
//! the reference is the TCP server and transport node, this crate's runtime dials it as a
//! `TcpClient`, the production relay topology.

use crate::config::envoy::EnvoySource;
use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MeshConfig, MeshRnsd};
use crate::config::reserved_agents::BuiltinSourceGuard;
use crate::config::{AppState, EnvoyRunner, Input, Session, publish_mesh_snapshot};
use crate::function::mesh::handle_mesh_tool;
use crate::hooks::HookEvent;
use crate::mesh::announce::ANNOUNCE_MAGIC;
use crate::mesh::conformance::interop_node_options;
use crate::mesh::envoy::EnvoySink;
use crate::mesh::events::RecordingHookSink;
use crate::mesh::instances::{self, InstanceSession};
use crate::mesh::knock::{KnockIntro, KnockOutcome, KnockVia};
use crate::mesh::lan_count::{LanReading, ReadEffort, RnsdLanReader, RnsdLocator};
use crate::mesh::message::{OutboundPeer, PEER_MESSAGE_TYPE, PeerKind, PeerVia};
use crate::mesh::node::{
    ANNOUNCE_STAMP_GRACE, FullEnvoy, InterfaceState, MeshRuntime, MeshSlot, NodeOptions,
    RecordingEnvoy, session_destination_name,
};
use crate::mesh::notify::{NotificationSink, RenderedNotification};
use crate::mesh::platform::Platform;
use crate::mesh::propagation_nodes::PROPAGATION_NODE_TABLE_FILE;
use crate::mesh::request::{FETCH_PATH, MESSAGE_PATH};
use crate::mesh::snapshot::TurnState;
use crate::mesh::steering::{SteerHandle, answer};
use crate::mesh::test_support::envoy_model::{EnvoyModel, owner_context};
use crate::mesh::test_support::sbx::{SbxEnv, stub_stock_kits};
use crate::mesh::test_support::{
    Compatibility, OriginName, TempDir, TrustList, disable_ingress_control, mesh_paths,
    rnsd_config, snapshot_fixture, wait_past_the_second_of, wait_until,
};
use crate::mesh::trust::TrustOptions;
use crate::mesh::work::area::RUN_STATE_DIR;
use crate::mesh::{decode_hex, hex_lower, mesh_cache_dir, mesh_config_dir, short};
use crate::repl::idle::testing::driver_on_a_fresh_state;
use crate::supervisor::mailbox::EnvelopePayload;
use crate::testing::TestConfigDirGuard;
use crate::worker_run::protocol::{PROTOCOL_VERSION, RunOutcome, RunOutcomeStatus, RunUsage};

use rns_transport::rand_core::{OsRng, RngCore};
use rns_transport::stamp::{
    DESTINATION_COST, DESTINATION_VALUE, GrindOptions, GrindOutcome, StampLength, generate_stamp,
};
use serde_json::{Value, json};
use serial_test::serial;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, str};
use tokio::time::sleep;

const RETICULUM_PIN: &str = "88bbf939a8e2a3b61f2504d011cfd685c9de290c";
const LXMF_PIN: &str = "15ca16fc37e7992cbc6c18cc936479befebad91c";
const SETUP_SH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/scripts/mesh-interop/setup.sh"
));
const HARNESS_README: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/scripts/mesh-interop/README.md"
));
const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/scripts/mesh-interop/reference_peer.py"
);
const SCRIPT_SOURCE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/scripts/mesh-interop/reference_peer.py"
));
const SETUP_SH_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/mesh-interop/setup.sh");

/// A link open or a path wait on the reference's side.
const LINK_TIMEOUT: Duration = Duration::from_secs(15);
/// One request to us, answered or timed out, on the reference's side.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A request to us that nothing answers, so the reference's own wait is the whole cost.
const UNANSWERED_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A command that has to wait for a request to us to time out before it can fall back.
const STORE_AND_FORWARD_TIMEOUT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(50);
/// How long a sighting must hold still to count as settled; longer than rnsd waits before
/// it retransmits an announce it relayed.
const ANNOUNCE_SETTLE: Duration = Duration::from_secs(3);
/// How long rnsd may take to exit on SIGTERM. Since RNS 1.6.2 an AutoInterface's detach
/// shuts its UDP listeners down one network interface after another
/// (RNS/Interfaces/AutoInterface.py:619-632), about a second each on a host with several.
const RNSD_EXIT_GRACE: Duration = Duration::from_secs(30);

const NO_ACCESS: u64 = 0xf1;
const INVALID_DATA: u64 = 0xf4;
const THROTTLED: u64 = 0xf6;
/// LXMF's custom-type and custom-data field keys (`lxmf_core::constants`), as the reference
/// serialises them: integer map keys become decimal strings in JSON.
const FIELD_CUSTOM_TYPE: &str = "251";
const FIELD_CUSTOM_DATA: &str = "252";

/// What `reference_peer.py` prints once it listens.
struct Ready {
    relay_port: u16,
    identity_hash: String,
    destination_hash: String,
    name_hash: String,
    instance_id: String,
}

struct Reference {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    events: VecDeque<Value>,
    next_id: u64,
    ready: Ready,
    /// With `COYOTE_MESH_INTEROP_DEBUG` set, where this crate's captured `mesh` debug log
    /// stood when the reference was spawned; everything after it is printed to stderr
    /// when the reference is torn down, so a silent drop on either side can be placed.
    debug_mark: Option<usize>,
}

/// Where the clones and the venv live: `COYOTE_MESH_INTEROP_DIR`, else `setup.sh`'s default.
fn interop_dir() -> PathBuf {
    env::var_os("COYOTE_MESH_INTEROP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").expect("HOME is set"))
                .join(".cache/coyote/mesh-interop")
        })
}

/// The interpreter to spawn: `COYOTE_MESH_INTEROP_PYTHON`, else the venv `setup.sh` built
/// under `dir`, else whatever `python3` is on the path. A bare name is resolved against this
/// process's `PATH` here: the netns relay is launched under `sudo -n`, whose `secure_path`
/// would resolve it differently.
fn interop_python(dir: &Path) -> PathBuf {
    let python = env::var_os("COYOTE_MESH_INTEROP_PYTHON")
        .map(PathBuf::from)
        .or_else(|| {
            let venv = dir.join("venv").join("bin").join("python");
            venv.is_file().then_some(venv)
        })
        .unwrap_or_else(|| PathBuf::from("python3"));
    if python.components().count() != 1 {
        return python;
    }
    env::var_os("PATH")
        .and_then(|path| {
            env::split_paths(&path)
                .map(|dir| dir.join(&python))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or(python)
}

/// `COYOTE_MESH_INTEROP` read by value: unset, empty, `0` and `false`/`no`/`off` (in any
/// ASCII case) leave the suites off; anything else switches them on.
fn interop_switch_is_on(value: Option<&OsStr>) -> bool {
    let Some(value) = value else { return false };
    let value = value.to_string_lossy();
    let value = value.trim();
    !(value.is_empty()
        || value == "0"
        || ["false", "no", "off"]
            .iter()
            .any(|off| value.eq_ignore_ascii_case(off)))
}

pub(super) fn interop_enabled() -> bool {
    interop_switch_is_on(env::var_os("COYOTE_MESH_INTEROP").as_deref())
}

/// The `skipping:` line for a suite that is off: with the switch set to an off value, the
/// value as observed, so a typo in it is not mistaken for an unset variable.
pub(super) fn off_switch_skip_line(instructions: &str) -> String {
    match env::var_os("COYOTE_MESH_INTEROP") {
        Some(value) => format!(
            "skipping: COYOTE_MESH_INTEROP={value:?} is off; set it to 1 and run {instructions}"
        ),
        None => format!("skipping: set COYOTE_MESH_INTEROP=1 and run {instructions}"),
    }
}

/// The interop directory and the interpreter, once both clones are present and at their
/// pins. Every miss is a panic naming `scripts/mesh-interop/setup.sh`, so CI cannot pass
/// by skipping.
pub(super) fn require_reference() -> (PathBuf, PathBuf) {
    let dir = interop_dir();
    for (name, pin) in [("reticulum", RETICULUM_PIN), ("lxmf", LXMF_PIN)] {
        let clone = dir.join(name);
        assert!(
            clone.is_dir(),
            "{} is missing; run scripts/mesh-interop/setup.sh",
            clone.display()
        );
        // A root test process verifying a user-owned clone: without this git refuses the
        // repository as dubiously owned and prints nothing.
        let clone_path = clone.display().to_string();
        let out = Command::new("git")
            .args(["-c", &format!("safe.directory={clone_path}")])
            .args(["-C", &clone_path, "rev-parse", "HEAD"])
            .output()
            .expect("git runs");
        let head = str::from_utf8(&out.stdout).unwrap().trim().to_string();
        assert!(
            out.status.success() && !head.is_empty(),
            "git rev-parse HEAD in {clone_path} failed ({}): {}; run scripts/mesh-interop/setup.sh",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        assert_eq!(
            head,
            pin,
            "{} is at {head} but the suite pins {pin}; run scripts/mesh-interop/setup.sh",
            clone.display()
        );
    }
    let python = interop_python(&dir);
    (dir, python)
}

impl Reference {
    /// `spawn_grinding_its_own_stamps` with the peer destination stamped from here, so
    /// its announces go out at once; see `stamp`.
    async fn spawn() -> Option<Self> {
        let mut reference = Self::spawn_grinding_its_own_stamps(&[]).await?;
        reference.stamp("peer").await;
        Some(reference)
    }

    /// `None` when the suite is not switched on; see `require_reference` for what happens
    /// once it is. The reference grinds its announce stamps itself, as RNS does.
    async fn spawn_grinding_its_own_stamps(args: &[&str]) -> Option<Self> {
        if !interop_enabled() {
            eprintln!("{}", off_switch_skip_line("scripts/mesh-interop/setup.sh"));
            return None;
        }
        crate::testing::install_log_collector();
        let debug_mark = env::var_os("COYOTE_MESH_INTEROP_DEBUG")
            .map(|_| crate::testing::debug_snapshot().len());
        let (dir, python) = require_reference();
        let pythonpath = format!(
            "{}:{}",
            dir.join("reticulum").display(),
            dir.join("lxmf").display()
        );
        let mut child = Command::new(&python)
            .arg(SCRIPT)
            .args(args)
            .env("PYTHONPATH", pythonpath)
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|err| {
                panic!(
                    "failed to spawn {} {SCRIPT}: {err}; run scripts/mesh-interop/setup.sh",
                    python.display()
                )
            });
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut reference = Self {
            child,
            stdin,
            lines,
            events: VecDeque::new(),
            next_id: 0,
            ready: Ready {
                relay_port: 0,
                identity_hash: String::new(),
                destination_hash: String::new(),
                name_hash: String::new(),
                instance_id: String::new(),
            },
            debug_mark,
        };
        let line = reference.next_line(Instant::now() + LINK_TIMEOUT).await;
        let ready: Value = line
            .strip_prefix("READY ")
            .map(|json| serde_json::from_str(json).unwrap())
            .unwrap_or_else(|| panic!("the reference did not start: {line}"));
        let text = |key: &str| ready[key].as_str().unwrap().to_string();
        reference.ready = Ready {
            relay_port: u16::try_from(ready["relay_port"].as_u64().unwrap()).unwrap(),
            identity_hash: text("identity_hash"),
            destination_hash: text("destination_hash"),
            name_hash: text("name_hash"),
            instance_id: text("instance_id"),
        };
        Some(reference)
    }

    /// Gives the reference's `destination`, `peer` or `pn`, an announce stamp ground here.
    /// RNS 1.6.2 grinds one before a destination's first announce, on a single core on
    /// macOS, which takes longer on average than this suite waits for an announce.
    async fn stamp(&mut self, destination: &str) {
        let reply = self
            .send(
                "stamp_material",
                json!({ "destination": destination }),
                REQUEST_TIMEOUT,
            )
            .await;
        let material = reply["stamp_material"]
            .as_str()
            .and_then(decode_hex)
            .unwrap_or_else(|| {
                panic!("the reference's stamp_material reply carries no hex material: {reply}")
            });
        let options = GrindOptions::default().with_deadline(Instant::now() + REQUEST_TIMEOUT);
        let outcome = tokio::task::spawn_blocking(move || {
            generate_stamp(
                &material,
                DESTINATION_VALUE,
                0,
                StampLength::Network,
                &options,
            )
        })
        .await
        .expect("the stamp grind does not panic")
        .expect("the stamp grind accepts the destination value");
        let GrindOutcome::Found((stamp, _)) = outcome else {
            panic!("no stamp for the reference's {destination} destination: {outcome:?}");
        };
        self.send(
            "set_stamp",
            json!({ "destination": destination, "stamp": hex_lower(&stamp) }),
            REQUEST_TIMEOUT,
        )
        .await;
    }

    /// Starts the reference's propagation node at stamp `cost`, stamps it and announces
    /// it; the `pn_start` reply.
    async fn start_propagation_node(&mut self, cost: u32) -> Value {
        let pn = self
            .send("pn_start", json!({ "cost": cost }), REQUEST_TIMEOUT)
            .await;
        self.stamp("pn").await;
        self.send("pn_announce", json!({}), REQUEST_TIMEOUT).await;
        pn
    }

    async fn next_line(&mut self, deadline: Instant) -> String {
        loop {
            match self.lines.try_recv() {
                Ok(line) => return line,
                Err(TryRecvError::Disconnected) => {
                    panic!(
                        "the reference exited: {:?}; run scripts/mesh-interop/setup.sh",
                        self.child.try_wait()
                    )
                }
                Err(TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting on the reference"
                    );
                    sleep(POLL).await;
                }
            }
        }
    }

    /// Runs one command and returns its reply; a reply that is not `ok` is a failure of
    /// the test. Events that arrive meanwhile are kept for `next_event`.
    async fn send(&mut self, cmd: &str, mut args: Value, timeout: Duration) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        args["id"] = json!(id);
        args["cmd"] = json!(cmd);
        writeln!(self.stdin, "{args}").unwrap();
        self.stdin.flush().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            let line = self.next_line(deadline).await;
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("the reference wrote {line:?}: {err}"));
            if value["id"].as_u64() == Some(id) {
                assert_eq!(value["ok"], json!(true), "{cmd} failed: {value}");
                return value;
            }
            if value.get("event").is_some() {
                self.events.push_back(value);
            }
        }
    }

    /// The next `kind` event, taken from the ones already heard first.
    async fn next_event(&mut self, kind: &str, timeout: Duration) -> Value {
        if let Some(at) = self.events.iter().position(|event| event["event"] == kind) {
            return self.events.remove(at).unwrap();
        }
        let deadline = Instant::now() + timeout;
        loop {
            let line = self.next_line(deadline).await;
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("the reference wrote {line:?}: {err}"));
            if value["event"] == kind {
                return value;
            }
            if value.get("event").is_some() {
                self.events.push_back(value);
            }
        }
    }

    /// Every event heard until `window` has passed, the ones already heard first. Unlike
    /// `next_event`, an empty window is not a failure.
    async fn events_within(&mut self, window: Duration) -> Vec<Value> {
        let deadline = Instant::now() + window;
        let mut heard: Vec<Value> = self.events.drain(..).collect();
        while Instant::now() < deadline {
            match self.lines.try_recv() {
                Ok(line) => heard.push(
                    serde_json::from_str(&line)
                        .unwrap_or_else(|err| panic!("the reference wrote {line:?}: {err}")),
                ),
                Err(TryRecvError::Disconnected) => {
                    panic!("the reference exited: {:?}", self.child.try_wait())
                }
                Err(TryRecvError::Empty) => sleep(POLL).await,
            }
        }
        heard
    }

    async fn announce(&mut self, display_name: Option<&str>) {
        self.send(
            "announce",
            json!({ "display_name": display_name }),
            REQUEST_TIMEOUT,
        )
        .await;
    }

    /// Asks `node` for `path` over a fresh identified link and returns the reply as the
    /// reference unpacked it: an integer for a refusal code, a map otherwise.
    async fn request(&mut self, node: &Node, path: &str, envelope: Value) -> Value {
        self.request_within(node, path, envelope, REQUEST_TIMEOUT)
            .await
    }

    /// `request` with the reference's own wait for the reply set to `timeout`: a reply
    /// that travels as a multi-segment Resource through Python RNS over loopback takes
    /// longer than a status round trip.
    async fn request_within(
        &mut self,
        node: &Node,
        path: &str,
        envelope: Value,
        timeout: Duration,
    ) -> Value {
        let reply = self.request_receipt(node, path, envelope, timeout).await;
        assert_eq!(reply["status"], json!("ready"), "{path}: {reply}");
        reply["response"].clone()
    }

    /// The reference's receipt for a request to `node`, however it ended: `status` is
    /// `ready` with the unpacked `response`, or `failed` with none once `timeout` passed.
    async fn request_receipt(
        &mut self,
        node: &Node,
        path: &str,
        envelope: Value,
        timeout: Duration,
    ) -> Value {
        let destination = node.runtime.current_destination_hash();
        self.request_to(&destination, &node.instance_id, path, envelope, timeout)
            .await
    }

    /// `request_receipt` for the session `instance_id` at `destination`, which need not
    /// be a node of this process.
    async fn request_to(
        &mut self,
        destination: &str,
        instance_id: &str,
        path: &str,
        envelope: Value,
        timeout: Duration,
    ) -> Value {
        self.send(
            "request",
            json!({
                "destination_hash": destination,
                "instance_id": instance_id,
                "path": path,
                "envelope": envelope,
                "timeout_secs": timeout.as_secs(),
            }),
            timeout + LINK_TIMEOUT,
        )
        .await
    }

    /// The Envelope a well-behaved requester sends: this reference's own name hash.
    fn envelope(&self, body: Value) -> Value {
        json!({ "v": 1, "name_hash": self.ready.name_hash, "body": body })
    }

    fn shut_down(&mut self) {
        let _ = writeln!(self.stdin, "{}", json!({ "id": 0, "cmd": "quit" }));
        let _ = self.stdin.flush();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(POLL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        self.shut_down();
        print_debug_log(self.debug_mark);
    }
}

/// This crate's captured debug log from `mark` on, and every warning, to stderr; nothing
/// without a mark.
fn print_debug_log(mark: Option<usize>) {
    let Some(mark) = mark else { return };
    for line in crate::testing::debug_snapshot().iter().skip(mark) {
        eprintln!("[coyote] DEBUG {line}");
    }
    for line in crate::testing::warn_snapshot() {
        eprintln!("[coyote] WARN {line}");
    }
}

/// The pinned Python `rnsd`, sharing its instance where no other daemon listens: this
/// crate's nodes attach to it as shared-instance clients, the way they attach to a
/// host's rnsd.
/// The config dir outlives a `respawn`, so the second rnsd is the first one restarted:
/// same endpoint, same `storage/`, same PYTHONPATH and stderr sink.
struct Rnsd {
    child: Child,
    config_dir: TempDir,
    python: PathBuf,
    pythonpath: String,
    entry: MeshRnsd,
    /// `Some` under `RnsdStderr::Capture`.
    stderr: Option<Arc<parking_lot::Mutex<String>>>,
    /// As `Reference::debug_mark`: this crate's debug log from the spawn on is printed
    /// at teardown when `COYOTE_MESH_INTEROP_DEBUG` is set.
    debug_mark: Option<usize>,
}

/// How `Rnsd::instance` puts the shared instance on an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstanceTransport {
    /// What rnsd picks by itself on this host: an abstract socket on Linux and Android,
    /// loopback TCP everywhere else.
    Default,
    /// Loopback TCP on every host, asked for with `shared_instance_type = tcp`.
    #[expect(dead_code, reason = "constructed by the relay regression tests")] // TASK-2023
    Tcp,
}

/// Where rnsd's stderr goes.
enum RnsdStderr {
    Inherit,
    /// Into a buffer `Rnsd::stderr_text` reads. The pipe is drained as rnsd writes, so a
    /// full pipe never blocks it.
    #[expect(dead_code, reason = "constructed by the relay regression tests")] // TASK-2023
    Capture,
}

impl Rnsd {
    /// `None` when the suite is not switched on; see `require_reference` for what happens
    /// once it is.
    async fn spawn(tag: &str) -> Option<Self> {
        let (instance, entry) = Self::instance(InstanceTransport::Default);
        Self::spawn_with(
            tag,
            &format!(
                "[reticulum]\nenable_transport = No\nshare_instance = Yes\n{instance}[logging]\nloglevel = 6\n[interfaces]\n"
            ),
            entry,
            Vec::new(),
            RnsdStderr::Inherit,
        )
        .await
    }

    /// rnsd on `config`, ready once `entry` answers. `pythonpath_prefix` goes in front of
    /// the pinned RNS and LXMF checkouts on PYTHONPATH, in order.
    async fn spawn_with(
        tag: &str,
        config: &str,
        entry: MeshRnsd,
        pythonpath_prefix: Vec<PathBuf>,
        stderr: RnsdStderr,
    ) -> Option<Self> {
        if !interop_enabled() {
            eprintln!("{}", off_switch_skip_line("scripts/mesh-interop/setup.sh"));
            return None;
        }
        crate::testing::install_log_collector();
        let debug_mark = env::var_os("COYOTE_MESH_INTEROP_DEBUG")
            .map(|_| crate::testing::debug_snapshot().len());
        let (dir, python) = require_reference();
        let pythonpath = pythonpath_prefix
            .into_iter()
            .chain([dir.join("reticulum"), dir.join("lxmf")])
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(":");
        let stderr = match stderr {
            RnsdStderr::Inherit => None,
            RnsdStderr::Capture => Some(Arc::default()),
        };
        let config_dir = TempDir::new(tag);
        fs::write(config_dir.path.join("config"), config).unwrap();
        let child = Self::launch(&python, &pythonpath, &config_dir, stderr.as_ref());
        let mut rnsd = Self {
            child,
            config_dir,
            python,
            pythonpath,
            entry,
            stderr,
            debug_mark,
        };
        rnsd.wait_ready().await;
        Some(rnsd)
    }

    /// The `[reticulum]` lines that put the shared instance on an endpoint of this run's
    /// own, and the `mesh.rnsd` a node attaches with. Under `Default` rnsd shares on an
    /// abstract socket named by `instance_name` on Linux and Android and on loopback TCP
    /// everywhere else; `Tcp` names the TCP type so Linux shares on loopback TCP too.
    ///
    /// On TCP rnsd also binds its RPC listener on `instance_control_port`, and the
    /// default is the host rnsd's, so both ports are this run's own. A shared port in
    /// use would turn this rnsd into a client of whoever holds it rather than fail.
    fn instance(transport: InstanceTransport) -> (String, MeshRnsd) {
        let shared_instance_type = match transport {
            InstanceTransport::Tcp => "shared_instance_type = tcp\n",
            InstanceTransport::Default if Platform::current() == Platform::Linux => {
                let name = format!("coyote-interop-{}-{}", std::process::id(), unix_nanos());
                return (
                    format!("instance_name = {name}\n"),
                    MeshRnsd {
                        port: None,
                        instance: Some(name),
                    },
                );
            }
            InstanceTransport::Default => "",
        };
        let (shared, control) = two_free_ports();
        (
            format!(
                "{shared_instance_type}shared_instance_port = {shared}\ninstance_control_port = {control}\n"
            ),
            MeshRnsd {
                port: Some(shared),
                instance: None,
            },
        )
    }

    async fn answers(&self) -> bool {
        self.shared_instance_answers().await && self.rpc_answers().await
    }

    /// Whether rnsd's RPC listener answers an `interface_stats` call. The shared
    /// instance's port listens from inside its constructor
    /// (RNS/Interfaces/LocalInterface.py:399-403), before rnsd sets the instance's `OUT`
    /// flag (RNS/Reticulum.py:443-444), and a client accepted in between is spawned with
    /// `OUT` still false (LocalInterface.py:422 and :447). rnsd never writes to such a
    /// client (RNS/Transport.py:1752), so it hears no announce rnsd relays. The RPC
    /// listener is bound only after that (Reticulum.py:407).
    async fn rpc_answers(&self) -> bool {
        RnsdLanReader::new(
            RnsdLocator {
                dir_override: Some(self.config_dir.path.clone()),
            },
            self.entry.instance(),
        )
        .interface_states()
        .await
        .is_some()
    }

    /// A TCP entry holds its port; an abstract-socket entry holds none.
    async fn shared_instance_answers(&self) -> bool {
        use rns_transport::iface::local::{LocalUnixEndpoint, preflight_unix_connect};
        match self.entry.port {
            Some(port) => tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok(),
            None => preflight_unix_connect(&LocalUnixEndpoint::from_config_value(&format!(
                "@rns/{}",
                self.entry.instance()
            )))
            .await
            .is_ok(),
        }
    }

    /// rnsd prints through a bare `print()`: a piped stdout nobody reads would block it,
    /// so it is dropped unless `COYOTE_MESH_INTEROP_DEBUG` asks for it.
    fn launch(
        python: &Path,
        pythonpath: &str,
        config_dir: &TempDir,
        stderr: Option<&Arc<parking_lot::Mutex<String>>>,
    ) -> Child {
        let stdout = if env::var_os("COYOTE_MESH_INTEROP_DEBUG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        };
        let mut child = Command::new(python)
            .args(["-m", "RNS.Utilities.rnsd", "--config"])
            .arg(&config_dir.path)
            .arg("-vv")
            .env("PYTHONPATH", pythonpath)
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(if stderr.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .spawn()
            .unwrap_or_else(|err| {
                panic!(
                    "failed to spawn {} -m RNS.Utilities.rnsd: {err}; run scripts/mesh-interop/setup.sh",
                    python.display()
                )
            });
        if let Some(buffer) = stderr {
            let pipe = child.stderr.take().unwrap();
            let buffer = Arc::clone(buffer);
            thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let mut text = buffer.lock();
                    text.push_str(&line);
                    text.push('\n');
                }
            });
        }
        child
    }

    async fn wait_ready(&mut self) {
        let deadline = Instant::now() + LINK_TIMEOUT;
        while !self.answers().await {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "rnsd exited {status} before it listened; run scripts/mesh-interop/setup.sh"
                );
            }
            assert!(
                Instant::now() < deadline,
                "rnsd did not listen at {} within {LINK_TIMEOUT:?}; run scripts/mesh-interop/setup.sh",
                self.entry.endpoint()
            );
            sleep(POLL).await;
        }
    }

    /// The `mesh.rnsd` a node joins this rnsd's shared instance with.
    fn entry(&self) -> MeshRnsd {
        self.entry.clone()
    }

    /// Everything rnsd has written to stderr so far, across respawns; empty unless
    /// spawned with `RnsdStderr::Capture`.
    #[expect(dead_code, reason = "read by the relay regression tests")] // TASK-2023
    fn stderr_text(&self) -> String {
        self.stderr
            .as_ref()
            .map(|buffer| buffer.lock().clone())
            .unwrap_or_default()
    }

    /// SIGTERM, then the exit status; a child still running `RNSD_EXIT_GRACE` later is
    /// killed.
    fn terminate(&mut self) -> ExitStatus {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.child.id().to_string())
            .status();
        let deadline = Instant::now() + RNSD_EXIT_GRACE;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status;
            }
            thread::sleep(POLL);
        }
        let _ = self.child.kill();
        self.child.wait().unwrap()
    }

    /// rnsd again on the same config dir: the restarted daemon the attached clients redial.
    async fn respawn(&mut self) {
        self.child = Self::launch(
            &self.python,
            &self.pythonpath,
            &self.config_dir,
            self.stderr.as_ref(),
        );
        self.wait_ready().await;
    }
}

impl Drop for Rnsd {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        print_debug_log(self.debug_mark);
    }
}

/// Two distinct loopback ports nothing holds, both bound before either is released so
/// the second bind cannot be handed the first port back.
fn two_free_ports() -> (u16, u16) {
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    (
        first.local_addr().unwrap().port(),
        second.local_addr().unwrap().port(),
    )
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// A `discovery_port` and `data_port` for an rnsd AutoInterface of this run's own: the
/// host's own rnsd may already hold the defaults. AutoInterface also binds the
/// port after `discovery_port` for unicast discovery, so that one is held free too, and
/// all three are bound before any is released.
fn auto_interface_ports() -> (u16, u16) {
    loop {
        let discovery = std::net::UdpSocket::bind("[::]:0").unwrap();
        let port = discovery.local_addr().unwrap().port();
        let Some(_unicast) = port
            .checked_add(1)
            .and_then(|next| std::net::UdpSocket::bind(("::", next)).ok())
        else {
            continue;
        };
        let data = std::net::UdpSocket::bind("[::]:0").unwrap();
        return (port, data.local_addr().unwrap().port());
    }
}

/// This crate's node joined to the reference's relay port, with a slot installed so
/// `/status` and `/message` are served.
struct Node {
    runtime: Arc<MeshRuntime>,
    slot: Arc<MeshSlot>,
    instance_id: String,
    port: u16,
    session: Session,
    /// Shared by every session of one user started on it; the dir is removed once the
    /// last of them is gone.
    tmp: Arc<TempDir>,
}

impl Node {
    /// `session` already carries the instance id, so a caller may have told the reference
    /// which aspect to watch before the start announce goes out.
    async fn start(tag: &str, port: u16, session: Session, trust: &TrustList) -> Self {
        Self::start_on(Arc::new(MeshSlot::default()), tag, port, session, trust).await
    }

    /// `start` on a slot the caller holds, such as an `AppState`'s.
    async fn start_on(
        slot: Arc<MeshSlot>,
        tag: &str,
        port: u16,
        session: Session,
        trust: &TrustList,
    ) -> Self {
        let tmp = TempDir::new(tag);
        trust.write(&mesh_paths(&tmp).config_dir);
        Self::join(slot, port, session, Arc::new(tmp)).await
    }

    /// A node joined to an `Rnsd` through `entry`. `port` has no meaning for it and
    /// reads 0.
    async fn start_local(tag: &str, entry: MeshRnsd, session: Session, trust: &TrustList) -> Self {
        let tmp = TempDir::new(tag);
        trust.write(&mesh_paths(&tmp).config_dir);
        let config = MeshConfig {
            rnsd: entry,
            ..MeshConfig::default()
        };
        Self::join_with(
            Arc::new(MeshSlot::default()),
            &config,
            0,
            session,
            Arc::new(tmp),
        )
        .await
    }

    /// A client of `rnsd` on `slot` and `tmp` that reads rnsd's config, so it can
    /// ask rnsd for its path table; started again on the same `tmp`, it is the same user
    /// with the peer table it kept.
    async fn start_reading_rnsd(slot: Arc<MeshSlot>, rnsd: &Rnsd, tmp: Arc<TempDir>) -> Self {
        let mut session = Session::default();
        let runtime = MeshRuntime::start(
            &MeshConfig {
                rnsd: rnsd.entry(),
                ..MeshConfig::default()
            },
            true,
            &mut session,
            mesh_paths(&tmp),
            NodeOptions {
                rnsd: RnsdLocator {
                    dir_override: Some(rnsd.config_dir.path.clone()),
                },
                ..interop_node_options()
            },
        )
        .await
        .unwrap();
        disable_ingress_control(&runtime).await;
        slot.install(runtime.clone()).unwrap();
        Self {
            instance_id: runtime.current_instance_id(),
            runtime,
            slot,
            port: 0,
            session,
            tmp,
        }
    }

    async fn join(slot: Arc<MeshSlot>, port: u16, session: Session, tmp: Arc<TempDir>) -> Self {
        Self::join_with(slot, &rnsd_config(port), port, session, tmp).await
    }

    /// `join_limiting_ingress` with announce ingress control off, so announces sent close
    /// together are filed as soon as they arrive.
    async fn join_with(
        slot: Arc<MeshSlot>,
        config: &MeshConfig,
        port: u16,
        session: Session,
        tmp: Arc<TempDir>,
    ) -> Self {
        let node = Self::join_limiting_ingress(slot, config, port, session, tmp).await;
        disable_ingress_control(&node.runtime).await;
        node
    }

    /// A node on `tmp` with the transport's announce ingress control as it runs outside
    /// tests. Every node started on one `tmp` loads the same identity, so each is a session
    /// of one user; a distinct `session` gives each its own instance.
    async fn join_limiting_ingress(
        slot: Arc<MeshSlot>,
        config: &MeshConfig,
        port: u16,
        mut session: Session,
        tmp: Arc<TempDir>,
    ) -> Self {
        let runtime = MeshRuntime::start(
            config,
            true,
            &mut session,
            mesh_paths(&tmp),
            interop_node_options(),
        )
        .await
        .unwrap();
        slot.install(runtime.clone()).unwrap();
        Self {
            instance_id: runtime.current_instance_id(),
            runtime,
            slot,
            port,
            session,
            tmp,
        }
    }

    fn name_hash(&self) -> String {
        name_hash_of(&self.instance_id)
    }

    async fn trust_reference(&self, reference: &Reference) {
        trust_peer(self, &reference.ready.destination_hash).await;
    }

    async fn stop(self) {
        assert!(self.slot.stop().await.unwrap());
    }

    /// Stops the node and keeps what a rejoin needs: the slot, the session with its
    /// instance id, and the identity and cache on disk.
    async fn leave(self) -> Parked {
        assert!(self.slot.stop().await.unwrap());
        Parked {
            slot: self.slot,
            port: self.port,
            session: self.session,
            tmp: self.tmp,
        }
    }
}

/// A node between `leave` and `rejoin`.
struct Parked {
    slot: Arc<MeshSlot>,
    port: u16,
    session: Session,
    tmp: Arc<TempDir>,
}

impl Parked {
    /// The same node again: same destination, same slot, a fresh transport.
    async fn rejoin(self) -> Node {
        Node::join(self.slot, self.port, self.session, self.tmp).await
    }
}

fn session_with_instance_id() -> (Session, String) {
    let mut session = Session::default();
    let instance_id = session.ensure_mesh_instance_id().to_string();
    (session, instance_id)
}

/// This crate's name hash for `scope.session.<instance_id>`.
fn name_hash_of(instance_id: &str) -> String {
    let name = session_destination_name(instance_id);
    hex_lower(&OriginName::of(&name).0)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn is_hex_of_len(text: &str, len: usize) -> bool {
    text.len() == len && text.chars().all(|c| c.is_ascii_hexdigit())
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("not a map: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn the_pins_agree_with_setup_sh_and_the_harness_readme() {
    for (name, pin) in [("RETICULUM_PIN", RETICULUM_PIN), ("LXMF_PIN", LXMF_PIN)] {
        let assignment = format!("{name}=\"{pin}\"");
        assert!(
            SETUP_SH.lines().any(|line| line == assignment),
            "scripts/mesh-interop/setup.sh does not pin {assignment}"
        );
        assert!(
            HARNESS_README.contains(pin),
            "scripts/mesh-interop/README.md does not name {pin}"
        );
    }
    let installs: Vec<&str> = SETUP_SH
        .lines()
        .filter(|line| line.contains("pip install"))
        .filter(|line| {
            line.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == "rns" || word == "lxmf")
        })
        .collect();
    assert_eq!(
        installs,
        Vec::<&str>::new(),
        "setup.sh installs the reference from a package index instead of the pinned clones"
    );

    let magic = str::from_utf8(&ANNOUNCE_MAGIC).unwrap();
    for present in [
        format!("`{magic}`"),
        "scope.session.<instance_id>".to_string(),
    ] {
        assert!(
            HARNESS_README.contains(&present),
            "scripts/mesh-interop/README.md does not spell {present:?}"
        );
    }
    // Assembled at runtime so the mesh source guard does not match this test's text.
    let old_app = ["coy", "ote"].concat();
    for absent in [
        ["COY", "M"].concat(),
        format!("{old_app}.mesh"),
        format!("{old_app}.peer/"),
        format!("{old_app}.knock/"),
    ] {
        assert!(
            !HARNESS_README.contains(&absent),
            "scripts/mesh-interop/README.md still spells {absent:?}"
        );
        assert!(
            !SCRIPT_SOURCE.contains(&absent),
            "scripts/mesh-interop/reference_peer.py still spells {absent:?}"
        );
    }
    for line in [
        format!("MESH_APP = {:?}", "scope"),
        format!("ANNOUNCE_MAGIC = b{magic:?}"),
        format!("return ({:?}, instance_id)", "session"),
    ] {
        assert!(
            SCRIPT_SOURCE.lines().any(|l| l.trim() == line),
            "scripts/mesh-interop/reference_peer.py does not spell {line:?}"
        );
    }
}

#[test]
fn the_interop_switch_reads_its_value() {
    assert!(!interop_switch_is_on(None));
    for off in ["", " ", "0", "false", "FALSE", "no", "off", "Off"] {
        assert!(!interop_switch_is_on(Some(OsStr::new(off))), "{off:?}");
    }
    for on in ["1", "yes", "true", "on", "anything"] {
        assert!(interop_switch_is_on(Some(OsStr::new(on))), "{on:?}");
    }
    for off in ["0", "false", "no", "off"] {
        assert!(
            HARNESS_README.contains(&format!("`{off}`")),
            "scripts/mesh-interop/README.md does not list `{off}` as an off value"
        );
    }
}

/// `git <args>` in `cwd`, which must succeed.
fn git(cwd: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `setup.sh` against `dir`: (exit status, stdout, stderr).
fn run_setup_sh(dir: &std::path::Path) -> (bool, String, String) {
    let out = Command::new("bash")
        .arg(SETUP_SH_PATH)
        .env("COYOTE_MESH_INTEROP_DIR", dir)
        .output()
        .expect("bash runs setup.sh");
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The setup script, probed on the script itself rather than its text: `setup.sh` honours
/// `COYOTE_MESH_INTEROP_DIR`, re-pins a clone that drifted off its pin, verifies both `HEAD`s,
/// prints the environment exports and writes the same to `env.sh`; a second run changes
/// nothing and fetches nothing; a clone that cannot reach its pin is a failure that leaves
/// no `env.sh` behind. Seeded from the local clones, so it needs no network, and it reuses
/// the local venv so it installs nothing.
#[test]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
fn setup_sh_repins_a_drifted_clone_reruns_idempotently_and_refuses_an_unreachable_pin() {
    if !interop_enabled() {
        eprintln!("{}", off_switch_skip_line("scripts/mesh-interop/setup.sh"));
        return;
    }
    let source = interop_dir();
    for name in ["reticulum", "lxmf"] {
        assert!(
            source.join(name).is_dir(),
            "{} is missing; run scripts/mesh-interop/setup.sh",
            source.join(name).display()
        );
    }
    let tmp = TempDir::new("setup-sh");

    // A directory whose reticulum clone drifted one commit off the pin and whose lxmf clone
    // is already pinned.
    let drifted = tmp.path.join("drifted");
    std::fs::create_dir_all(&drifted).unwrap();
    for name in ["reticulum", "lxmf"] {
        git(
            &tmp.path,
            &[
                "clone",
                "--quiet",
                &source.join(name).display().to_string(),
                &drifted.join(name).display().to_string(),
            ],
        );
    }
    git(
        &drifted.join("reticulum"),
        &["checkout", "--quiet", "--detach", "HEAD~1"],
    );
    assert_ne!(
        git(&drifted.join("reticulum"), &["rev-parse", "HEAD"]),
        RETICULUM_PIN
    );
    let venv = source.join("venv");
    if venv.join("bin").join("python").is_file() {
        std::os::unix::fs::symlink(&venv, drifted.join("venv")).unwrap();
    }

    let (ok, stdout, stderr) = run_setup_sh(&drifted);
    assert!(ok, "first run failed:\n{stderr}");
    for (name, pin) in [("reticulum", RETICULUM_PIN), ("lxmf", LXMF_PIN)] {
        assert_eq!(
            git(&drifted.join(name), &["rev-parse", "HEAD"]),
            pin,
            "{name} was not re-pinned"
        );
    }
    let exports: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        exports.len(),
        3,
        "stdout is exactly the three exports:\n{stdout}"
    );
    assert!(
        exports[0].starts_with("export COYOTE_MESH_INTEROP_DIR="),
        "{stdout}"
    );
    assert!(exports[0].ends_with("/drifted"), "{stdout}");
    assert!(
        exports[1].starts_with("export COYOTE_MESH_INTEROP_PYTHON="),
        "{stdout}"
    );
    assert!(exports[2].starts_with("export PYTHONPATH="), "{stdout}");
    assert!(exports[2].contains("/drifted/reticulum:"), "{stdout}");
    assert!(exports[2].ends_with("/drifted/lxmf"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(drifted.join("env.sh")).unwrap(),
        stdout,
        "env.sh is what was printed"
    );
    assert!(
        stderr.contains(&format!("at {RETICULUM_PIN}"))
            && stderr.contains(&format!("at {LXMF_PIN}")),
        "both pins are reported:\n{stderr}"
    );
    assert!(
        !stderr.contains("pip install") || !stderr.contains(" rns"),
        "the reference is never pip-installed:\n{stderr}"
    );

    // Idempotent: the second run neither clones, fetches nor rebuilds, and prints the same.
    let (ok, stdout_again, stderr_again) = run_setup_sh(&drifted);
    assert!(ok, "second run failed:\n{stderr_again}");
    assert_eq!(stdout_again, stdout, "the exports changed between runs");
    for verb in ["cloning", "fetching", "creating venv"] {
        assert!(
            !stderr_again.contains(verb),
            "the second run should not be {verb}:\n{stderr_again}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(drifted.join("env.sh")).unwrap(),
        stdout
    );

    // A reticulum clone with an unrelated history and a dead origin can never reach the pin.
    let unreachable = tmp.path.join("unreachable");
    std::fs::create_dir_all(&unreachable).unwrap();
    let bogus = unreachable.join("reticulum");
    std::fs::create_dir_all(&bogus).unwrap();
    git(&bogus, &["init", "--quiet"]);
    git(
        &bogus,
        &[
            "-c",
            "user.email=probe@example.invalid",
            "-c",
            "user.name=probe",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "unrelated",
        ],
    );
    let dead_origin = tmp.path.join("no-such-remote");
    git(
        &bogus,
        &[
            "remote",
            "add",
            "origin",
            &dead_origin.display().to_string(),
        ],
    );
    git(
        &tmp.path,
        &[
            "clone",
            "--quiet",
            &source.join("lxmf").display().to_string(),
            &unreachable.join("lxmf").display().to_string(),
        ],
    );
    let (ok, stdout, _stderr) = run_setup_sh(&unreachable);
    assert!(!ok, "setup.sh must fail when a clone cannot reach its pin");
    assert_eq!(stdout, "", "a failed run prints no exports");
    assert!(
        !unreachable.join("env.sh").exists(),
        "a failed run leaves no env.sh behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn the_reference_announce_is_filed_and_it_derives_our_destination_from_our_announce() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    assert_eq!(
        reference.ready.name_hash,
        name_hash_of(&reference.ready.instance_id)
    );
    let (session, instance_id) = session_with_instance_id();
    reference
        .send(
            "watch",
            json!({ "instance_id": instance_id }),
            REQUEST_TIMEOUT,
        )
        .await;
    let node = Node::start(
        "interop-announce",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;

    let heard = reference.next_event("announce", LINK_TIMEOUT).await;
    let ours = node.runtime.current_destination_hash();
    assert_eq!(
        heard["destination_hash"],
        json!(ours),
        "the reference heard our announce: {heard}"
    );
    assert_eq!(heard["derived_destination_hash"], json!(ours), "{heard}");
    assert_eq!(heard["identity_hash"], json!(node.runtime.fingerprint()));
    assert_eq!(heard["decoded"]["magic_ok"], json!(true), "{heard}");
    assert_eq!(heard["decoded"]["version"], json!(1), "{heard}");
    assert_eq!(heard["decoded"]["display_name"], Value::Null, "{heard}");

    reference.announce(Some("Reference")).await;
    let peers = node.runtime.peers();
    let destination = reference.ready.destination_hash.clone();
    wait_until("the node to file the reference", || {
        peers.get(&destination).is_some()
    })
    .await;
    let filed = peers.get(&destination).unwrap();
    assert_eq!(filed.identity_hash, reference.ready.identity_hash);
    assert_eq!(filed.name_hash, reference.ready.name_hash);
    assert_eq!(filed.display_name.as_deref(), Some("Reference"));
    assert_eq!(filed.protocol_version, 1);
    assert_eq!(filed.compatibility, Compatibility::Compatible);

    node.stop().await;
    drop(reference);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn the_reference_takes_our_announce_for_its_stamp() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-announce-stamp",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    let destination = node.runtime.current_destination_hash();
    reference
        .send(
            "wait_path",
            json!({
                "destination_hash": destination,
                "timeout_secs": LINK_TIMEOUT.as_secs(),
            }),
            LINK_TIMEOUT + POLL,
        )
        .await;

    let stamp = reference
        .send(
            "stamp_value",
            json!({ "destination_hash": destination }),
            REQUEST_TIMEOUT,
        )
        .await;
    let required = stamp["destination_cost"].as_f64().unwrap();
    let value = stamp["stamp_value"]
        .as_f64()
        .unwrap_or_else(|| panic!("the reference kept no stamp value: {stamp}"));
    assert!(
        value >= required,
        "the announce stamp is worth {value}, below the reference's {required}: {stamp}"
    );

    node.stop().await;
    drop(reference);
}

/// The one reference here that grinds its own announce stamp, as RNS 1.6.2 does, while the
/// node runs its production stamp policy. The reference targets exactly the 23.5 that RNS
/// 1.6.2 requires of an announce rather than its default 25, so the stamp sits on the
/// boundary that policy enforces. On a single core on macOS (RNS/Stamps.py:344-347) that
/// grind averages about 16 s, against about 47 s at 25, which put one run in fifty past
/// the wait below.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn an_announce_the_reference_stamped_itself_is_filed_and_the_reference_answers() {
    const PYTHON_GRIND_TIMEOUT: Duration = Duration::from_secs(180);
    let Some(mut reference) =
        Reference::spawn_grinding_its_own_stamps(&["--announce-at-required-cost"]).await
    else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-python-stamp",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    reference.announce(Some("Reference")).await;

    let destination = reference.ready.destination_hash.clone();
    let peers = node.runtime.peers();
    let deadline = Instant::now() + PYTHON_GRIND_TIMEOUT;
    while peers.get(&destination).is_none() {
        assert!(
            Instant::now() < deadline,
            "the node did not file the reference's own stamped announce within {PYTHON_GRIND_TIMEOUT:?}"
        );
        sleep(POLL).await;
    }
    let stamp = reference
        .send(
            "own_stamp_value",
            json!({ "destination": "peer" }),
            REQUEST_TIMEOUT,
        )
        .await;
    assert_eq!(
        stamp["destination_cost"].as_f64(),
        Some(DESTINATION_COST),
        "{stamp}"
    );
    let value = stamp["stamp_value"]
        .as_f64()
        .unwrap_or_else(|| panic!("the reference holds no announce stamp: {stamp}"));
    assert!(
        value >= DESTINATION_COST,
        "the reference's own announce stamp is worth {value}, below {DESTINATION_COST}: {stamp}"
    );
    node.trust_reference(&reference).await;
    let desc = node
        .runtime
        .resolve_destination(&destination)
        .await
        .expect("the reference's announce gives the node a description");
    let card = node
        .runtime
        .request_status(crate::mesh::message::Route::unasked(desc))
        .await
        .unwrap();
    assert_eq!(card.state.code, 1);
    let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
    assert_eq!(heard["path"], json!("/status"), "{heard}");

    node.stop().await;
    drop(reference);
}

/// Ceiling on the automatic fetch after a rejoin: the join-time sync finds no node yet and
/// asks again after `PROPAGATION_SYNC_SHORT_RETRY`, by when the node is filed.
const AUTOMATIC_SYNC_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Printed(parking_lot::Mutex<Vec<String>>);

impl NotificationSink for Printed {
    fn notify(&self, rendered: RenderedNotification) {
        self.0.lock().extend(rendered.lines().iter().cloned());
    }
}

/// Trusts `destination` on `node` once its announce has been filed.
async fn trust_peer(node: &Node, destination: &str) {
    let peers = node.runtime.peers();
    wait_until("the node to file the peer", || {
        peers.get(destination).is_some()
    })
    .await;
    node.runtime
        .trust()
        .trust_destination(
            node.slot.as_ref(),
            destination,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
}

/// Waits until `node`'s sighting of `destination` holds still for `ANNOUNCE_SETTLE`: rnsd
/// retransmits an announce a moment after relaying it, and that second sighting must land
/// before a test reads `last_seen` or stops the node to see what a restart forgets.
async fn await_settled_sighting(node: &Node, destination: &str) {
    let peers = node.runtime.peers();
    let last_seen = || {
        peers
            .get(destination)
            .unwrap_or_else(|| panic!("{destination} is not in the peer table"))
            .last_seen
    };
    let deadline = Instant::now() + LINK_TIMEOUT;
    loop {
        let heard = last_seen();
        sleep(ANNOUNCE_SETTLE).await;
        if last_seen() == heard {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the sighting of {destination} never held still for {ANNOUNCE_SETTLE:?} within {LINK_TIMEOUT:?}"
        );
    }
}

/// What `mesh__peers` answers with `args` on the node in `app`'s slot, called as the
/// model calls it.
async fn peers_tool(app: &Arc<AppState>, args: &Value) -> Value {
    crate::function::mesh::peers_tool_for_app(app, args)
        .await
        .unwrap()
}

/// The row of a `mesh__peers` answer for `destination`.
fn peer_row(listed: &Value, destination: &str) -> Value {
    listed["peers"]
        .as_array()
        .unwrap_or_else(|| panic!("no peers in {listed}"))
        .iter()
        .find(|row| row["destination"] == json!(destination))
        .cloned()
        .unwrap_or_else(|| panic!("no row for {destination}: {listed}"))
}

async fn wait_for_propagation_node(node: &Node, pn_hash: &str) {
    let nodes = node.runtime.propagation_nodes();
    wait_until("the propagation node to be filed", || {
        nodes
            .snapshot()
            .iter()
            .any(|record| record.node.destination.address_hash.to_hex_string() == pn_hash)
    })
    .await;
}

async fn wait_for_pn_count(reference: &mut Reference, expected: u64) {
    let deadline = Instant::now() + LINK_TIMEOUT;
    loop {
        let count = reference.send("pn_count", json!({}), REQUEST_TIMEOUT).await;
        if count["count"] == json!(expected) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the propagation node never held {expected} messages: {count}"
        );
        sleep(POLL).await;
    }
}

/// The receiver runs under an `AppState` with the REPL's idle-time driver on its slot, so
/// what fetches the held message is the sync the driver runs when the node joins, against
/// the propagation node its table kept across the stop, and the retries that sync arms,
/// not a call from the test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_message_spooled_while_the_receiver_is_off_is_delivered_after_it_rejoins_without_a_command()
 {
    spooled_message_is_delivered_after_the_rejoin(NodeTableAtRejoin::Kept).await;
}

/// The same with the saved node table gone while the receiver is off: the join-time sync
/// finds no propagation node, and what fetches the held message is the driver's retry once
/// the node announces itself again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_spooled_message_is_delivered_after_a_rejoin_with_no_node_on_file_once_the_node_announces()
 {
    spooled_message_is_delivered_after_the_rejoin(NodeTableAtRejoin::Forgotten).await;
}

/// What the receiver's propagation-node table holds when it rejoins.
#[derive(Clone, Copy, PartialEq)]
enum NodeTableAtRejoin {
    /// The table saved at stop, loaded again at start.
    Kept,
    /// The saved table removed while the receiver was off, so it starts empty.
    Forgotten,
}

async fn spooled_message_is_delivered_after_the_rejoin(table: NodeTableAtRejoin) {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let sender = Node::start(
        "interop-sync-sender",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;

    let (app, driver) = driver_on_a_fresh_state();
    let printed = Arc::new(Printed::default());
    app.mesh
        .set_notifier(Arc::clone(&printed) as Arc<dyn NotificationSink>);
    let (session, _) = session_with_instance_id();
    // With the node kept, the rejoin's own sync screens the held message before any call
    // could trust the sender on the live node, and an untrusted signer's message is
    // discarded, so the receiver's trust file names the sender from the start; the
    // sender's destination survives its restart below.
    let trusts_sender = TrustList::default().destination(
        &sender.runtime.current_destination_hash(),
        sender.runtime.fingerprint(),
    );
    let receiver = Node::start_on(
        Arc::clone(&app.mesh),
        "interop-sync-receiver",
        reference.ready.relay_port,
        session,
        &trusts_sender,
    )
    .await;
    let receiver_destination = receiver.runtime.current_destination_hash();
    // Announces reach only the nodes joined when they are sent: the sender, up first, hears
    // the receiver's.
    trust_peer(&sender, &receiver_destination).await;

    let pn = reference.start_propagation_node(0).await;
    let pn_hash = pn["destination_hash"].as_str().unwrap().to_string();
    wait_for_propagation_node(&sender, &pn_hash).await;
    wait_for_propagation_node(&receiver, &pn_hash).await;

    let parked = receiver.leave().await;
    let left_at = SystemTime::now();
    assert!(app.mesh.get().is_none());

    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "held-1".to_string(),
        in_reply_to: None,
        title: None,
        content: "words for later".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };
    let sent = tokio::time::timeout(
        STORE_AND_FORWARD_TIMEOUT,
        sender.runtime.send_peer(&receiver_destination, &message),
    )
    .await
    .expect("the send falls back before the suite's ceiling")
    .unwrap();
    assert_eq!(
        sent.via,
        PeerVia::StoreAndForward,
        "the message went store-and-forward"
    );
    wait_for_pn_count(&mut reference, 1).await;

    if table == NodeTableAtRejoin::Forgotten {
        fs::remove_file(
            mesh_cache_dir(&mesh_paths(&parked.tmp).cache_dir).join(PROPAGATION_NODE_TABLE_FILE),
        )
        .expect("the stop saved the node table");
    }
    let receiver = parked.rejoin().await;
    assert!(app.mesh.get().is_some());
    let filed = receiver.runtime.propagation_nodes().snapshot();
    let on_file: Vec<_> = filed
        .iter()
        .map(|record| {
            (
                record.node.destination.address_hash.to_hex_string(),
                record.last_seen,
            )
        })
        .collect();
    match table {
        // The node table is saved at stop and loaded at start. Heard no later than the
        // stop means the node came from disk: a delayed self-announce from the reference
        // landing after the rejoin would carry a later `last_seen`, and nothing below
        // announces the node again.
        NodeTableAtRejoin::Kept => assert!(
            on_file.len() == 1 && on_file[0].0 == pn_hash && on_file[0].1 <= left_at,
            "the rejoined node starts with only the propagation node it saved at stop: {on_file:?}"
        ),
        NodeTableAtRejoin::Forgotten => assert!(
            on_file.is_empty(),
            "with no table on file, a node filed this early means the reference's delayed self-announce landed inside the off-window: {on_file:?}"
        ),
    }
    // The rejoined transport knows no identities yet; the sender's start announce, or the
    // sync's own ask of the mesh, brings back the key the held message was signed with.
    let sender = sender.leave().await.rejoin().await;
    if table == NodeTableAtRejoin::Forgotten {
        reference
            .send("pn_announce", json!({}), REQUEST_TIMEOUT)
            .await;
        wait_for_propagation_node(&receiver, &pn_hash).await;
    }

    let inbox = app.mesh.peer_inbox();
    let deadline = Instant::now() + AUTOMATIC_SYNC_TIMEOUT;
    while inbox.len() == 0 {
        assert!(
            Instant::now() < deadline,
            "the driver never fetched the held message; printed: {:?}",
            printed.0.lock()
        );
        sleep(POLL).await;
    }
    let (envelopes, dropped) = inbox.drain();
    assert_eq!(dropped, 0);
    assert_eq!(envelopes.len(), 1, "{envelopes:?}");
    let EnvelopePayload::Peer(received) = &envelopes[0].payload else {
        panic!("not a peer envelope: {:?}", envelopes[0].payload);
    };
    assert_eq!(received.message_id, "held-1");
    assert_eq!(received.content, "words for later");
    assert_eq!(received.via, PeerVia::StoreAndForward);
    assert_eq!(
        received.source_destination,
        sender.runtime.current_destination_hash()
    );
    let synced_line = format!(
        "[mesh:propagation] synced 1 message from {}: 1 delivered",
        short(&pn_hash)
    );
    wait_until("the sync line to be printed", || {
        printed.0.lock().contains(&synced_line)
    })
    .await;
    wait_for_pn_count(&mut reference, 0).await;

    driver.stop().await;
    assert!(app.mesh.stop().await.unwrap());
    sender.stop().await;
    drop(reference);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn reference_requests_hear_the_specified_replies() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    // The identity is known but its instance is not trusted: the default-closed verdict,
    // which knocks and refuses. An unknown identity would hear silence instead.
    let known_identity = TrustList::default().identity(&reference.ready.identity_hash, false);
    let (mut session, _) = session_with_instance_id();
    session.set_name("interop-node".to_string());
    let node = Node::start(
        "interop-replies",
        reference.ready.relay_port,
        session,
        &known_identity,
    )
    .await;
    reference
        .send(
            "wait_path",
            json!({
                "destination_hash": node.runtime.current_destination_hash(),
                "timeout_secs": LINK_TIMEOUT.as_secs(),
            }),
            LINK_TIMEOUT + POLL,
        )
        .await;

    let refused = reference
        .request(&node, "/status", reference.envelope(Value::Null))
        .await;
    assert_eq!(
        refused,
        json!(NO_ACCESS),
        "an untrusted identity is refused with no_access"
    );
    let gate = node.runtime.knock_gate();
    let (identity, destination) = (
        reference.ready.identity_hash.clone(),
        reference.ready.destination_hash.clone(),
    );
    wait_until("the knock to be filed", || {
        gate.cache()
            .list(SystemTime::now())
            .unwrap()
            .iter()
            .any(|knock| knock.identity_hash == identity && knock.destination_hash == destination)
    })
    .await;

    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;

    let card = reference
        .request(&node, "/status", reference.envelope(Value::Null))
        .await;
    assert_eq!(card["v"], json!(1), "the card is version 1: {card}");
    let code = card["state"]["code"]
        .as_u64()
        .unwrap_or_else(|| panic!("{card}"));
    assert!(code <= 2, "{card}");
    assert!(card["served_at_secs"].as_u64().is_some(), "{card}");
    assert_eq!(
        card["session"],
        json!("interop-node"),
        "Coyote shares the session name by default: {card}"
    );
    assert_eq!(
        keys(&card)[..2],
        ["v", "session"],
        "the session name follows `v` and the absent display name: {card}"
    );
    assert!(
        card.get("person_name").is_none(),
        "no person_name is configured, so none is sent: {card}"
    );

    let body = json!({
        "v": 1,
        "kind": "message",
        "id": "py-1",
        "content": "hello from the reference",
        "ts": unix_now(),
    });
    let received = reference
        .request(&node, "/message", reference.envelope(body))
        .await;
    assert_eq!(received, json!({ "received": true, "id": "py-1" }));
    let inbox = node.slot.peer_inbox();
    wait_until("the message to reach the inbox", || inbox.len() == 1).await;
    let (envelopes, dropped) = inbox.drain();
    assert_eq!(dropped, 0);
    let EnvelopePayload::Peer(message) = &envelopes[0].payload else {
        panic!("not a peer envelope: {:?}", envelopes[0].payload);
    };
    assert_eq!(message.kind, PeerKind::Message);
    assert_eq!(message.message_id, "py-1");
    assert_eq!(message.content, "hello from the reference");
    assert_eq!(message.source_identity, reference.ready.identity_hash);
    assert_eq!(message.source_destination, reference.ready.destination_hash);
    assert_eq!(message.via, PeerVia::Direct);

    let bogus = json!({
        "v": 1,
        "kind": "bogus",
        "id": "py-2",
        "content": "not a kind",
        "ts": unix_now(),
    });
    let invalid = reference
        .request(&node, "/message", reference.envelope(bogus))
        .await;
    assert_eq!(invalid, json!(INVALID_DATA));

    let future = reference
        .request(
            &node,
            "/status",
            json!({ "v": 2, "name_hash": reference.ready.name_hash, "body": null }),
        )
        .await;
    assert_eq!(
        future,
        json!({ "refusal": "unsupported_version", "found": 2, "min": 1, "max": 1 })
    );

    let nameless = reference
        .request(&node, "/status", json!({ "v": 1, "body": null }))
        .await;
    assert_eq!(nameless, json!(NO_ACCESS));

    // A path no handler is registered for is dropped by the library at the node, so the
    // reference's request runs out its own wait with nothing to show.
    let unknown = reference
        .request_receipt(
            &node,
            "/nope",
            reference.envelope(Value::Null),
            UNANSWERED_REQUEST_TIMEOUT,
        )
        .await;
    assert_eq!(unknown["status"], json!("failed"), "{unknown}");
    assert_eq!(unknown["response"], Value::Null, "{unknown}");

    // The dropped path left the node serving.
    let card = reference
        .request(&node, "/status", reference.envelope(Value::Null))
        .await;
    assert_eq!(
        card["v"],
        json!(1),
        "a status request after the dropped path is answered: {card}"
    );

    // The reference's farewell, a bulletin whose `fields.presence` is `leaving`, is
    // acknowledged by id and marks its row left; nothing is filed or counted, and its
    // next announce, or any other request it makes over a link, lifts the mark.
    let identity = reference.ready.identity_hash.clone();
    let messages = || {
        node.slot
            .limits()
            .window_of(&identity, Instant::now())
            .map_or(0, |window| window.messages)
    };
    let counted = messages();
    let farewell = json!({
        "v": 1,
        "kind": "bulletin",
        "id": "py-farewell",
        "content": "leaving",
        "fields": { "presence": "leaving" },
        "ts": unix_now(),
    });
    let received = reference
        .request(&node, "/message", reference.envelope(farewell))
        .await;
    assert_eq!(received, json!({ "received": true, "id": "py-farewell" }));
    let peers = node.runtime.peers();
    let reference_destination = reference.ready.destination_hash.clone();
    let left_at = || {
        peers
            .get(&reference_destination)
            .and_then(|row| row.left_at)
    };
    let marked_at = left_at().expect("the farewell marks the reference left");
    assert_eq!(node.slot.peer_inbox().len(), 0, "a farewell is not filed");
    assert_eq!(messages(), counted, "a farewell is not counted");
    wait_past_the_second_of(marked_at).await;
    reference.announce(Some("Reference")).await;
    wait_until("the announce to lift the left mark", || left_at().is_none()).await;

    node.stop().await;
    drop(reference);
}

/// The node-wide gate first (a full envoy queue), then a per-identity one (the reference
/// already has a run in flight): both answer the reference's message with the bare
/// `Throttled` code before any acknowledgement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_reference_message_the_envoy_could_not_run_hears_throttled_before_any_ack() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-throttled",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;
    node.slot
        .set_envoy(Arc::new(FullEnvoy) as Arc<dyn EnvoySink>);

    let body = json!({
        "v": 1,
        "kind": "message",
        "id": "py-throttled",
        "content": "words the envoy has no room for",
        "ts": unix_now(),
    });
    let refused = reference
        .request(&node, "/message", reference.envelope(body))
        .await;
    assert_eq!(
        refused,
        json!(THROTTLED),
        "a full envoy queue answers throttled"
    );
    assert_eq!(
        node.slot.peer_inbox().len(),
        0,
        "a throttled message never reaches the inbox"
    );
    let pending = node
        .slot
        .inbound_store()
        .unwrap()
        .list(SystemTime::now())
        .unwrap();
    assert!(
        pending.is_empty(),
        "a throttled message is not stored: {pending:?}"
    );
    let identity = reference.ready.identity_hash.clone();
    let messages = || {
        node.slot
            .limits()
            .window_of(&identity, Instant::now())
            .map_or(0, |window| window.messages)
    };
    assert_eq!(messages(), 0, "a refused message is not counted");

    let bulletin = json!({
        "v": 1,
        "kind": "bulletin",
        "id": "py-bulletin",
        "content": "a bulletin is not the envoy's",
        "ts": unix_now(),
    });
    let received = reference
        .request(&node, "/message", reference.envelope(bulletin))
        .await;
    assert_eq!(
        received,
        json!({ "received": true, "id": "py-bulletin" }),
        "a bulletin is received while the envoy queue is full"
    );
    let inbox = node.slot.peer_inbox();
    wait_until("the bulletin to reach the inbox", || inbox.len() == 1).await;
    let (envelopes, dropped) = inbox.drain();
    assert_eq!(dropped, 0);
    let EnvelopePayload::Peer(message) = &envelopes[0].payload else {
        panic!("not a peer envelope: {:?}", envelopes[0].payload);
    };
    assert_eq!(message.kind, PeerKind::Bulletin);
    assert_eq!(message.message_id, "py-bulletin");
    assert_eq!(messages(), 1, "the bulletin is counted");

    let envoy = RecordingEnvoy::new(true, false);
    node.slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
    let held = node
        .slot
        .limits()
        .try_reserve(&identity, Instant::now())
        .unwrap();
    let while_in_flight = json!({
        "v": 1,
        "kind": "message",
        "id": "py-in-flight",
        "content": "words while a run of ours is in flight",
        "ts": unix_now(),
    });
    let refused = reference
        .request(&node, "/message", reference.envelope(while_in_flight))
        .await;
    assert_eq!(
        refused,
        json!(THROTTLED),
        "a run in flight answers throttled"
    );
    assert!(
        envoy.job_ids().is_empty(),
        "the envoy never saw the throttled message"
    );
    assert_eq!(
        inbox.len(),
        0,
        "the throttled message never reached the inbox"
    );
    assert_eq!(
        messages(),
        1,
        "the message refused for the run in flight is not counted"
    );

    drop(held);
    let after = json!({
        "v": 1,
        "kind": "message",
        "id": "py-after",
        "content": "words once the run has ended",
        "ts": unix_now(),
    });
    let received = reference
        .request(&node, "/message", reference.envelope(after))
        .await;
    assert_eq!(
        received,
        json!({ "received": true, "id": "py-after" }),
        "a message once the run has ended is received"
    );
    wait_until("the envoy to take the message", || {
        envoy.job_ids() == ["py-after"]
    })
    .await;
    assert_eq!(inbox.len(), 0, "the envoy took the message, not the inbox");
    assert_eq!(messages(), 2, "the received message is counted");

    node.stop().await;
    drop(reference);
}

/// The body of the next `reply` this crate's node sends the reference, past any card
/// fetch it makes meanwhile and the envoy's own escalation `message`, which goes out
/// beside the `escalated` reply in no fixed order.
async fn next_reply_to_reference(reference: &mut Reference) -> Value {
    loop {
        let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
        if heard["path"] == json!("/message") && heard["envelope"]["body"]["kind"] == "reply" {
            return heard["envelope"]["body"].clone();
        }
    }
}

/// The reference holds a steering grant and asks a proposal: our envoy escalates it, the
/// reference hears `escalated`, the owner's model answers the filed steer, and the
/// reference hears that answer as `answered` in the same thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
#[serial]
async fn a_reference_proposal_is_escalated_and_the_model_s_answer_reaches_it_as_answered() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let _cfg = TestConfigDirGuard::new("interop-steer");
    let _source = BuiltinSourceGuard::new(Arc::new(EnvoySource::with_stub_probes()));
    let app = EnvoyModel::serving().owner_app();
    let tmp = TempDir::new("interop-steer");
    TrustList::default().write(&mesh_paths(&tmp).config_dir);
    let mut config = rnsd_config(reference.ready.relay_port);
    config.steering.enabled = true;
    let (session, _) = session_with_instance_id();
    let node = Node::join_with(
        Arc::clone(&app.mesh),
        &config,
        reference.ready.relay_port,
        session,
        Arc::new(tmp),
    )
    .await;
    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;
    node.runtime
        .trust()
        .grant_steering(&reference.ready.identity_hash, None, SystemTime::now())
        .unwrap();
    let mut ctx = owner_context!(&app);
    publish_mesh_snapshot(&ctx, TurnState::idle_now());
    let envoy = EnvoyRunner::start(Arc::clone(&app));
    envoy.attach();
    reference
        .send(
            "wait_path",
            json!({
                "destination_hash": node.runtime.current_destination_hash(),
                "timeout_secs": LINK_TIMEOUT.as_secs(),
            }),
            LINK_TIMEOUT + POLL,
        )
        .await;

    let proposal = json!({
        "v": 1,
        "kind": "ask",
        "id": "py-steer",
        "content": "may I tidy the module?",
        "ts": unix_now(),
    });
    let received = reference
        .request(&node, "/message", reference.envelope(proposal))
        .await;
    assert_eq!(received, json!({ "received": true, "id": "py-steer" }));

    let escalated = next_reply_to_reference(&mut reference).await;
    assert_eq!(escalated["kind"], json!("reply"), "{escalated}");
    assert_eq!(escalated["in_reply_to"], json!("py-steer"), "{escalated}");
    assert_eq!(escalated["disposition"], json!("escalated"), "{escalated}");
    let thread = escalated["thread"].clone();
    assert_eq!(thread, json!("py-steer"), "{escalated}");

    let handle = SteerHandle::mint(
        &reference.ready.identity_hash,
        &reference.ready.destination_hash,
        "py-steer",
    )
    .unwrap();
    wait_until("the steer to open once the reference was told", || {
        app.mesh
            .open_steers(SystemTime::now())
            .iter()
            .any(|open| open.handle == handle)
    })
    .await;
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    ctx.apply_steering(&mut input);
    ctx.commit_steer_handoffs(&input);
    let replied = handle_mesh_tool(
        &mut ctx,
        &answer::name(),
        &json!({ "steer": handle.to_string(), "answer": "yes, tidy it" }),
    )
    .await
    .unwrap();
    assert_eq!(replied["status"], json!("replied"), "{replied}");

    let answered = next_reply_to_reference(&mut reference).await;
    assert_eq!(answered["kind"], json!("reply"), "{answered}");
    assert_eq!(answered["in_reply_to"], json!("py-steer"), "{answered}");
    assert_eq!(answered["disposition"], json!("answered"), "{answered}");
    assert_eq!(answered["content"], json!("yes, tidy it"), "{answered}");
    assert_eq!(answered["thread"], thread, "{answered}");

    envoy.stop().await;
    node.stop().await;
    drop(reference);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn our_requests_are_decoded_by_the_reference() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-decoded",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;

    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: Some("hello".to_string()),
        content: "words for the reference".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };
    let sent = node
        .runtime
        .send_peer(&reference.ready.destination_hash, &message)
        .await
        .unwrap();
    assert_eq!(sent.via, PeerVia::Direct, "the message went direct");

    let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
    assert_eq!(heard["path"], json!("/message"), "{heard}");
    assert_eq!(heard["remote_identity"], json!(node.runtime.fingerprint()));
    let envelope = &heard["envelope"];
    assert_eq!(keys(envelope), ["v", "name_hash", "body"], "{heard}");
    assert_eq!(envelope["v"], json!(1));
    assert_eq!(envelope["name_hash"], json!(node.name_hash()));
    let body = &envelope["body"];
    assert_eq!(
        keys(body),
        ["v", "kind", "id", "title", "content", "ts"],
        "{heard}"
    );
    assert_eq!(body["v"], json!(1));
    assert_eq!(body["kind"], json!("message"));
    assert_eq!(body["id"], json!("m-1"));
    assert_eq!(body["title"], json!("hello"));
    assert_eq!(body["content"], json!("words for the reference"));
    assert!(
        body["ts"].as_f64().is_some_and(|ts| ts > 1_700_000_000.0),
        "{body}"
    );

    let desc = node
        .runtime
        .resolve_destination(&reference.ready.destination_hash)
        .await
        .expect("the reference's announce gives the node a description");
    let card = node
        .runtime
        .request_status(crate::mesh::message::Route::unasked(desc))
        .await
        .unwrap();
    assert_eq!(card.state.code, 1);
    assert!(card.served_at_secs > 1_700_000_000);
    assert_eq!(
        (card.session.as_deref(), card.person_name.as_deref()),
        (Some("reference-session"), Some("Reference Person")),
        "the reference's names are read cleaned"
    );
    let people = node.runtime.trust().people(&[]);
    assert_eq!(
        people
            .person(&reference.ready.identity_hash)
            .map(|alias| alias.text.as_str()),
        Some("Reference Person"),
        "a trusted card's person_name is kept as the identity's advertised name"
    );
    assert_eq!(
        people
            .session(
                &reference.ready.identity_hash,
                &reference.ready.destination_hash
            )
            .map(|alias| alias.text.as_str()),
        Some("reference-session"),
        "a trusted card's session is kept as the destination's advertised name"
    );
    let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
    assert_eq!(heard["path"], json!("/status"), "{heard}");
    assert_eq!(heard["envelope"]["name_hash"], json!(node.name_hash()));
    assert_eq!(heard["envelope"]["body"], Value::Null, "{heard}");

    // Leaving says goodbye to the trusted reference over the link: a bulletin whose
    // `fields.presence` is `leaving` and whose words are fixed.
    let node_identity = node.runtime.fingerprint().to_string();
    let stopping = Instant::now();
    node.stop().await;
    let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
    assert_eq!(heard["path"], json!("/message"), "{heard}");
    assert_eq!(heard["remote_identity"], json!(node_identity));
    let body = &heard["envelope"]["body"];
    let mut body_keys = keys(body);
    body_keys.sort_unstable();
    assert_eq!(
        body_keys,
        ["content", "fields", "id", "kind", "ts", "v"],
        "{heard}"
    );
    assert!(
        body["ts"].as_f64().is_some_and(|ts| ts > 1_700_000_000.0),
        "{body}"
    );
    assert_eq!(body["v"], json!(1), "{heard}");
    assert_eq!(body["kind"], json!("bulletin"), "{heard}");
    assert_eq!(body["content"], json!("leaving"), "{heard}");
    assert_eq!(body["fields"], json!({ "presence": "leaving" }), "{heard}");
    assert!(
        stopping.elapsed() < REQUEST_TIMEOUT,
        "the farewell never holds the leave up: {:?}",
        stopping.elapsed()
    );
    drop(reference);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn our_link_request_meets_the_link_cost_the_reference_enforces() {
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-link-stamp",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;

    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-stamped".to_string(),
        in_reply_to: None,
        title: None,
        content: "over a stamped link".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };
    let sent = node
        .runtime
        .send_peer(&reference.ready.destination_hash, &message)
        .await
        .unwrap();
    assert_eq!(sent.via, PeerVia::Direct, "the message went direct");
    let heard = reference.next_event("request", REQUEST_TIMEOUT).await;
    assert_eq!(heard["path"], json!("/message"), "{heard}");
    assert_eq!(
        heard["envelope"]["body"]["id"],
        json!("m-stamped"),
        "{heard}"
    );

    let accepted = reference
        .send("accepted_links", json!({}), REQUEST_TIMEOUT)
        .await;
    assert_eq!(accepted["enforced"], json!(true), "{accepted}");
    let link_cost = accepted["link_cost"].as_f64().unwrap();
    let links = accepted["links"].as_array().unwrap();
    assert!(
        !links.is_empty(),
        "the reference accepted no link: {accepted}"
    );
    for link in links {
        let stamp_cost = link["stamp_cost"]
            .as_f64()
            .unwrap_or_else(|| panic!("an accepted link has no stamp cost: {accepted}"));
        assert!(
            stamp_cost >= link_cost,
            "a link stamp worth {stamp_cost} is below the link cost {link_cost}: {accepted}"
        );
    }

    node.stop().await;
    drop(reference);
}

/// A file of `MAX_EFFICIENT_SIZE` plus 512 KiB spans two Resource segments. The reference
/// fetches it from this node over `/fetch` and hands back what Python RNS reassembled, so
/// the bytes are compared across implementations and not between two copies of this crate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_reference_fetch_of_a_file_above_one_segment_arrives_whole() {
    const MULTI_SEGMENT_FETCH_TIMEOUT: Duration = Duration::from_secs(90);
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-fetch-big",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;
    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;
    reference
        .send(
            "wait_path",
            json!({
                "destination_hash": node.runtime.current_destination_hash(),
                "timeout_secs": LINK_TIMEOUT.as_secs(),
            }),
            LINK_TIMEOUT + POLL,
        )
        .await;

    let shares = mesh_config_dir(&mesh_paths(&node.tmp).config_dir).join("shares.yaml");
    std::fs::create_dir_all(shares.parent().unwrap()).unwrap();
    std::fs::write(shares, "version: 1\nallow:\n- pattern: 'docs/**'\n").unwrap();
    let workspace = TempDir::new("interop-fetch-big-root");
    std::fs::create_dir_all(workspace.path.join("docs")).unwrap();
    let mut bytes = vec![0u8; crate::mesh::test_support::MULTI_SEGMENT_BYTES];
    RngCore::fill_bytes(&mut OsRng, &mut bytes);
    std::fs::write(workspace.path.join("docs").join("big.bin"), &bytes).unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = workspace.path.clone();
    node.slot.publish(snapshot);

    let reply = reference
        .request_within(
            &node,
            FETCH_PATH,
            reference.envelope(json!({ "v": 1, "path": "docs/big.bin", "if_sha256": null })),
            MULTI_SEGMENT_FETCH_TIMEOUT,
        )
        .await;
    assert_eq!(reply["status"], json!("ok"), "{}", short_reply(&reply));
    assert_eq!(reply["size"], json!(bytes.len()), "{}", short_reply(&reply));
    let received = decode_hex(reply["bytes"].as_str().expect("bytes travel as hex"))
        .expect("the reference renders bytes as hex");
    assert_eq!(received.len(), bytes.len());
    assert!(received == bytes, "the fetched bytes differ from the file");
    assert_eq!(
        reply["sha256"],
        json!(hex_lower(&Sha256::digest(&bytes))),
        "{}",
        short_reply(&reply)
    );

    node.stop().await;
    drop(reference);
}

/// `reply` with its `bytes` field cut to its length, so an assertion message does not
/// print megabytes of hex.
fn short_reply(reply: &Value) -> String {
    let mut shown = reply.clone();
    if let Some(hex) = shown["bytes"].as_str() {
        shown["bytes"] = json!(format!("<{} hex chars>", hex.len()));
    }
    shown.to_string()
}

const WORKER_UP_LINE: &str = "Worker up at session address ";
/// The profile the worker offers: boxed, collecting what its run leaves under `out/`.
const WORKER_PROFILE: &str = "open";
/// A worker start, which grinds the announce stamp of the node it starts.
const WORKER_START_TIMEOUT: Duration = Duration::from_secs(90);
/// A task's whole round on the worker: its box built from the dev kit, the runs daemon
/// started, the run, its outputs published and the reply sent.
const TASK_ANSWER_TIMEOUT: Duration = Duration::from_secs(900);
/// How long the reference keeps listening after the terminal reply: many times the
/// worker's one-second scheduler tick, which is also when it sends any reply it owes.
const TERMINAL_REPLY_SETTLE: Duration = Duration::from_secs(12);
/// How long a stopped worker and its runs daemon may take to exit.
const WORKER_EXIT_GRACE: Duration = Duration::from_secs(60);

/// The `coyote` binary cargo builds into the profile dir whose `deps/` holds this test
/// binary, which cargo names after that binary plus `-<hash>`. Only an integration test
/// is told where it is, so a run that builds no integration test (`cargo test --bin
/// coyote`) may find none here, or a stale one.
fn built_coyote() -> PathBuf {
    let exe = env::current_exe().unwrap();
    let name = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.rsplit_once('-'))
        .map(|(name, _hash)| format!("{name}{}", env::consts::EXE_SUFFIX))
        .unwrap_or_else(|| panic!("{} is not named <binary>-<hash>", exe.display()));
    // The classic layout keeps test exes in `<target>/<profile>/deps/`. A separate
    // cargo build dir puts them elsewhere, while the binary stays under the target dir.
    let beside_deps = exe
        .parent()
        .and_then(Path::parent)
        .map(|profile_dir| profile_dir.join(&name))
        .filter(|binary| binary.is_file());
    let binary = beside_deps.unwrap_or_else(|| {
        let target_dir = env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
        exe.ancestors()
            .filter_map(|dir| dir.file_name())
            .map(|profile| target_dir.join(profile).join(&name))
            .find(|binary| binary.is_file())
            .unwrap_or_else(|| {
                let profile = if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                };
                target_dir.join(profile).join(&name)
            })
    });
    assert!(
        binary.is_file(),
        "{} is missing; build it with `cargo build --bin coyote`",
        binary.display()
    );
    binary
}

/// A real `coyote --worker` joined to the reference's relay port, granting work to one
/// requester identity. The worker prepares each session's real box, then its runs go to
/// a stand-in child (`COYOTE_RUNS_CHILD_EXE`) in place of the launch stage, which copies
/// `artifact` to `out/` in the run's session dir and leaves an `answered` outcome.
struct WorkerProcess {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
    tmp: TempDir,
    runs_daemon_stopped: bool,
}

impl WorkerProcess {
    fn spawn(
        sbx: &SbxEnv,
        relay_port: u16,
        requester_identity: &str,
        artifact: &[u8],
        answer: &str,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new("interop-worker");
        let config = tmp.path.join("config");
        for dir in [
            &config,
            &tmp.path.join("home"),
            &tmp.path.join("rnsd-config"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let vault_pass = config.join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        stub_stock_kits(&config);
        fs::write(
            config.join("config.yaml"),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{vault}'\n\
                 function_calling_support: true\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: unused\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n\
                 mesh:\n\
                 \x20 announce: true\n\
                 \x20 rnsd: {{port: {relay_port}}}\n\
                 \x20 worker: {{enabled: true, profiles: [{{name: {WORKER_PROFILE}, macro: [hi], outputs: ['out/**']}}]}}\n",
                vault = vault_pass.display(),
            ),
        )
        .unwrap();
        TrustList::default()
            .identity(requester_identity, true)
            .write(&config);
        let trust = mesh_config_dir(&config).join("trust.yaml");
        let mut text = fs::read_to_string(&trust).unwrap();
        text.push_str(&format!(
            "delegations:\n  {requester_identity}:\n  - kind: work\n    profiles: all\n    granted_at: 2025-01-01T00:00:00Z\n"
        ));
        fs::write(&trust, text).unwrap();

        fs::write(tmp.path.join("artifact.bin"), artifact).unwrap();
        let outcome = RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: answer.to_string(),
            usage: RunUsage::default(),
            interaction_question: None,
        };
        fs::write(tmp.path.join("outcome.json"), outcome.to_json().unwrap()).unwrap();
        // The run starts in its session dir with the plan on stdin and the task id after
        // `--worker-task`; the worker reads the outcome back from the run state dir there.
        let script = tmp.path.join("child.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 cat > /dev/null\n\
                 while [ $# -gt 0 ]; do\n\
                 \x20 if [ \"$1\" = --worker-task ]; then task=$2; fi\n\
                 \x20 shift\n\
                 done\n\
                 mkdir -p out \"{RUN_STATE_DIR}/$task\"\n\
                 cp '{artifact}' out/tally.bin\n\
                 cp '{outcome}' \"{RUN_STATE_DIR}/$task/outcome.json\"\n",
                artifact = tmp.path.join("artifact.bin").display(),
                outcome = tmp.path.join("outcome.json").display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut command = Command::new(built_coyote());
        for (key, _) in env::vars_os() {
            if key.to_string_lossy().starts_with("COYOTE_") {
                command.env_remove(key);
            }
        }
        sbx.apply(&mut command);
        let mut child = command
            .arg("--worker")
            .env("COYOTE_CONFIG_DIR", &config)
            .env("COYOTE_CACHE_DIR", tmp.path.join("cache"))
            .env("HOME", tmp.path.join("home"))
            .env("XDG_CACHE_HOME", tmp.path.join("xdg-cache"))
            // A debug build reads rnsd's stats from here instead of the host's rnsd.
            .env("COYOTE_TEST_RNSD_CONFIG_DIR", tmp.path.join("rnsd-config"))
            .env("COYOTE_RUNS_CHILD_EXE", &script)
            .env("NO_COLOR", "1")
            .env_remove("IS_SANDBOX")
            .current_dir(tmp.path.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|err| panic!("failed to spawn coyote --worker: {err}"));
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            seen: Vec::new(),
            tmp,
            runs_daemon_stopped: false,
        }
    }

    fn line_starting(&mut self, prefix: &str) -> String {
        let deadline = Instant::now() + WORKER_START_TIMEOUT;
        loop {
            if let Some(line) = self.seen.iter().find(|line| line.starts_with(prefix)) {
                return line.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => panic!(
                    "the worker printed no line starting {prefix:?}: {:#?}",
                    self.seen
                ),
            }
        }
    }

    /// The destination and identity hashes the worker's up line names.
    fn hashes(&mut self) -> (String, String) {
        let line = self.line_starting(WORKER_UP_LINE);
        let rest = &line[WORKER_UP_LINE.len()..];
        let identity = rest
            .split("(user ID ")
            .nth(1)
            .and_then(|tail| tail.get(..32))
            .unwrap_or_else(|| panic!("no identity in {line:?}"));
        (rest[..32].to_string(), identity.to_string())
    }

    /// The instance id of the worker's node, the only one its cache dir's instance
    /// registry runs. A worker fires no hooks, so the registry is where it shows.
    fn instance_id(&self) -> String {
        let cache = self.tmp.path.join("cache");
        let deadline = Instant::now() + WORKER_START_TIMEOUT;
        loop {
            let sessions = instances::sessions_by_instance(&cache);
            let running: Vec<&String> = sessions
                .iter()
                .filter(|(_, session)| matches!(session, InstanceSession::Running(_)))
                .map(|(instance_id, _)| instance_id)
                .collect();
            if let [instance_id] = running.as_slice() {
                return (*instance_id).clone();
            }
            assert!(
                Instant::now() < deadline,
                "the worker's instance registry under {} runs no one node: {sessions:?}",
                cache.display()
            );
            thread::sleep(POLL);
        }
    }

    /// SIGTERM, then the exit status; a worker still running `WORKER_EXIT_GRACE` later
    /// is killed. The runs daemon it started is stopped too.
    fn terminate(&mut self) -> ExitStatus {
        signal(self.child.id(), "-TERM");
        let deadline = Instant::now() + WORKER_EXIT_GRACE;
        let status = loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break self.child.wait().unwrap();
            }
            thread::sleep(POLL);
        };
        self.stop_runs_daemon();
        status
    }

    /// Stops the runs daemon at most once, so a later call cannot signal a pid the
    /// system has since handed to another process.
    fn stop_runs_daemon(&mut self) {
        if self.runs_daemon_stopped {
            return;
        }
        let info = self.tmp.path.join("cache").join("runs").join("daemon.json");
        let Some(pid) = fs::read_to_string(info)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|info| info["pid"].as_u64())
            .and_then(|pid| u32::try_from(pid).ok())
        else {
            return;
        };
        self.runs_daemon_stopped = true;
        signal(pid, "-TERM");
        let deadline = Instant::now() + WORKER_EXIT_GRACE;
        while signal(pid, "-0") && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        if signal(pid, "-0") {
            signal(pid, "-KILL");
        }
    }

    /// Prints the worker's stderr and the text files under its runs dir.
    fn print_for_failure(&mut self) {
        let left = Instant::now() + Duration::from_secs(5);
        while let Ok(line) = self
            .lines
            .recv_timeout(left.saturating_duration_since(Instant::now()))
        {
            self.seen.push(line);
        }
        eprintln!("=== worker stderr\n{}", self.seen.join("\n"));
        let mut pending = vec![self.tmp.path.join("cache").join("runs")];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
                if path.is_dir() {
                    pending.push(path);
                } else if path.is_file()
                    && let Ok(text) = fs::read_to_string(&path)
                {
                    eprintln!("=== {}\n{text}", path.display());
                }
            }
        }
    }
}

/// Kills a worker a failed assertion left running, and its runs daemon, before the dir
/// they write to goes. A root that outlives its removal fails the test, unless the test
/// is already failing, in which case the worker's stderr and its runs tree are printed
/// first, since a timeout on the reference's side says nothing about the run.
impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.stop_runs_daemon();
        if thread::panicking() {
            self.print_for_failure();
        }
        let deadline = Instant::now() + WORKER_EXIT_GRACE;
        loop {
            let _ = fs::remove_dir_all(&self.tmp.path);
            thread::sleep(POLL);
            if !self.tmp.path.exists() || Instant::now() >= deadline {
                break;
            }
        }
        if self.tmp.path.exists() {
            let message = format!("the worker left {} behind", self.tmp.path.display());
            if thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

/// Whether `kill <flag> <pid>` succeeded.
fn signal(pid: u32, flag: &str) -> bool {
    Command::new("kill")
        .arg(flag)
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The body of `heard`, a `/message` request the reference took from the worker, once
/// it reads as a SCOPE peer body: the Envelope's three keys, version 1, a known kind,
/// and a disposition only on a reply.
fn peer_body<'a>(heard: &'a Value, worker_identity: &str) -> &'a Value {
    assert_eq!(heard["remote_identity"], json!(worker_identity), "{heard}");
    let envelope = &heard["envelope"];
    assert_eq!(keys(envelope), ["v", "name_hash", "body"], "{heard}");
    assert_eq!(envelope["v"], json!(1), "{heard}");
    let body = &envelope["body"];
    assert_eq!(body["v"], json!(1), "{heard}");
    assert!(body["id"].is_string(), "{heard}");
    assert!(body["ts"].is_number(), "{heard}");
    let kind = body["kind"].as_str().unwrap_or_else(|| panic!("{heard}"));
    assert!(
        ["message", "ask", "reply", "bulletin"].contains(&kind),
        "{heard}"
    );
    assert_eq!(
        body.get("disposition").is_some(),
        kind == "reply",
        "{heard}"
    );
    body
}

/// The worker is a separate `coyote --worker` process with a work grant for the
/// reference's identity, so every frame the reference hears crossed the wire between
/// the two implementations. Its run leaves one file past the inline cap, so the
/// artifact goes as a reference part the reference then fetches under its grant. The
/// worker's profile is boxed, so the test also skips without sbx and a dev kit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn a_reference_task_to_a_worker_is_accepted_then_answered_once_with_a_fetchable_artifact() {
    const TASK_ID: &str = "py-task-1";
    const ANSWER: &str = "The zebra ledger is tallied by quarter.";
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let Some(sbx) = SbxEnv::detect("interop-worker") else {
        return;
    };
    let mut artifact = vec![0u8; usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap() + 4096];
    RngCore::fill_bytes(&mut OsRng, &mut artifact);
    let mut worker = WorkerProcess::spawn(
        &sbx,
        reference.ready.relay_port,
        &reference.ready.identity_hash,
        &artifact,
        ANSWER,
    );
    let (destination, worker_identity) = worker.hashes();
    let instance_id = worker.instance_id();
    reference.announce(Some("Reference")).await;
    reference
        .send(
            "wait_path",
            json!({ "destination_hash": destination, "timeout_secs": LINK_TIMEOUT.as_secs() }),
            LINK_TIMEOUT + POLL,
        )
        .await;

    let task = json!({
        "v": 1,
        "kind": "task",
        "id": TASK_ID,
        "content": "tally the zebra ledger by quarter",
        "ts": unix_now(),
        "fields": { "work": { "profile": WORKER_PROFILE } },
    });
    let ack = reference
        .request_to(
            &destination,
            &instance_id,
            MESSAGE_PATH,
            reference.envelope(task),
            REQUEST_TIMEOUT,
        )
        .await;
    assert_eq!(ack["status"], json!("ready"), "{ack}");
    assert_eq!(ack["response"], json!({ "received": true, "id": TASK_ID }));

    let mut heard = Vec::new();
    loop {
        let event = reference.next_event("request", TASK_ANSWER_TIMEOUT).await;
        if event["path"] != json!(MESSAGE_PATH) {
            continue;
        }
        let body = &event["envelope"]["body"];
        let answered = body["kind"] == json!("reply") && body["disposition"] == json!("answered");
        heard.push(event);
        if answered {
            break;
        }
    }
    heard.extend(
        reference
            .events_within(TERMINAL_REPLY_SETTLE)
            .await
            .into_iter()
            .filter(|event| {
                event["event"] == json!("request") && event["path"] == json!(MESSAGE_PATH)
            }),
    );

    let about_task: Vec<&Value> = heard
        .iter()
        .map(|event| peer_body(event, &worker_identity))
        .filter(|body| body["in_reply_to"] == json!(TASK_ID))
        .collect();
    for body in &about_task {
        assert_eq!(body["thread"], json!(TASK_ID), "{body}");
        if let Some(work) = body["fields"].get("work") {
            for key in keys(work) {
                assert!(
                    ["session", "queue_position", "percent", "failure"].contains(&key),
                    "{body}"
                );
            }
        }
    }
    let replies: Vec<&Value> = about_task
        .iter()
        .copied()
        .filter(|body| body["kind"] == json!("reply"))
        .collect();
    let dispositions: Vec<&Value> = replies.iter().map(|body| &body["disposition"]).collect();
    assert_eq!(
        dispositions,
        [&json!("accepted"), &json!("answered")],
        "one accepted, then exactly one terminal reply: {heard:#?}"
    );
    let accepted_work = &replies[0]["fields"]["work"];
    assert!(
        [json!("fresh"), json!("resumed")].contains(&accepted_work["session"]),
        "{}",
        replies[0]
    );
    assert!(
        accepted_work
            .get("queue_position")
            .is_none_or(Value::is_u64),
        "{}",
        replies[0]
    );

    let answered = replies[1];
    assert!(
        answered["content"]
            .as_str()
            .is_some_and(|content| content.contains(ANSWER)),
        "the answer stands in the content without the artifact: {answered}"
    );
    let parts = answered["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("{answered}"));
    let [part] = parts.as_slice() else {
        panic!("not one part: {answered}");
    };
    assert_eq!(part["type"], json!("file"), "{answered}");
    assert!(part.get("bytes").is_none(), "{answered}");
    assert_eq!(part["size"], json!(artifact.len()), "{answered}");
    let sha256 = hex_lower(&Sha256::digest(&artifact));
    assert_eq!(part["sha256"], json!(sha256), "{answered}");
    let path = part["ref"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("a file past the inline cap goes by reference: {answered}"));

    let fetched = reference
        .request_to(
            &destination,
            &instance_id,
            FETCH_PATH,
            reference.envelope(json!({ "v": 1, "path": path, "if_sha256": null })),
            REQUEST_TIMEOUT,
        )
        .await;
    assert_eq!(
        fetched["status"],
        json!("ready"),
        "{}",
        short_reply(&fetched)
    );
    let reply = &fetched["response"];
    assert_eq!(
        reply["status"],
        json!("ok"),
        "fetching {path} named by {answered}: {}\n{:#?}",
        short_reply(reply),
        worker.seen
    );
    let bytes = decode_hex(reply["bytes"].as_str().expect("bytes travel as hex"))
        .expect("the reference renders bytes as hex");
    assert_eq!(hex_lower(&Sha256::digest(&bytes)), sha256);

    let status = worker.terminate();
    assert!(status.success(), "{status}: {:#?}", worker.seen);
    drop(reference);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_propagation_node_demanding_a_raised_stamp_cost_still_takes_our_message() {
    const COST: u32 = 18;
    let Some(mut reference) = Reference::spawn().await else {
        return;
    };
    let (session, _) = session_with_instance_id();
    let node = Node::start(
        "interop-propagation",
        reference.ready.relay_port,
        session,
        &TrustList::default(),
    )
    .await;

    reference.announce(Some("Reference")).await;
    node.trust_reference(&reference).await;

    let pn = reference.start_propagation_node(COST).await;
    assert_eq!(
        pn["stamp_cost"],
        json!(COST),
        "the propagation node announces the raised stamp cost: {pn}"
    );
    let pn_hash = pn["destination_hash"].as_str().unwrap().to_string();
    let nodes = node.runtime.propagation_nodes();
    wait_until("the propagation node to be filed", || {
        nodes.snapshot().iter().any(|record| {
            record.node.destination.address_hash.to_hex_string() == pn_hash
                && record.node.stamp_cost == COST
                && record.node.propagation_enabled
        })
    })
    .await;

    reference
        .send("silence", json!({ "path": "/message" }), REQUEST_TIMEOUT)
        .await;

    let message = OutboundPeer {
        kind: PeerKind::Message,
        id: "m-2".to_string(),
        in_reply_to: None,
        title: Some("held".to_string()),
        content: "words for later".to_string(),
        fields: None,
        parts: Vec::new(),
        thread: None,
        disposition: None,
        retry_after: None,
    };
    let sent = tokio::time::timeout(
        STORE_AND_FORWARD_TIMEOUT,
        node.runtime
            .send_peer(&reference.ready.destination_hash, &message),
    )
    .await
    .expect("the send falls back before the suite's ceiling")
    .unwrap();
    assert_eq!(
        sent.via,
        PeerVia::StoreAndForward,
        "the message went store-and-forward"
    );

    wait_for_pn_count(&mut reference, 1).await;
    let stored = reference
        .send("pn_messages", json!({}), REQUEST_TIMEOUT)
        .await;
    let messages = stored["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{stored}");
    let held = &messages[0];
    assert_eq!(held["content"], json!("words for later"), "{held}");
    assert_eq!(held["title"], json!("held"), "{held}");
    // LXMF 1.3.2 values a stamp with RNS 1.6.2's fractional `stamp_value`
    // (LXMF/LXStamper.py:50, RNS/Stamps.py:181), not a whole number of bits.
    assert!(
        held["stamp_value"]
            .as_f64()
            .is_some_and(|value| value >= f64::from(COST)),
        "{held}"
    );
    assert_eq!(
        held["fields"][FIELD_CUSTOM_TYPE],
        json!(PEER_MESSAGE_TYPE),
        "{held}"
    );
    let custom = &held["fields"][FIELD_CUSTOM_DATA];
    assert_eq!(custom["kind"], json!("message"), "{held}");
    assert_eq!(custom["id"], json!("m-2"), "{held}");
    assert_eq!(custom["name_hash"], json!(node.name_hash()), "{held}");
    assert!(
        is_hex_of_len(held["destination_hash"].as_str().unwrap(), 32),
        "{held}"
    );

    node.stop().await;
    drop(reference);
}

/// What a `local` row's `Disconnected` carries once rnsd drops the socket. `node.rs`
/// renders it from the client's `PeerClosed` reason; a drift there fails this suite
/// rather than passing it quietly.
const RNSD_DROP_REASON: &str = "the mesh service closed the connection";
/// The other reason a dying rnsd leaves: it shuts each client socket down and closes it
/// (RNS/Interfaces/LocalInterface.py:300-317), and a close with bytes it has not read
/// yet resets the connection instead.
const RNSD_RESET_REASON: &str = "the connection was reset";
/// How long after SIGTERM both `local` rows must read lost: the client sees the socket
/// close as soon as rnsd detaches its interfaces.
const RNSD_LOST_DEADLINE: Duration = Duration::from_secs(3);
/// How long after the respawn both `local` rows must read connected: two reconnect waits
/// of the client's two-second cadence, with slack for rnsd to listen again.
const RNSD_RECONNECTED_DEADLINE: Duration = Duration::from_secs(7);

/// Waits until the interface at `index` reads `state` or `deadline` passes.
async fn wait_for_state(
    runtime: &MeshRuntime,
    index: usize,
    what: &str,
    deadline: Instant,
    state: impl Fn(&InterfaceState) -> bool,
) {
    while !state(&runtime.interface_states()[index].state) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; states {:?}",
            runtime
                .interface_states()
                .into_iter()
                .map(|status| (status.label, status.state))
                .collect::<Vec<_>>()
        );
        sleep(POLL).await;
    }
}

/// Two nodes attached to one rnsd as `local` clients reach each other through it, both
/// rows follow it down when it is killed and back when it is restarted on the same
/// endpoint, and a knock lands again after the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn two_local_clients_of_one_rnsd_knock_through_it_and_follow_it_down_and_back() {
    let Some(mut rnsd) = Rnsd::spawn("interop-rnsd").await else {
        return;
    };
    let a = Node::start_local(
        "interop-rnsd-a",
        rnsd.entry(),
        Session::default(),
        &TrustList::default(),
    )
    .await;
    // B knows A's identity without trusting its instance, so A's knock is answered
    // `NoAccess` (landed) rather than met with the silence a stranger hears.
    let b = Node::start_local(
        "interop-rnsd-b",
        rnsd.entry(),
        Session::default(),
        &TrustList::default().identity(a.runtime.fingerprint(), false),
    )
    .await;
    for node in [&a, &b] {
        assert_eq!(
            node.runtime.interface_states()[0].state,
            InterfaceState::Connected
        );
    }

    let b_hash = b.runtime.current_destination_hash();
    let peers = a.runtime.peers();
    wait_until("A to file B's announce relayed by rnsd", || {
        peers.get(&b_hash).is_some()
    })
    .await;
    let b_desc = a.runtime.resolve_destination(&b_hash).await.unwrap();
    let outcome = a
        .runtime
        .knock(
            crate::mesh::message::Route::unasked(b_desc),
            &KnockIntro::new("hi from A").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        KnockOutcome {
            via: KnockVia::Direct,
            fallback: None,
        }
    );
    let gate = b.runtime.knock_gate();
    wait_until("B to file A's knock", || {
        gate.cache().list(SystemTime::now()).unwrap().len() == 1
    })
    .await;
    let filed = gate.cache().list(SystemTime::now()).unwrap();
    assert_eq!(filed[0].identity_hash, a.runtime.fingerprint());
    assert_eq!(
        filed[0].destination_hash,
        a.runtime.current_destination_hash()
    );
    assert_eq!(filed[0].intro.as_deref(), Some("hi from A"));

    let killed = Instant::now();
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
    let lost = |state: &InterfaceState| {
        matches!(state, InterfaceState::Disconnected { reason }
            if reason == RNSD_DROP_REASON || reason == RNSD_RESET_REASON)
    };
    for (node, what) in [
        (&a, "A's local row to read lost"),
        (&b, "B's local row to read lost"),
    ] {
        wait_for_state(&node.runtime, 0, what, killed + RNSD_LOST_DEADLINE, lost).await;
        let state = node.runtime.interface_states()[0].state.to_string();
        assert!(
            state == "lost, retrying: the mesh service closed the connection"
                || state == "lost, retrying: the connection was reset",
            "{state}"
        );
    }
    eprintln!(
        "both local rows read lost {:?} after SIGTERM",
        killed.elapsed()
    );

    // Sampled only now: rnsd goes on accepting while its exit handler runs, so a client's
    // first redial can land on the dying daemon and its re-announce reach A through it.
    // With the old rnsd reaped and both rows lost, anything A hears next came through
    // the new one.
    let b_heard_before = peers.get(&b_hash).unwrap().last_seen;
    let respawned = Instant::now();
    rnsd.respawn().await;
    for (node, what) in [
        (&a, "A's local row to read connected again"),
        (&b, "B's local row to read connected again"),
    ] {
        wait_for_state(
            &node.runtime,
            0,
            what,
            respawned + RNSD_RECONNECTED_DEADLINE,
            |state| *state == InterfaceState::Connected,
        )
        .await;
    }
    eprintln!(
        "both local rows read connected {:?} after the respawn",
        respawned.elapsed()
    );

    // Each client re-announces over its restored socket; A's path to B is good again
    // once B's re-announce has come through the new rnsd.
    wait_until(
        "A to hear B's re-announce through the restarted rnsd",
        || {
            peers
                .get(&b_hash)
                .is_some_and(|peer| peer.last_seen > b_heard_before)
        },
    )
    .await;
    let again = a
        .runtime
        .knock(
            crate::mesh::message::Route::unasked(b_desc),
            &KnockIntro::new("hi again from A").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        again,
        KnockOutcome {
            via: KnockVia::Direct,
            fallback: None,
        }
    );
    wait_until("B to file A's second knock", || {
        gate.cache()
            .list(SystemTime::now())
            .unwrap()
            .iter()
            .any(|knock| knock.intro.as_deref() == Some("hi again from A"))
    })
    .await;

    a.stop().await;
    b.stop().await;
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// A `local` client of rnsd that lost its own path to a peer rnsd still holds one to lists
/// the peer reachable from rnsd's path table, with its last sighting where it was:
/// `mesh__peers`, then `mesh__peers` with a status card, then `.mesh people list` without
/// `no route`. A listing does not ask for a path, so the one loss lasts all three.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial] // the REPL capture `.mesh people list` prints into is process-wide
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn a_listing_reads_a_lost_path_reachable_while_rnsd_still_holds_it() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Listing {
        PeersTool,
        PeersToolWithStatus,
        PeopleList,
    }

    let Some(mut rnsd) = Rnsd::spawn("interop-rnsd-held-paths").await else {
        return;
    };
    let _capture = crate::repl::mesh::capture::install();
    let app = Arc::new(AppState::test_default());
    let a = Node::start_reading_rnsd(
        Arc::clone(&app.mesh),
        &rnsd,
        Arc::new(TempDir::new("interop-rnsd-held-paths-a")),
    )
    .await;
    // B announces after A attached, so A files B; B trusts A's identity outright, as A's
    // start announce went out before B was there to hear it.
    let b = Node::start_local(
        "interop-rnsd-held-paths-b",
        rnsd.entry(),
        Session::default(),
        &TrustList::default().identity(a.runtime.fingerprint(), true),
    )
    .await;
    let b_hash = b.runtime.current_destination_hash();
    trust_peer(&a, &b_hash).await;
    assert!(a.runtime.path_known(&b_hash).await);
    let peers = a.runtime.peers();
    await_settled_sighting(&a, &b_hash).await;
    let heard = peers.get(&b_hash).unwrap().last_seen;
    assert!(crate::mesh::test_support::expire_path(&a.runtime, &b_hash).await);

    for listing in [
        Listing::PeersTool,
        Listing::PeersToolWithStatus,
        Listing::PeopleList,
    ] {
        match listing {
            Listing::PeopleList => {
                let out = crate::repl::mesh::capture::run_line(&app, "people list").await;
                let row = out
                    .lines()
                    .find(|line| line.contains(&format!(" / {}", short(&b_hash))))
                    .unwrap_or_else(|| panic!("no row for B: {out}"));
                assert!(!row.contains("no route"), "{out}");
            }
            Listing::PeersTool | Listing::PeersToolWithStatus => {
                let with_status = listing == Listing::PeersToolWithStatus;
                let listed = peers_tool(&app, &json!({ "with_status": with_status })).await;
                let row = peer_row(&listed, &b_hash);
                assert_eq!(row["reachable"], true, "{listing:?}: {row}");
                if with_status {
                    assert!(row.get("status").is_some(), "{listing:?}: {row}");
                }
            }
        }
        assert_eq!(
            peers.get(&b_hash).unwrap().last_seen,
            heard,
            "{listing:?}: a listing is not a sighting"
        );
    }

    a.stop().await;
    b.stop().await;
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// How soon after the second of two sessions of one user begins to start a third client
/// of the same rnsd must have filed both of their announces: the session's own start,
/// which may spend up to `ANNOUNCE_STAMP_GRACE` grinding the announce's stamp and sending
/// it, plus 5 s to file it. The stamp grind runs long in a debug build while the rest of
/// the suite grinds too. A shared-instance client used to hold the second of two local
/// announces sent less than about 0.6 s apart for 360 s, far past this bound.
const SECOND_SESSION_FILED_WITHIN: Duration =
    Duration::from_secs(ANNOUNCE_STAMP_GRACE.as_secs() + 5);

/// Two sessions of one user, A1 and A2, and a third user B, all joined with one config.
/// The sessions share a dir, so they load one identity and one transport identity,
/// while each has an instance and a destination of its own. Every node keeps the
/// transport's announce ingress control on, as a node runs outside tests.
struct OneUserTwoSessions {
    b: Node,
    a1: Node,
    a2: Node,
    a1_fires: Arc<RecordingHookSink>,
    a2_fires: Arc<RecordingHookSink>,
    /// When A2 began to start: with A1 when they start together, else once B had filed
    /// A1.
    a2_starting: Instant,
}

/// When the second of A's sessions starts.
#[derive(Clone, Copy)]
enum SecondSession {
    /// With the first, so their start announces go out close together.
    Together,
    /// Once B has filed the first's announce, so the network already holds a path to
    /// the first session when the second, on the same identity, joins.
    OnceTheFirstIsHeard,
}

impl OneUserTwoSessions {
    /// B starts first, then A1 and A2 as `second` says. Both know B's identity without
    /// trusting it, so B's knock is answered `NoAccess` (landed) rather than met with the
    /// silence a stranger hears.
    async fn start(tag: &str, config: &MeshConfig, second: SecondSession) -> Self {
        let join = |tmp: Arc<TempDir>| {
            let slot = Arc::new(MeshSlot::default());
            let session = Session::default();
            async move { Node::join_limiting_ingress(slot, config, 0, session, tmp).await }
        };
        let b_dir = TempDir::new(&format!("{tag}-b"));
        TrustList::default().write(&mesh_paths(&b_dir).config_dir);
        let b = join(Arc::new(b_dir)).await;
        let a_dir = TempDir::new(&format!("{tag}-a"));
        TrustList::default()
            .identity(b.runtime.fingerprint(), false)
            .write(&mesh_paths(&a_dir).config_dir);
        let a_dir = Arc::new(a_dir);
        let (a1, a2, a2_starting) = match second {
            SecondSession::Together => {
                let a2_starting = Instant::now();
                let (a1, a2) = tokio::join!(join(a_dir.clone()), join(a_dir));
                (a1, a2, a2_starting)
            }
            SecondSession::OnceTheFirstIsHeard => {
                let a1 = join(a_dir.clone()).await;
                let a1_hash = a1.runtime.current_destination_hash();
                let peers = b.runtime.peers();
                wait_until("B to file A1's announce before A2 starts", || {
                    peers.get(&a1_hash).is_some()
                })
                .await;
                let a2_starting = Instant::now();
                let a2 = join(a_dir).await;
                (a1, a2, a2_starting)
            }
        };

        assert_eq!(a1.runtime.fingerprint(), a2.runtime.fingerprint());
        assert_ne!(
            a1.runtime.current_destination_hash(),
            a2.runtime.current_destination_hash()
        );
        Self {
            a1_fires: RecordingHookSink::attach(a1.runtime.hooks()),
            a2_fires: RecordingHookSink::attach(a2.runtime.hooks()),
            b,
            a1,
            a2,
            a2_starting,
        }
    }

    /// B files the announces of both of A's sessions within `within` of A2 beginning to
    /// start.
    async fn b_files_both_sessions(&self, within: Duration) {
        let peers = self.b.runtime.peers();
        for (node, name) in [(&self.a1, "A1"), (&self.a2, "A2")] {
            let hash = node.runtime.current_destination_hash();
            while peers.get(&hash).is_none() {
                assert!(
                    self.a2_starting.elapsed() < within,
                    "B did not file {name}'s announce within {within:?} of A2 beginning to start"
                );
                sleep(POLL).await;
            }
        }
        eprintln!(
            "B filed both sessions {:?} after A2 began to start",
            self.a2_starting.elapsed()
        );
    }

    /// With both of A's sessions up, B knocks A1 and then A2, and each knock is filed by
    /// the session it names and by no other.
    async fn knocks_land_on_the_session_they_name(&self) {
        for (target, fires, other_fires, name) in [
            (&self.a1, &self.a1_fires, &self.a2_fires, "A1"),
            (&self.a2, &self.a2_fires, &self.a1_fires, "A2"),
        ] {
            let filed = knocks_received(fires);
            let filed_elsewhere = knocks_received(other_fires);
            let desc = self
                .b
                .runtime
                .resolve_destination(&target.runtime.current_destination_hash())
                .await
                .unwrap();
            let outcome = self
                .b
                .runtime
                .knock(
                    crate::mesh::message::Route::unasked(desc),
                    &KnockIntro::new(&format!("hi {name} from B")).unwrap(),
                )
                .await;
            assert!(
                matches!(
                    outcome,
                    Ok(KnockOutcome {
                        via: KnockVia::Direct,
                        fallback: None,
                    })
                ),
                "B's knock on {name} did not land directly: {outcome:?}"
            );
            wait_until(&format!("{name} to file B's knock"), || {
                knocks_received(fires) == filed + 1
            })
            .await;
            assert_eq!(
                knocks_received(other_fires),
                filed_elsewhere,
                "B's knock on {name} was filed by the other session"
            );
        }
    }

    async fn stop(self) {
        self.a1.stop().await;
        self.a2.stop().await;
        self.b.stop().await;
    }
}

fn knocks_received(fires: &RecordingHookSink) -> usize {
    fires
        .snapshot()
        .iter()
        .filter(|(event, _)| *event == HookEvent::MeshKnockReceived)
        .count()
}

/// Two sessions of one user attached to one rnsd as `local` clients, with announce
/// ingress control on as it runs outside tests and both started together: a third client
/// files both sessions' announces at once although they went out close together, and a
/// link to either session reaches that session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn two_sessions_of_one_user_on_one_rnsd() {
    let Some(mut rnsd) = Rnsd::spawn("interop-rnsd-one-user").await else {
        return;
    };
    let config = MeshConfig {
        rnsd: rnsd.entry(),
        ..MeshConfig::default()
    };
    let sessions =
        OneUserTwoSessions::start("interop-rnsd-one-user", &config, SecondSession::Together).await;

    sessions
        .b_files_both_sessions(SECOND_SESSION_FILED_WITHIN)
        .await;
    sessions.knocks_land_on_the_session_they_name().await;

    sessions.stop().await;
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// Two sessions of one user attached to one rnsd as `local` clients, with announce
/// ingress control on, the second only once rnsd holds a path to the first: a third
/// client files the second's announce at once, a link to the first still reaches the
/// first rather than the session that attached last, and a link to the second reaches
/// the second. A tunnel synthesized on each attach collided here, as both sessions carry
/// the user's transport identity, and rnsd moved the first's path onto the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn the_first_of_two_sessions_of_one_user_on_one_rnsd_is_reached_after_the_second_attached() {
    let Some(mut rnsd) = Rnsd::spawn("interop-rnsd-one-user-later").await else {
        return;
    };
    let config = MeshConfig {
        rnsd: rnsd.entry(),
        ..MeshConfig::default()
    };
    let sessions = OneUserTwoSessions::start(
        "interop-rnsd-one-user-later",
        &config,
        SecondSession::OnceTheFirstIsHeard,
    )
    .await;

    sessions
        .b_files_both_sessions(SECOND_SESSION_FILED_WITHIN)
        .await;
    sessions.knocks_land_on_the_session_they_name().await;

    sessions.stop().await;
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// A node attached to an rnsd that runs an AutoInterface reads that rnsd's LAN host
/// count over its RPC listener: 0, on a discovery group no other host joins. Read with a
/// wrong `rpc_key` the same rnsd is unavailable for the run and told at debug only, and
/// the silent-LAN check, reading no count there, stays quiet for a known peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"]
async fn a_node_reads_the_lan_host_count_of_its_rnsd() {
    let (instance, entry) = Rnsd::instance(InstanceTransport::Default);
    let mut group = [0u8; 8];
    OsRng.fill_bytes(&mut group);
    let (discovery_port, data_port) = auto_interface_ports();
    let config = format!(
        "[reticulum]\nenable_transport = No\nshare_instance = Yes\n{instance}[logging]\nloglevel = 6\n[interfaces]\n  [[Default Interface]]\n    type = AutoInterface\n    enabled = Yes\n    group_id = coyote-interop-{}\n    discovery_port = {discovery_port}\n    data_port = {data_port}\n",
        hex_lower(&group)
    );
    let Some(mut rnsd) = Rnsd::spawn_with(
        "interop-rnsd-lan-count",
        &config,
        entry,
        Vec::new(),
        RnsdStderr::Inherit,
    )
    .await
    else {
        return;
    };
    let rnsd_dir = rnsd.config_dir.path.clone();
    let identity = rnsd_dir.join("storage").join("transport_identity");
    wait_until("rnsd to write its transport identity", || {
        identity.is_file()
    })
    .await;

    let tmp = TempDir::new("interop-rnsd-lan-count-node");
    let mut session = Session::default();
    let runtime = MeshRuntime::start(
        &MeshConfig {
            rnsd: rnsd.entry(),
            ..MeshConfig::default()
        },
        true,
        &mut session,
        mesh_paths(&tmp),
        NodeOptions {
            rnsd: RnsdLocator {
                dir_override: Some(rnsd_dir.clone()),
            },
            ..interop_node_options()
        },
    )
    .await
    .unwrap();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    // rnsd binds its RPC listener a few seconds after the shared instance answers.
    let deadline = Instant::now() + LINK_TIMEOUT;
    loop {
        let lan = runtime.lan_reading(ReadEffort::Patient).await.lan;
        if lan == Some(LanReading::Count(0)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "rnsd's AutoInterface did not read 0 hosts within {LINK_TIMEOUT:?}: {lan:?}"
        );
        sleep(Duration::from_millis(500)).await;
    }

    let wrong_key_dir = TempDir::new("interop-rnsd-lan-count-wrong-key");
    let wrong_key = format!("[reticulum]\nrpc_key = {}\n", "ab".repeat(32));
    fs::write(
        wrong_key_dir.path.join("config"),
        config.replacen("[reticulum]\n", &wrong_key, 1),
    )
    .unwrap();
    let reader = RnsdLanReader::new(
        RnsdLocator {
            dir_override: Some(wrong_key_dir.path.clone()),
        },
        rnsd.entry().instance(),
    );
    let reading = reader.read().await.lan;
    assert_eq!(reading, Some(LanReading::Unknown));
    assert!(reader.unavailable().await);
    assert!(
        !reader.reading_seen().is_some_and(|seen| seen.relay_online),
        "a refused key reads no relay"
    );
    let wrong_key_path = wrong_key_dir.path.display().to_string();
    let told = |lines: Vec<String>| {
        lines
            .iter()
            .filter(|line| line.contains("interface stats") && line.contains(&wrong_key_path))
            .count()
    };
    assert_eq!(told(crate::testing::debug_snapshot()), 1);
    assert_eq!(told(crate::testing::warn_snapshot()), 0);

    assert!(slot.stop().await.unwrap());
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}
