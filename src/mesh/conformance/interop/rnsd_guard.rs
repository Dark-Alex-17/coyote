//! The rnsd guard (`scripts/rnsd-guard/sitecustomize.py`) against a shared-instance client
//! that never reads. rnsd relays each announce to every local client with a blocking
//! `sendall` while it holds the transport's announce lock, so once such a client's socket
//! buffers fill, rnsd relays nothing more; the guard drops the client instead.
//!
//! rnsd shares its instance over loopback TCP here, and `no_epoll/sitecustomize.py` puts
//! it on the blocking path it takes on macOS and Windows, which Linux otherwise avoids.
//! `flood.py` is both the client that floods rnsd with announces and the one that
//! listens for the marker announced after the flood.
//!
//! rnsd's RPC loop serves one control client at a time and waits on it forever, so a
//! client that connects and sends nothing leaves every later RPC call unanswered; the
//! guard gives RPC connections a receive timeout. The RPC tests run rnsd without the
//! epoll shim, on its default instance transport.

use super::{InstanceTransport, LINK_TIMEOUT, POLL, Rnsd, RnsdStderr, require_reference};
use crate::mesh::test_support::TempDir;

use std::io::{BufRead, BufReader, Write};
use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use tokio::net::{TcpSocket, TcpStream, UnixStream};
use tokio::time::sleep;

const FLOOD: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/mesh/conformance/interop/rnsd_guard/flood.py"
);
const NO_EPOLL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/mesh/conformance/interop/rnsd_guard/no_epoll"
);
const GUARD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/rnsd-guard");

/// Mirrors `CONTROL_RECV_TIMEOUT` in scripts/rnsd-guard/sitecustomize.py.
const CONTROL_RECV_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the unguarded rnsd must leave RPC unanswered to count as stalled.
const STALL_WINDOW: Duration = Duration::from_secs(10);
/// Announces in the flood, with margin over what fills the stalled client's receive
/// buffer and rnsd's send buffer to it. Linux autotunes loopback socket buffers up to
/// megabytes, so this is sized for Linux rather than macOS.
const FLOOD_COUNT: usize = 10_000;
const FLOOD_TIMEOUT: Duration = Duration::from_secs(120);
/// How soon the guarded rnsd must relay the marker: the guard's 10 s send timeout plus
/// the backlog it then drains, with margin for a loaded host.
const RELAYED_WITHIN: Duration = Duration::from_secs(60);
/// How long the unguarded rnsd must sit on the marker to count as wedged: no shorter
/// than the guarded deadline, so an rnsd that is merely slow cannot pass both tests.
const WEDGE_WINDOW: Duration = RELAYED_WITHIN;
/// How soon the unguarded rnsd must relay the marker once the stalled client closes;
/// draining the backlog of a full flood can take well past `LINK_TIMEOUT`.
const UNWEDGED_WITHIN: Duration = Duration::from_secs(60);
const STALLED_RCVBUF: u32 = 4096;

/// One `flood.py` process and its config dir; the process is killed on drop.
struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    _config_dir: TempDir,
}

impl Client {
    /// `flood.py` in `mode`, attached to rnsd's shared instance.
    async fn spawn(tag: &str, shared_port: u16, control_port: u16, mode: &[&str]) -> Self {
        let (dir, python) = require_reference();
        let config_dir = TempDir::new(tag);
        let pythonpath = format!(
            "{}:{}",
            dir.join("reticulum").display(),
            dir.join("lxmf").display()
        );
        let mut child = Command::new(&python)
            .arg(FLOOD)
            .arg(&config_dir.path)
            .arg(shared_port.to_string())
            .arg(control_port.to_string())
            .args(mode)
            .env("PYTHONPATH", pythonpath)
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|err| {
                panic!(
                    "failed to spawn {} {FLOOD}: {err}; run scripts/mesh-interop/setup.sh",
                    python.display()
                )
            });
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            stdin,
            lines,
            _config_dir: config_dir,
        };
        client.expect("READY", LINK_TIMEOUT).await;
        client
    }

    /// The next line within `timeout`, or `None`; a client that exited fails the test.
    async fn line_within(&mut self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.lines.try_recv() {
                Ok(line) => return Some(line),
                Err(TryRecvError::Disconnected) => {
                    panic!("{FLOOD} exited: {:?}", self.child.try_wait())
                }
                Err(TryRecvError::Empty) if Instant::now() >= deadline => return None,
                Err(TryRecvError::Empty) => sleep(POLL).await,
            }
        }
    }

    /// What follows `word` on the next line, which must start with it.
    async fn expect(&mut self, word: &str, timeout: Duration) -> String {
        let line = self
            .line_within(timeout)
            .await
            .unwrap_or_else(|| panic!("{FLOOD} did not print {word} within {timeout:?}"));
        line.strip_prefix(word)
            .unwrap_or_else(|| panic!("{FLOOD} printed {line:?}, not {word}"))
            .trim()
            .to_string()
    }

    /// Whether an observer prints `HEARD <marker>` within `timeout`.
    async fn hears(&mut self, marker: &str, timeout: Duration) -> bool {
        let heard = format!("HEARD {marker}");
        let deadline = Instant::now() + timeout;
        while let Some(line) = self
            .line_within(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            if line == heard {
                return true;
            }
        }
        false
    }

    /// Has a flooding client announce its marker, and returns the marker's hash.
    async fn announce_marker(&mut self) -> String {
        writeln!(self.stdin, "marker").unwrap();
        self.stdin.flush().unwrap();
        self.expect("MARKED", LINK_TIMEOUT).await
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An rnsd that has relayed a flood of announces towards a client that never reads, and
/// an observer attached before the flood.
struct Flooded {
    rnsd: Rnsd,
    observer: Client,
    flood: Client,
    stalled: TcpStream,
}

impl Flooded {
    /// `None` when the suite is not switched on.
    async fn spawn(tag: &str, pythonpath_prefix: Vec<PathBuf>, stderr: RnsdStderr) -> Option<Self> {
        let (instance, entry) = Rnsd::instance(InstanceTransport::Tcp);
        let shared_port = entry.port.expect("a TCP instance has a port");
        let control_port = control_port(&instance);
        // Stamps cost nothing so the flood's fresh destinations need no grinding; flood.py
        // asks for the same. rnsd's inbound announce queue holds 128 by default and drops
        // what arrives while it is full, the marker among them; room for the whole flood
        // keeps the marker queued behind the wedge instead.
        let config = format!(
            "[reticulum]\nenable_transport = Yes\nshare_instance = Yes\nqlen_in_announce = {}\n{instance}[stamps]\ndestination_cost = 0\n[logging]\nloglevel = 6\n[interfaces]\n",
            2 * FLOOD_COUNT
        );
        let rnsd = Rnsd::spawn_with(tag, &config, entry, pythonpath_prefix, stderr).await?;
        let observer = Client::spawn(
            &format!("{tag}-observer"),
            shared_port,
            control_port,
            &["observe"],
        )
        .await;
        let stalled = stalled_client(shared_port).await;
        let mut flood = Client::spawn(
            &format!("{tag}-flood"),
            shared_port,
            control_port,
            &["flood", &FLOOD_COUNT.to_string()],
        )
        .await;
        flood.expect("FLOODED", FLOOD_TIMEOUT).await;
        Some(Self {
            rnsd,
            observer,
            flood,
            stalled,
        })
    }
}

/// `instance_control_port` from `Rnsd::instance`'s lines.
fn control_port(instance: &str) -> u16 {
    instance
        .lines()
        .find_map(|line| line.strip_prefix("instance_control_port = ")?.parse().ok())
        .unwrap_or_else(|| panic!("no instance_control_port in {instance:?}"))
}

/// A loopback connection to `port` that never reads. The receive buffer is set before
/// connecting, since std and tokio's `TcpStream` set options only after, too late to
/// shrink the window the handshake advertises.
async fn stalled_client(port: u16) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(STALLED_RCVBUF).unwrap();
    socket
        .connect((Ipv4Addr::LOCALHOST, port).into())
        .await
        .unwrap_or_else(|err| panic!("connect to 127.0.0.1:{port}: {err}"))
}

/// rnsd on its default instance transport and a connection to its RPC listener that
/// sends nothing. `None` when the suite is not switched on.
async fn silent_control_client(
    tag: &str,
    pythonpath_prefix: Vec<PathBuf>,
    stderr: RnsdStderr,
) -> Option<(Rnsd, OwnedFd)> {
    let (instance, entry) = Rnsd::instance(InstanceTransport::Default);
    let config = format!(
        "[reticulum]\nenable_transport = Yes\nshare_instance = Yes\n{instance}[logging]\nloglevel = 6\n[interfaces]\n"
    );
    // Connected only after spawn_with, which waits for an RPC call to be answered.
    let rnsd = Rnsd::spawn_with(tag, &config, entry, pythonpath_prefix, stderr).await?;
    let entry = rnsd.entry();
    let client = match entry.port {
        Some(_) => {
            let port = control_port(&instance);
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap_or_else(|err| panic!("connect to 127.0.0.1:{port}: {err}"));
            OwnedFd::from(stream.into_std().unwrap())
        }
        // tokio connects a path that starts with a NUL byte to the abstract socket of
        // that name, which rnsd's RPC listener binds on Linux.
        None => {
            let path = format!("\0rns/{}/rpc", entry.instance());
            let stream = UnixStream::connect(&path)
                .await
                .unwrap_or_else(|err| panic!("connect to {path:?}: {err}"));
            OwnedFd::from(stream.into_std().unwrap())
        }
    };
    Some((rnsd, client))
}

/// Whether an RPC call to `rnsd` is answered within `window`.
async fn rpc_answers_within(rnsd: &Rnsd, window: Duration) -> bool {
    let deadline = Instant::now() + window;
    while Instant::now() < deadline {
        if rnsd.rpc_answers().await {
            return true;
        }
        sleep(POLL).await;
    }
    false
}

/// A client that never reads wedges an rnsd without the guard: once its socket buffers
/// fill, rnsd blocks relaying the flood to it and relays nothing else, so a marker
/// announced after the flood does not reach the observer. Once the client goes, the
/// marker gets through. Should a newer RNS stop wedging, this fails, and the guard can go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn an_unguarded_rnsd_wedges_on_a_client_that_never_reads() {
    let Some(mut flooded) = Flooded::spawn(
        "interop-rnsd-unguarded",
        vec![PathBuf::from(NO_EPOLL)],
        RnsdStderr::Inherit,
    )
    .await
    else {
        return;
    };

    let marker = flooded.flood.announce_marker().await;
    assert!(
        !flooded.observer.hears(&marker, WEDGE_WINDOW).await,
        "an unguarded rnsd relayed the marker past a client that never reads"
    );

    drop(flooded.stalled);
    assert!(
        flooded.observer.hears(&marker, UNWEDGED_WITHIN).await,
        "rnsd did not relay the marker within {UNWEDGED_WITHIN:?} of the stalled client closing"
    );
    let status = flooded.rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// With the guard loaded ahead of the epoll shim, which it chains to, rnsd drops a
/// client that reads nothing for the send timeout, logs it by its port, and relays the
/// marker announced after the flood.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn the_guard_drops_a_client_that_never_reads() {
    let Some(mut flooded) = Flooded::spawn(
        "interop-rnsd-guarded",
        vec![PathBuf::from(GUARD), PathBuf::from(NO_EPOLL)],
        RnsdStderr::Capture,
    )
    .await
    else {
        return;
    };
    let stalled_port = flooded.stalled.local_addr().unwrap().port();

    let marker = flooded.flood.announce_marker().await;
    assert!(
        flooded.observer.hears(&marker, RELAYED_WITHIN).await,
        "the guarded rnsd did not relay the marker within {RELAYED_WITHIN:?}"
    );
    let dropped = format!("[coyote-rnsd-guard] dropped client 127.0.0.1:{stalled_port}");
    let stderr = flooded.rnsd.stderr_text();
    assert!(
        stderr.contains(&dropped),
        "rnsd's stderr lacks {dropped:?}:\n{stderr}"
    );

    drop(flooded.stalled);
    let status = flooded.rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// A control client that connects and sends nothing stalls an rnsd without the guard:
/// no later RPC call is answered while it stays. Should a newer RNS stop stalling, this
/// fails, and the guard's receive timeout can go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn an_unguarded_rnsd_stops_answering_behind_a_silent_control_client() {
    let Some((mut rnsd, silent)) = silent_control_client(
        "interop-rnsd-rpc-unguarded",
        Vec::new(),
        RnsdStderr::Inherit,
    )
    .await
    else {
        return;
    };

    assert!(
        !rpc_answers_within(&rnsd, STALL_WINDOW).await,
        "an unguarded rnsd answered RPC past a control client that sends nothing"
    );

    drop(silent);
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}

/// With the guard loaded, rnsd drops a control client that sends nothing for the receive
/// timeout, logs it, and answers RPC again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs COYOTE_MESH_INTEROP=1 and scripts/mesh-interop/setup.sh"] // owned by the Mesh Interop CI job (ci.yaml)
async fn the_guard_drops_a_silent_control_client() {
    let Some((mut rnsd, silent)) = silent_control_client(
        "interop-rnsd-rpc-guarded",
        vec![PathBuf::from(GUARD)],
        RnsdStderr::Capture,
    )
    .await
    else {
        return;
    };

    let within = CONTROL_RECV_TIMEOUT + Duration::from_secs(5);
    assert!(
        rpc_answers_within(&rnsd, within).await,
        "the guarded rnsd did not answer RPC within {within:?} of a silent control client"
    );
    let dropped = "[coyote-rnsd-guard] dropped control client";
    let stderr = rnsd.stderr_text();
    assert!(
        stderr.contains(dropped),
        "rnsd's stderr lacks {dropped:?}:\n{stderr}"
    );

    drop(silent);
    let status = rnsd.terminate();
    assert!(status.success(), "rnsd exited {status} on SIGTERM");
}
