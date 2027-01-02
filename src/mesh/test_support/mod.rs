/// A file size that needs a multi-segment Resource: half a MiB past the size the
/// library sends as one segment.
pub(crate) const MULTI_SEGMENT_BYTES: usize =
    rns_transport::resource::MAX_EFFICIENT_SIZE + 512 * 1024;

#[cfg(unix)]
pub(crate) mod envoy_model;
#[cfg(unix)]
pub(crate) mod network;
#[cfg(all(test, unix))]
pub(crate) mod sbx;
#[cfg(unix)]
pub(crate) mod steering;
#[cfg(test)]
pub(crate) mod work;

#[cfg(unix)]
use super::access::{AccessOutcome, ValidAccess, access_reply, decode_access};
#[cfg(unix)]
use super::announce::AnnounceAppData;
#[cfg(unix)]
use super::file_share::versioned_reader;
use super::hex_lower;
use super::idle::{IdleNotify, IdleSink};
#[cfg(unix)]
use super::lan_count::{RnsdLanReader, RnsdLocator};
#[cfg(unix)]
use super::message::{
    DecodeOptions, PeerBody, ReceivedBody, emitted_fields_len, from_received_body_with,
    is_farewell_as_kept, received_reply,
};
use super::message::{PeerKind, PeerMessage, RawPeerMessage};
#[cfg(unix)]
pub(crate) use super::node::LAN_SILENT_NOTE;
use super::node::MeshPaths;
use super::node::MeshSlot;
#[cfg(all(test, unix))]
pub(crate) use super::node::RecordingEnvoy;
#[cfg(unix)]
use super::node::arm_destination_caps;
#[cfg(unix)]
use super::node::transport_config;
use super::node::{MeshRuntime, NodeOptions};
use super::notify::{NotificationSink, RenderedNotification};
use super::peers::PeerTable;
#[cfg(unix)]
pub(crate) use super::peers::{FarewellTime, LeftMark};
#[cfg(unix)]
pub(crate) use super::peers::{PEER_TTL, PeerSighting};
pub(crate) use super::propagation::PropagationNode;
#[cfg(unix)]
use super::propagation::pn_announce_app_data;
#[cfg(all(test, unix))]
pub(crate) use super::propagation::pn_announce_app_data as propagation_announce_app_data;
use super::propagation::propagation_node_destination;
#[cfg(all(test, unix))]
pub(crate) use super::propagation::test_support::FakeNode as StoringPropagationNode;
pub(crate) use super::propagation_fetch::{Delivery, InboundMessage, InboundSink};
#[cfg(unix)]
use super::propagation_fetch::{FETCH_TRANSFER_LIMIT_KB, GET_PATH};
pub(crate) use super::protocol::Compatibility;
#[cfg(unix)]
pub(crate) use super::request::{ACCESS_PATH, FETCH_PATH, LIST_PATH};
#[cfg(unix)]
use super::request::{
    Admission, Dispatcher, HANDLER_TIMEOUT, InboundRequest, KNOWN_PATHS, LibraryHandler,
    LoggingKnockSink, RequestHandler,
};
pub(crate) use super::request::{
    AdmittedRequest, Handler, MESSAGE_PATH, NAME_HASH_LEN, OriginName, PathHash, RefusalCode,
    Reply, RequestId,
};
#[cfg(unix)]
use super::routes::{RouteBook, Routes};
use super::session_destination_name;
use super::snapshot::{BriefState, MeshSnapshot, SteeringView, TurnState};
#[cfg(unix)]
use super::tcp_client_state::TcpClientState;
#[cfg(unix)]
use super::trust::TrustOptions;
use super::trust::{KnockProof, LiveMesh, TrustStore};
#[cfg(unix)]
use super::upstream::InterfaceTransitions;
use super::{mesh_config_dir, rfc3339_utc};
use crate::config::MeshConfig;
use crate::config::Session;
use crate::config::mesh_config::{MeshBrief, MeshRnsd};
use crate::config::todo::TodoList;
#[cfg(all(test, unix))]
pub(crate) use network::{
    NodePair, Script as ResponderScript, access_body, fetch_body, hook_sink_for, installed_slot,
    share_docs_from_a, short_options, trusting_b, wire_field, wire_status,
};
#[cfg(unix)]
pub(crate) use steering::{heard_by, steer_mark, steer_record, steering_node};

#[cfg(unix)]
use async_trait::async_trait;
#[cfg(unix)]
use hmac::{Hmac, Mac};
use parking_lot::{Mutex, MutexGuard};
use rmpv::Value;
use rns_transport::destination::SingleInputDestination;
#[cfg(unix)]
use rns_transport::destination::link::LinkId;
#[cfg(unix)]
use rns_transport::destination::request::RequestAllow;
#[cfg(unix)]
use rns_transport::destination::{DestinationDesc, DestinationName};
#[cfg(unix)]
use rns_transport::hash::AddressHash;
#[cfg(unix)]
use rns_transport::identity::Identity;
use rns_transport::identity::PrivateIdentity as TransportIdentity;
#[cfg(unix)]
use rns_transport::iface::tcp_client::TcpClient;
#[cfg(unix)]
use rns_transport::iface::tcp_server::TcpServer;
use rns_transport::rand_core::OsRng;
#[cfg(unix)]
use rns_transport::transport::{AnnounceEvent, Transport};
#[cfg(unix)]
use sha2::Digest as _;
#[cfg(unix)]
use sha2::Sha256;
#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::AtomicU16;
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};
#[cfg(unix)]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::{TcpListener, TcpSocket};
#[cfg(unix)]
use tokio::sync::Notify;
#[cfg(unix)]
use tokio::sync::broadcast;
#[cfg(unix)]
use tokio::task::{JoinHandle, JoinSet};
#[cfg(unix)]
use tokio::time::{sleep, timeout};

/// How often `wait_until` polls.
#[cfg(unix)]
pub(crate) const POLL: Duration = Duration::from_millis(100);
/// Ceiling on any one wait in a loopback network test.
#[cfg(unix)]
pub(crate) const INTEROP_TIMEOUT: Duration = Duration::from_secs(15);
/// Reticulum's original 500-byte MTU. TCP interfaces default to `TcpClient::DEFAULT_MTU`
/// (262144), which makes every card-sized frame a single packet; the legacy MTU puts the
/// packet/resource boundary (link MDU 431) where small test payloads can reach it, and
/// is what constrained interfaces still negotiate.
#[cfg(unix)]
pub(crate) const LEGACY_LINK_MTU: usize = 500;

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        // Wall-clock nanos alone are not unique across parallel tests; a
        // process-wide counter makes every name distinct within a process,
        // and the pid across processes, since nextest runs each test in its
        // own and macOS clocks only resolve to the microsecond.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = env::temp_dir().join(format!("coyote-mesh-{tag}-{nanos}-{pid}-{seq}"));
        fs::create_dir_all(&path).unwrap();
        // The temp root is handed out resolved, since what the code under test hands
        // back is resolved too: macOS reaches /var through a link and Windows may name
        // the profile by its short form, and a fixture joined on the raw root would
        // never equal either. It goes through the same helper production uses, so a
        // temp root deeper than MAX_PATH is spelled the same way on both sides too.
        let path = super::canonicalize(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The first warning that starts `{subject} '<path>' `, whole, with `{path}` standing for
/// `path` and `{aside}` for `path.with_extension("json.corrupt")`, where a cache store moves
/// a file it cannot use.
pub(crate) fn warning_naming(subject: &str, path: &Path) -> String {
    let path_text = path.display().to_string();
    let start = format!("{subject} '{path_text}' ");
    let warns = crate::testing::warn_snapshot();
    let warning = warns
        .iter()
        .find(|line| line.starts_with(&start))
        .unwrap_or_else(|| panic!("no warning starts {start:?}: {warns:#?}"));
    warning
        .replace(
            &path.with_extension("json.corrupt").display().to_string(),
            "{aside}",
        )
        .replace(&path_text, "{path}")
}

/// The names in `path`'s directory, sorted, so a test can pin that an atomic write
/// left nothing beside the file it replaced.
pub(crate) fn siblings_of(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// `secs` past the Unix epoch: the same instant in every run.
pub(crate) fn t_epoch(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// `secs` past a fixed instant 10_000 s before the first call, so every `t_recent(secs)`
/// is in the past yet well inside the TTLs of the clocks under test.
pub(crate) fn t_recent(secs: u64) -> SystemTime {
    static BASE: LazyLock<SystemTime> =
        LazyLock::new(|| SystemTime::now() - Duration::from_secs(10_000));
    *BASE + Duration::from_secs(secs)
}

/// A 32-character lowercase hex string with every byte `fill`, shaped like a hash.
pub(crate) fn fake_hash(fill: u8) -> String {
    hex_lower(&[fill; 16])
}

/// A msgpack map built by hand, so a body or a stand-in's reply never depends on the
/// encoders under test.
pub(crate) fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(key, value)| (Value::from(key), value))
            .collect(),
    )
}

/// `value` as msgpack, the bytes a request built in a test arrives as.
pub(crate) fn packed(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value).unwrap();
    bytes
}

/// A msgpack str whose bytes are not UTF-8, as a decoder reads one off the wire: no
/// constructor builds it, so it is decoded from a str8 header over `bytes`.
pub(crate) fn non_utf8_str(bytes: &[u8]) -> Value {
    let mut packed = vec![0xd9, u8::try_from(bytes.len()).unwrap()];
    packed.extend_from_slice(bytes);
    let value = rmpv::decode::read_value(&mut packed.as_slice()).unwrap();
    assert!(
        matches!(&value, Value::String(text) if text.as_str().is_none()),
        "{value:?}"
    );
    value
}

/// The `LiveMesh` of a mesh that is off: no peer table.
pub(crate) struct MeshOff;

impl LiveMesh for MeshOff {
    fn peers(&self) -> Option<Arc<PeerTable>> {
        None
    }
}

/// A running mesh: the peer table, and the knocks its cache would hold.
pub(crate) struct MeshOn(
    pub(crate) Arc<PeerTable>,
    pub(crate) Mutex<Vec<(String, KnockProof)>>,
);

impl LiveMesh for MeshOn {
    fn peers(&self) -> Option<Arc<PeerTable>> {
        Some(self.0.clone())
    }

    fn knock(&self, destination_hash: &str, _now: SystemTime) -> Option<KnockProof> {
        self.1
            .lock()
            .iter()
            .find(|(destination, _)| destination == destination_hash)
            .map(|(_, proof)| proof.clone())
    }
}

/// A real announce's worth of hashes: the destination is derived from the name and
/// identity exactly as the transport does it.
pub(crate) struct Announced {
    pub(crate) destination_hash: String,
    pub(crate) identity_hash: String,
    pub(crate) name_hash: String,
}

/// The hashes of `aspect`'s destination under a fresh identity.
pub(crate) fn announced(aspect: &str) -> Announced {
    announced_as(TransportIdentity::new_from_rand(OsRng), aspect)
}

/// The hashes of `aspect`'s destination under the caller's `identity`.
pub(crate) fn announced_as(identity: TransportIdentity, aspect: &str) -> Announced {
    let name = session_destination_name(aspect);
    let destination = SingleInputDestination::new(identity, name);
    Announced {
        destination_hash: destination.desc.address_hash.to_hex_string(),
        identity_hash: destination.desc.identity.address_hash.to_hex_string(),
        name_hash: hex_lower(name.as_name_hash_slice()),
    }
}

/// A propagation node under a fresh identity, at the `lxmf.propagation` destination.
pub(crate) fn node(enabled: bool) -> PropagationNode {
    PropagationNode {
        destination: propagation_node_destination(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
        ),
        stamp_cost: 8,
        per_transfer_limit_kb: 256,
        propagation_enabled: enabled,
    }
}

/// The node's destination hash as hex.
pub(crate) fn hex(node: &PropagationNode) -> String {
    node.destination.address_hash.to_hex_string()
}

/// A TCP listener that accepts every connection and holds it open until the peer hangs
/// up, which is all a `TcpClient` needs to report itself connected. The counter is the
/// number of accepted streams the peer has closed. Unix-only with everything below it:
/// the loopback fixtures and the pty harness have only been run on unix.
#[cfg(unix)]
pub(crate) async fn loopback_relay() -> (SocketAddr, JoinHandle<()>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (handle, closed) = serve_as_sink(listener).await;
    (addr, handle, closed)
}

/// Serves `listener` the way `loopback_relay` does: every connection is accepted and
/// drained until the peer hangs up, and the counter is the number of streams closed.
#[cfg(unix)]
pub(crate) async fn serve_as_sink(listener: TcpListener) -> (JoinHandle<()>, Arc<AtomicUsize>) {
    let closed = Arc::new(AtomicUsize::new(0));
    let counter = closed.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut sink = [0u8; 1024];
                while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    (handle, closed)
}

/// Serves `listener` like `serve_as_sink`, except that aborting the handle closes
/// every accepted stream along with the listener, the way a daemon that exits takes
/// its sockets with it: the stand-in for an rnsd whose going away the attached
/// shared-instance client has to notice.
#[cfg(unix)]
pub(crate) async fn serve_as_daemon(listener: TcpListener) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut streams = JoinSet::new();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            streams.spawn(async move {
                let mut sink = [0u8; 1024];
                while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
            });
        }
    })
}

/// A loopback port that refuses connections until the test calls `.listen(backlog)`
/// on the returned socket, which turns it into the same byte sink `loopback_relay`
/// is once handed to `serve_as_sink`. A bound socket that is not listening accepts
/// nothing, though not the same way everywhere: Linux refuses the dial, macOS leaves
/// it to time out. `TcpListener::bind` would listen at once.
/// The socket reuses its address so a stub restarted on the port binds while streams
/// the first listener accepted still linger in their close; Linux refuses that bind
/// unless both sides set it.
#[cfg(unix)]
pub(crate) async fn held_port() -> (u16, TcpSocket) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    (socket.local_addr().unwrap().port(), socket)
}

/// A Reticulum transport node in-process: a `TcpServer` on a transport with transport
/// mode on. Two `MeshRuntime`s that both join it hear each other's announces through
/// its rebroadcasts and link to each other through it, so neither side is a stub.
#[cfg(unix)]
pub(crate) struct TransportRelay {
    transport: Arc<Transport>,
    iface: AddressHash,
    pub(crate) port: u16,
}

#[cfg(unix)]
impl TransportRelay {
    pub(crate) async fn start() -> Self {
        Self::start_on(closed_port().await).await
    }

    /// Listens on `port`. The upstream server retries a failed bind every 5 s
    /// without a word, so the first bind is watched here rather than letting a held
    /// port hang the test: while the port is still being released (a restart-shaped
    /// test reusing it, or a parallel test's ephemeral grab) the bind is retried a
    /// bounded number of times; any other failure panics. Rebroadcasts every
    /// announce a few times, ~5 s apart, so a node that joins after the other one
    /// announced still hears it.
    pub(crate) async fn start_on(port: u16) -> Self {
        Self::start_on_with_retries(port, 4).await
    }

    /// `start_on` with a subscription to the relay's announces taken before it
    /// listens: a node whose client is redialing the port announces as soon as the
    /// bind answers, which can be before `start_on` has returned.
    pub(crate) async fn start_on_subscribed(
        port: u16,
    ) -> (Self, broadcast::Receiver<AnnounceEvent>) {
        Self::start_on_with_retries_subscribed(port, 4).await
    }

    /// How many times the first bind is retried while the port reads as in use.
    const BIND_RETRIES: usize = 10;
    /// The pause between two of those attempts.
    const BIND_RETRY_PAUSE: Duration = Duration::from_millis(200);

    /// `start_on` rebroadcasting each announce once plus `retries` more times. With
    /// no retries a node that joins later hears nothing it did not ask for, and
    /// learns an earlier announce only from the relay's answer to its own path
    /// request.
    pub(crate) async fn start_on_with_retries(port: u16, retries: u8) -> Self {
        Self::start_on_with_retries_subscribed(port, retries)
            .await
            .0
    }

    async fn start_on_with_retries_subscribed(
        port: u16,
        retries: u8,
    ) -> (Self, broadcast::Receiver<AnnounceEvent>) {
        let mut config = transport_config("relay", &TransportIdentity::new_from_rand(OsRng), false);
        config.set_transport_enabled(true);
        config.set_announce_retry_limit(retries);
        let transport = Arc::new(Transport::new(config));
        let announces = transport.recv_announces().await;
        let mut attempt = 1;
        let (iface, status) = loop {
            let (tcp, first_bind) =
                TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
                    .with_client_mtu(TcpServer::DEFAULT_CLIENT_MTU)
                    .with_startup_result();
            let status = tcp.runtime_status_handle();
            let iface = transport
                .iface_manager()
                .lock()
                .await
                .spawn(tcp, TcpServer::spawn);
            match first_bind.await.expect("the relay reports its first bind") {
                Ok(()) => break (iface, status),
                // The server reports the bind error as its Display text, not as an
                // `io::Error`, so the kind is read off the OS message.
                Err(err) if err.contains("Address already in use") => {
                    // Stop the half-spawned server before giving up as well as before
                    // retrying: left alive it keeps re-binding every few seconds and
                    // would grab the port the moment its holder lets go.
                    let _ = timeout(Duration::from_secs(5), transport.stop_interface(iface)).await;
                    assert!(
                        attempt <= Self::BIND_RETRIES,
                        "the relay's first bind of 127.0.0.1:{port} failed after {attempt} attempts: {err}"
                    );
                    attempt += 1;
                    sleep(Self::BIND_RETRY_PAUSE).await;
                }
                Err(err) => {
                    panic!("the relay's first bind of 127.0.0.1:{port} failed: {err}")
                }
            }
        };
        wait_until("the relay to listen", || {
            status.to_json()["listener_state"].as_str() == Some("listening")
        })
        .await;
        (
            Self {
                transport,
                iface,
                port,
            },
            announces,
        )
    }

    /// A subscription to the announces the relay hears, taken before the event a
    /// test waits for so none is missed.
    pub(crate) async fn announces(&self) -> broadcast::Receiver<AnnounceEvent> {
        self.transport.recv_announces().await
    }

    /// Serves the relay's clients as rnsd serves its shared-instance clients: every
    /// announce it accepts, a path response included, goes on at once to each other
    /// client as a plain copy, as Python Reticulum's fan-out to local clients does.
    pub(crate) async fn serve_as_shared_instance(&self) {
        assert!(
            self.transport
                .iface_manager()
                .lock()
                .await
                .set_shared_instance(self.iface, true),
            "the relay's listener is registered"
        );
    }

    /// Dials the server listening on loopback `port` from the relay, so a node joined
    /// to the relay reaches whatever listens there through it.
    pub(crate) async fn dial(&self, port: u16) {
        let tcp = TcpClient::new(format!("127.0.0.1:{port}"));
        let status = tcp.runtime_status_handle();
        let context = self.transport.iface_manager().lock().await.new_context(tcp);
        tokio::spawn(TcpClient::spawn(context));
        wait_until("the relay to dial the listener", || {
            TcpClientState::of(&status) == TcpClientState::Connected
        })
        .await;
    }

    /// Drops the relay's path to `destination_hex`, so a path request for a peer that
    /// went away goes unanswered here as it would at an rnsd that has none.
    pub(crate) async fn expire_path(&self, destination_hex: &str) -> bool {
        let hash = AddressHash::new_from_hex_string(destination_hex).unwrap();
        self.transport.expire_path(&hash).await
    }

    /// Consumes `announces` until the relay has heard one for `destination`. From
    /// then on the relay's path table points at the interface that announce came
    /// in on, which matters after a node restarts: until its start announce lands,
    /// the relay still forwards towards its dead link.
    pub(crate) async fn heard_from(
        announces: &mut broadcast::Receiver<AnnounceEvent>,
        destination: &str,
    ) {
        Self::heard_from_each(announces, &[destination]).await;
    }

    /// `heard_from` for several destinations in whichever order their announces
    /// arrive: nodes whose clients redial a restarted relay together announce
    /// within the same millisecond, and an announce consumed while waiting for
    /// another node is not heard again.
    pub(crate) async fn heard_from_each(
        announces: &mut broadcast::Receiver<AnnounceEvent>,
        destinations: &[&str],
    ) {
        let mut pending = destinations
            .iter()
            .map(|destination| {
                (
                    *destination,
                    AddressHash::new_from_hex_string(destination).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        while let Some((destination, _)) = pending.first() {
            let event = tokio::time::timeout_at(deadline, announces.recv())
                .await
                .unwrap_or_else(|_| panic!("the relay must hear {destination}'s announce"))
                .unwrap();
            let heard = event.destination.lock().await.desc.address_hash;
            pending.retain(|(_, hash)| *hash != heard);
        }
    }

    pub(crate) async fn stop(self) {
        let _ = timeout(
            Duration::from_secs(5),
            self.transport.stop_interface(self.iface),
        )
        .await;
    }
}

/// How long two nodes on a `TransportRelay` get to file each other.
#[cfg(unix)]
pub(crate) const PEER_FILING_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the asker re-requests the answerer's path while waiting to file it.
#[cfg(unix)]
const PATH_REQUEST_INTERVAL: Duration = Duration::from_secs(5);
/// How long a wait on a node reaching a peer gets in all: the filing, then a
/// background card fetch that can run a full request timeout, a sized link retry and
/// a wait for a fetch permit.
#[cfg(unix)]
const REACHABLE_TIMEOUT: Duration = PEER_FILING_TIMEOUT
    .saturating_add(crate::mesh::request::DEFAULT_REQUEST_TIMEOUT)
    .saturating_add(crate::mesh::request::DEFAULT_LINK_TIMEOUT.saturating_mul(2));

/// The polls of a wait on a node reaching `peer`, which ends once the peer is
/// linkable with no background card fetch to it on two polls in a row, so a fetch
/// spawned just after the announce that filed the row is seen first. Not linkable
/// within `PEER_FILING_TIMEOUT`, or not settled within `REACHABLE_TIMEOUT`, fails
/// the test naming the part that did not settle.
#[cfg(unix)]
struct ReachableWait<'a> {
    peer: &'a str,
    started: tokio::time::Instant,
    ever_linkable: bool,
    clear_polls: u8,
}

#[cfg(unix)]
impl<'a> ReachableWait<'a> {
    fn new(peer: &'a str) -> Self {
        Self {
            peer,
            started: tokio::time::Instant::now(),
            ever_linkable: false,
            clear_polls: 0,
        }
    }

    /// Notes one poll; whether the wait is over.
    fn settled(&mut self, linkable: bool, fetching: bool) -> bool {
        self.ever_linkable |= linkable;
        self.clear_polls = if linkable && !fetching {
            self.clear_polls + 1
        } else {
            0
        };
        if self.clear_polls >= 2 {
            return true;
        }
        let waited = self.started.elapsed();
        let peer = self.peer;
        assert!(
            self.ever_linkable || waited < PEER_FILING_TIMEOUT,
            "timed out waiting for {peer} to be filed with a path"
        );
        assert!(
            waited < REACHABLE_TIMEOUT,
            "{peer} was filed, but {} within {REACHABLE_TIMEOUT:?}",
            if linkable {
                "a background card fetch to it did not drain"
            } else {
                "its path was lost again and did not come back"
            }
        );
        false
    }
}

/// A `/status` round trip from the node in `asker` to the node in `answerer` over
/// whatever relay joins them, each trusting the other's destination the way
/// `.mesh trust` does. Panics with the step that did not happen.
#[cfg(unix)]
pub(crate) async fn status_round_trip(
    asker: &Arc<MeshSlot>,
    answerer: &Arc<MeshSlot>,
) -> super::card::StatusCard {
    let asking = asker.get().expect("the asking slot holds a node");
    let answering = answerer.get().expect("the answering slot holds a node");
    wait_for_peer(&asking, &answering.current_destination_hash()).await;
    wait_for_peer(&answering, &asking.current_destination_hash()).await;
    asking
        .trust()
        .trust_destination(
            asker.as_ref(),
            &answering.current_destination_hash(),
            TrustOptions::default(),
            SystemTime::now(),
        )
        .expect("the asker trusts the answerer");
    answering
        .trust()
        .trust_destination(
            answerer.as_ref(),
            &asking.current_destination_hash(),
            TrustOptions::default(),
            SystemTime::now(),
        )
        .expect("the answerer trusts the asker");
    // Either grant may have started a background card fetch, whose pending link the
    // request below would otherwise be handed.
    wait_for_peer(&asking, &answering.current_destination_hash()).await;
    let desc = asking
        .resolve_destination(&answering.current_destination_hash())
        .await
        .expect("the answerer's destination resolves from its announce");
    asking
        .request_status(crate::mesh::message::Route::unasked(desc))
        .await
        .unwrap_or_else(|err| panic!("the status request failed: {err:?}"))
}

/// Waits for `runtime` to file `destination` with a path to it, while `fetch_running`
/// sees no spawned card fetch to it and no queued grant on the node. An announce the
/// relay heard before this node joined is not replayed
/// on its own; the relay answers a path request with the announce it cached, so one
/// goes out every `PATH_REQUEST_INTERVAL`. A request made while a fetch runs is
/// handed the fetch's pending link, so it would share that link's fate.
#[cfg(unix)]
pub(crate) async fn wait_for_peer(runtime: &MeshRuntime, destination: &str) {
    let peers = runtime.peers();
    let hash = AddressHash::new_from_hex_string(destination).unwrap();
    let transport = runtime
        .transport_handle()
        .await
        .expect("the node is running");
    let mut wait = ReachableWait::new(destination);
    let mut next_request = tokio::time::Instant::now();
    loop {
        let linkable = peers.get(destination).is_some() && transport.has_path(&hash).await;
        if wait.settled(linkable, runtime.card_cadence().fetch_running(destination)) {
            return;
        }
        if !linkable && tokio::time::Instant::now() >= next_request {
            transport.request_path(&hash, None, None).await;
            next_request = tokio::time::Instant::now() + PATH_REQUEST_INTERVAL;
        }
        sleep(POLL).await;
    }
}

/// A relay with nodes A and B on it where A has filed B but B holds nothing of A:
/// no peer table row and no identity in its transport. Both meet first, then B is
/// stopped, its `peers.json` deleted and B restarted, so the relay's single
/// rebroadcast of A's start announce cannot reach the new B. The restarted B's start
/// announce can go out before its client has dialed the relay, so the relay asks for
/// B's path until it hears B on the new link. Returns the relay, A and B.
#[cfg(unix)]
pub(crate) async fn pair_where_b_has_not_heard_a(
    tag: &str,
) -> (TransportRelay, StartedRuntime, StartedRuntime) {
    let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
    let a = started_runtime_on(&format!("{tag}-a"), relay.port).await;
    let mut b = started_runtime_on(&format!("{tag}-b"), relay.port).await;
    let to_a = a.runtime.current_destination_hash();
    let to_b = b.runtime.current_destination_hash();
    wait_for_peer(&a.runtime, &to_b).await;
    wait_for_peer(&b.runtime, &to_a).await;

    let mut relay_announces = relay.announces().await;
    let slot_b = Arc::new(MeshSlot::default());
    slot_b.install(b.runtime.clone()).unwrap();
    assert!(slot_b.stop().await.unwrap());
    std::fs::remove_file(super::mesh_cache_dir(&mesh_paths(&b.tmp).cache_dir).join("peers.json"))
        .expect("B's stop wrote its peer table");
    b.restart_on(relay.port).await;
    let hash_b = AddressHash::new_from_hex_string(&to_b).unwrap();
    let deadline = tokio::time::Instant::now() + PEER_FILING_TIMEOUT;
    loop {
        let heard = tokio::time::timeout(PATH_REQUEST_INTERVAL, async {
            loop {
                let event = match relay_announces.recv().await {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("the relay's announce channel closed before it heard B")
                    }
                };
                if event.destination.lock().await.desc.address_hash == hash_b {
                    return;
                }
            }
        });
        if heard.await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the relay never heard the restarted B ({to_b})"
        );
        relay.transport.request_path(&hash_b, None, None).await;
    }
    // B's first contact is answered from the relay's path to A, which B cannot see.
    // The relay learnt that path when B first filed A; asking for it here could teach
    // the restarted B about A and void the checks below.
    let hash_a = AddressHash::new_from_hex_string(&to_a).unwrap();
    assert!(
        relay.transport.has_path(&hash_a).await,
        "the relay holds no path to A ({to_a})"
    );

    assert!(b.runtime.peers().get(&to_a).is_none(), "B has no row for A");
    assert!(
        !b.knows_identity_of(&to_a).await,
        "B's transport holds nothing of A"
    );
    (relay, a, b)
}

/// Awaits `call`, a command on `runtime` that asks the mesh for the unheard
/// `destination` and then links to it, while polling the peer table every `POLL`.
/// Asserts the answer was filed within the bound of a command that only asks, the
/// whole call ended within the ask plus a first contact's link and its one retry
/// over `link_timeout`, and the row is still filed after it.
#[cfg(unix)]
pub(crate) async fn asks_then_links<T>(
    runtime: &MeshRuntime,
    destination: &str,
    link_timeout: Duration,
    what: &str,
    call: impl std::future::Future<Output = T>,
) -> T {
    let started = tokio::time::Instant::now();
    tokio::pin!(call);
    let mut filed = None;
    let out = loop {
        tokio::select! {
            out = &mut call => break out,
            () = sleep(POLL), if filed.is_none() => {
                if runtime.peers().get(destination).is_some() {
                    filed = Some(started.elapsed());
                }
            }
        }
    };
    let took = started.elapsed();
    let filed_at_the_end = runtime.peers().get(destination).is_some();
    // A row filed after the last poll counts as filed when the call ended.
    let filed = filed.or(filed_at_the_end.then_some(took));
    let ask_bound = super::PATH_REQUEST_TIMEOUT + Duration::from_secs(3);
    assert!(
        filed.is_some_and(|filed| filed < ask_bound),
        "{what}: B filed A within {ask_bound:?} of asking: {filed:?}"
    );
    let whole = ask_then_link_bound(link_timeout);
    assert!(took < whole, "{what}: {took:?}, bound {whole:?}");
    assert!(filed_at_the_end, "{what}: B filed A from the path response");
    out
}

/// The longest a command that asks for an unheard session and then links to it
/// should take: the path request, the second an answer gets to be filed
/// (`PATH_RESPONSE_FILING_GRACE` in message.rs, private there), the link, one
/// first-contact retry at its cap, and a request round trip on a slow runner.
#[cfg(unix)]
fn ask_then_link_bound(link_timeout: Duration) -> Duration {
    let filing_grace = Duration::from_secs(1);
    // A first hop as slow as twice the link timeout sizes the retry at its cap.
    let retry = super::routes::retry_link_timeout(Some(link_timeout * 2), 1, link_timeout);
    let round_trip = Duration::from_secs(3);
    super::PATH_REQUEST_TIMEOUT + filing_grace + link_timeout + retry + round_trip
}

/// A runtime that has filed and trusts a `PeerStub` whose trust list names nobody, so
/// a link to the stub comes up and every request on it draws the silence a Coyote
/// gives an identity it does not know. The slot holds the runtime, as a trust grant
/// needs a live node. Returns once the node can link to the stub, so whatever the
/// grant started has settled before a test's first request.
#[cfg(unix)]
pub(crate) async fn beside_a_stub_that_does_not_know_it(
    tag: &str,
) -> (PeerStub, StartedRuntime, Arc<MeshSlot>) {
    let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on(tag, stub.port()).await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(started.runtime.clone()).unwrap();
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    stub.wait_to_be_filed(&started.runtime.peers(), &to).await;
    started
        .runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .expect("the node trusts the stub");
    stub.wait_until_reachable(&started.runtime).await;
    (stub, started, slot)
}

/// A config whose node joins the rnsd shared instance on loopback `port`; the
/// `TransportRelay` and stub listeners speak the same framing.
pub(crate) fn rnsd_config(port: u16) -> MeshConfig {
    MeshConfig {
        rnsd: MeshRnsd {
            port: Some(port),
            instance: None,
        },
        ..MeshConfig::default()
    }
}

/// A trust list in the file's own format, so a test starts from any state without the
/// mutators, which need a live peer table to prove a destination's identity.
#[derive(Default)]
pub(crate) struct TrustList {
    identities: Vec<(String, bool)>,
    destinations: Vec<(String, String)>,
    denied: Vec<String>,
    blocked: Vec<String>,
}

impl TrustList {
    pub(crate) fn identity(mut self, hash: &str, all_destinations: bool) -> Self {
        self.identities.push((hash.to_string(), all_destinations));
        self
    }

    /// A destination bound to `identity`, which gets the identity record the file
    /// requires (without `all_destinations`) if it has none yet.
    pub(crate) fn destination(mut self, hash: &str, identity: &str) -> Self {
        if !self.identities.iter().any(|(known, _)| known == identity) {
            self.identities.push((identity.to_string(), false));
        }
        self.destinations
            .push((hash.to_string(), identity.to_string()));
        self
    }

    pub(crate) fn deny(mut self, hash: &str) -> Self {
        self.denied.push(hash.to_string());
        self
    }

    pub(crate) fn block(mut self, hash: &str) -> Self {
        self.blocked.push(hash.to_string());
        self
    }

    /// Writes the list as `trust.yaml` under `config_dir`, where a node started with
    /// that config dir reads it.
    pub(crate) fn write(&self, config_dir: &Path) {
        let ts = rfc3339_utc(t_epoch(1_790_000_000));
        let mut text = format!("version: {}\n", super::trust::TRUST_FILE_VERSION);
        if !self.identities.is_empty() {
            text.push_str("identities:\n");
            for (hash, all_destinations) in &self.identities {
                text.push_str(&format!(
                    "  {hash}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: {all_destinations}\n"
                ));
            }
        }
        if !self.destinations.is_empty() {
            text.push_str("destinations:\n");
            for (hash, identity) in &self.destinations {
                text.push_str(&format!(
                    "  {hash}:\n    identity: {identity}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n"
                ));
            }
        }
        for (section, hashes) in [
            ("denied_destinations", &self.denied),
            ("blocked_identities", &self.blocked),
        ] {
            if !hashes.is_empty() {
                text.push_str(&format!("{section}:\n"));
                for hash in hashes {
                    text.push_str(&format!("  {hash}:\n    added_at: {ts}\n    note: null\n"));
                }
            }
        }
        let path = mesh_config_dir(config_dir).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
    }

    pub(crate) fn open(&self, tag: &str) -> (std::sync::Arc<TrustStore>, TempDir) {
        let tmp = TempDir::new(tag);
        self.write(&tmp.path);
        (
            std::sync::Arc::new(TrustStore::open(&tmp.path).unwrap()),
            tmp,
        )
    }
}

/// The ports `closed_port` hands out.
#[cfg(unix)]
const CLOSED_PORT_POOL: std::ops::Range<u16> = 20_000..30_000;

/// A loopback port nothing listens on, never handed out twice in one process. The
/// pool sits below the default ephemeral ranges (Linux 32768-60999, macOS
/// 49152-65535), so a later `bind` to port 0 anywhere in the process cannot be given
/// a port a test holds back to bind itself later. The walk through the pool starts at
/// a multiplicative hash of the process id spread over the whole pool, so test
/// processes running side by side on one host draw from different stretches of it.
/// A port something else has bound right now is passed over.
#[cfg(unix)]
pub(crate) async fn closed_port() -> u16 {
    static DRAWN: AtomicU16 = AtomicU16::new(0);
    let start = pool_start(std::process::id());
    loop {
        let drawn = draw(&DRAWN);
        let port = pool_port(start, drawn);
        if let Ok(probe) = TcpListener::bind(("127.0.0.1", port)).await {
            drop(probe);
            return port;
        }
    }
}

#[cfg(unix)]
const fn pool_span() -> u16 {
    CLOSED_PORT_POOL.end - CLOSED_PORT_POOL.start
}

/// Takes the next draw from `drawn` and returns the value before it; the counter
/// stops at the pool's span instead of wrapping, and a draw past it panics.
#[cfg(unix)]
fn draw(drawn: &AtomicU16) -> u16 {
    let mut current = drawn.load(Ordering::Relaxed);
    loop {
        assert!(
            current < pool_span(),
            "every port in {CLOSED_PORT_POOL:?} was handed out"
        );
        match drawn.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(previous) => return previous,
            Err(actual) => current = actual,
        }
    }
}

/// The port `drawn` steps past `start` into the pool, wrapping at its end.
#[cfg(unix)]
fn pool_port(start: u16, drawn: u16) -> u16 {
    let step = (u32::from(start) + u32::from(drawn)) % u32::from(pool_span());
    CLOSED_PORT_POOL.start + u16::try_from(step).unwrap()
}

/// Where a process with id `pid` starts its walk through the pool: Fibonacci hashing
/// scatters neighbouring ids across the whole span.
#[cfg(unix)]
fn pool_start(pid: u32) -> u16 {
    let scaled = (u64::from(pid.wrapping_mul(0x9E37_79B9)) * u64::from(pool_span())) >> 32;
    u16::try_from(scaled).unwrap()
}

#[cfg(unix)]
pub(crate) async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        sleep(POLL).await;
    }
}

/// Waits for the wall clock to reach the whole second after `farewell`. An announce
/// stamp is cut to whole seconds, so an announce in the farewell's second reads as
/// made before it and keeps the mark.
#[cfg(unix)]
pub(crate) async fn wait_past_the_second_of(farewell: SystemTime) {
    let next_second = UNIX_EPOCH
        + Duration::from_secs(farewell.duration_since(UNIX_EPOCH).unwrap().as_secs() + 1);
    wait_until("the clock to pass the farewell's second", || {
        SystemTime::now() >= next_second
    })
    .await;
}

/// Drops `runtime`'s path to `destination_hex` while its transport keeps the
/// description, as an expired route leaves a held peer. Whether there was a path.
#[cfg(unix)]
pub(crate) async fn expire_path(runtime: &MeshRuntime, destination_hex: &str) -> bool {
    let hash = AddressHash::new_from_hex_string(destination_hex).unwrap();
    runtime
        .transport_handle()
        .await
        .unwrap()
        .expire_path(&hash)
        .await
}

/// Reticulum ingress control on an interface younger than two hours holds every
/// announce for an unknown destination for 360 s once announces arrive faster than
/// 3.5 a second. The relay echoes a node's start announce back at it, so a fresh peer's
/// announce landing in that burst would be held past every wait in the suites.
#[cfg(unix)]
pub(crate) async fn disable_ingress_control(runtime: &MeshRuntime) {
    let transport = runtime
        .transport_handle()
        .await
        .expect("the node just started");
    let manager = transport.iface_manager();
    let mut manager = manager.lock().await;
    for iface in manager.interface_hashes() {
        let mut config = manager.shared_config(&iface).cloned().unwrap_or_default();
        config.ingress_control = Some(false);
        manager.set_shared_config(iface, config);
    }
}

/// A listening node: a bare transport with a `TcpServer` and one destination whose
/// request paths a `LibraryHandler` answers on, the shape `MeshConfig` cannot express
/// since it only connects outward.
#[cfg(unix)]
pub(crate) struct Listener {
    pub(crate) transport: Arc<Transport>,
    pub(crate) adapter: Arc<LibraryHandler>,
    pub(crate) dest: Arc<tokio::sync::Mutex<SingleInputDestination>>,
    pub(crate) desc: DestinationDesc,
    pub(crate) iface: AddressHash,
    pub(crate) port: u16,
}

#[cfg(unix)]
impl Listener {
    /// Listens with `handler` behind every path in `paths`, bounded by `HANDLER_TIMEOUT`.
    pub(crate) async fn listen(
        handler: Arc<dyn RequestHandler>,
        client_mtu: usize,
        identity: TransportIdentity,
        name: DestinationName,
        paths: &[&str],
    ) -> Self {
        Self::listen_with_timeout(handler, client_mtu, identity, name, paths, HANDLER_TIMEOUT).await
    }

    /// `listen` with the handler bound by `handler_timeout` instead. The destination is
    /// armed by the node's own `arm_destination_caps`, so the library refuses an oversize
    /// request before the handler sees it and an oversize reply before it is sent.
    pub(crate) async fn listen_with_timeout(
        handler: Arc<dyn RequestHandler>,
        client_mtu: usize,
        identity: TransportIdentity,
        name: DestinationName,
        paths: &[&str],
        handler_timeout: Duration,
    ) -> Self {
        let port = closed_port().await;
        let transport = Arc::new(Transport::new(transport_config(
            "b",
            &TransportIdentity::new_from_rand(OsRng),
            false,
        )));
        let adapter =
            Arc::new(LibraryHandler::new(handler).with_handler_timeout_for_test(handler_timeout));
        let tcp = TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
            .with_client_mtu(client_mtu);
        let status = tcp.runtime_status_handle();
        let iface = transport
            .iface_manager()
            .lock()
            .await
            .spawn(tcp, TcpServer::spawn);
        wait_until("the listener to listen", || {
            status.to_json()["listener_state"].as_str() == Some("listening")
        })
        .await;
        let destination = served_destination(&adapter, identity, name, paths);
        let dest = transport.register_destination(destination).await;
        let desc = dest.lock().await.desc;
        Self {
            transport,
            adapter,
            dest,
            desc,
            iface,
            port,
        }
    }

    pub(crate) async fn announce(&self, app_data: Option<&[u8]>) {
        let packet = self.dest.lock().await.announce(OsRng, app_data).unwrap();
        self.transport.send_packet(packet).await;
    }

    /// Serves `identity`'s `name` destination on `paths` too, behind the same handler,
    /// without announcing it: a node finds it only by asking for its path.
    pub(crate) async fn serve_quietly(
        &self,
        identity: TransportIdentity,
        name: DestinationName,
        paths: &[&str],
    ) {
        let destination = served_destination(&self.adapter, identity, name, paths);
        self.transport.register_destination(destination).await;
    }

    pub(crate) async fn stop(self) {
        self.transport
            .iface_manager()
            .lock()
            .await
            .stop_interface(self.iface);
    }
}

/// A destination armed by the node's own `arm_destination_caps`, with `adapter`
/// behind every path in `paths`.
#[cfg(unix)]
fn served_destination(
    adapter: &Arc<LibraryHandler>,
    identity: TransportIdentity,
    name: DestinationName,
    paths: &[&str],
) -> SingleInputDestination {
    let mut destination = SingleInputDestination::new(identity, name);
    arm_destination_caps(&mut destination);
    for path in paths {
        destination
            .register_request_handler(path, adapter.clone(), RequestAllow::All, true)
            .unwrap();
    }
    destination
}

/// One `/get` round as the fake propagation node saw it.
#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct Seen {
    pub(crate) request_id: RequestId,
    pub(crate) identity: Option<AddressHash>,
    pub(crate) data: Value,
}

/// Answers each round with the next scripted value and records what arrived. A
/// listening post, not a propagation node: it never reads the request.
#[cfg(unix)]
#[derive(Default)]
pub(crate) struct Script {
    seen: Mutex<Vec<Seen>>,
    replies: Mutex<VecDeque<Value>>,
}

#[cfg(unix)]
impl Script {
    pub(crate) fn reply_with(&self, values: impl IntoIterator<Item = Value>) {
        self.replies.lock().extend(values);
    }

    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().clone()
    }
}

#[cfg(unix)]
#[async_trait]
impl RequestHandler for Script {
    fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
        Admission::Admit
    }

    async fn handle(&self, request: InboundRequest) -> Reply {
        self.seen.lock().push(Seen {
            request_id: request.request_id,
            identity: request.identity.map(|identity| identity.address_hash),
            data: request.data,
        });
        let next = self.replies.lock().pop_front();
        match next {
            Some(value) => Reply::Value(value),
            None => Reply::Silent,
        }
    }
}

/// A `Listener` on `lxmf.propagation` with a `Script` behind it.
#[cfg(unix)]
pub(crate) struct FakeNode {
    pub(crate) listener: Listener,
    pub(crate) script: Arc<Script>,
}

#[cfg(unix)]
impl FakeNode {
    pub(crate) async fn listen() -> Self {
        Self::listen_with_mtu(LEGACY_LINK_MTU).await
    }

    pub(crate) async fn listen_with_mtu(client_mtu: usize) -> Self {
        let script = Arc::new(Script::default());
        let listener = Listener::listen(
            script.clone(),
            client_mtu,
            TransportIdentity::new_from_rand(OsRng),
            DestinationName::new("lxmf", "propagation"),
            &[GET_PATH],
        )
        .await;
        Self { listener, script }
    }

    pub(crate) async fn announce(&self) {
        self.listener
            .announce(Some(&pn_announce_app_data(
                true,
                0,
                FETCH_TRANSFER_LIMIT_KB as i64,
            )))
            .await;
    }

    /// Announces `identity`'s `name` destination from the node's transport, the way a
    /// peer's own announce reaches us through the mesh, and returns its hash.
    pub(crate) async fn announce_as(
        &self,
        identity: TransportIdentity,
        name: DestinationName,
    ) -> AddressHash {
        let dest = self
            .listener
            .transport
            .add_destination(identity, name)
            .await;
        let mut dest = dest.lock().await;
        let packet = dest.announce(OsRng, None).unwrap();
        self.listener.transport.send_packet(packet).await;
        dest.desc.address_hash
    }

    pub(crate) fn hex(&self) -> String {
        self.listener.desc.address_hash.to_hex_string()
    }

    pub(crate) async fn stop(self) {
        self.listener.stop().await;
    }
}

/// Serves `/message` the way a worker's slot does, minus the slot: each body, a task
/// included, is decoded, kept, and acknowledged by id, or left unanswered once `silent`
/// is set.
#[cfg(unix)]
#[derive(Default)]
struct MessageRecorder {
    seen: Mutex<Vec<PeerBody>>,
    silent: AtomicBool,
}

#[cfg(unix)]
#[async_trait]
impl Handler for MessageRecorder {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let options = DecodeOptions { accept_tasks: true };
        match from_received_body_with(&ReceivedBody::from_value(&request.body), options) {
            Ok((body, _)) => {
                let reply = received_reply(&body.id);
                self.seen.lock().push(body);
                if self.silent.load(Ordering::Relaxed) {
                    Reply::Silent
                } else {
                    Reply::Value(reply)
                }
            }
            Err(_) => Reply::Code(RefusalCode::InvalidData),
        }
    }
}

/// A trusted, reachable peer as a `MeshRuntime` sees one: a `Listener` behind the real
/// dispatcher over its own trust list, recording every peer message it is sent. Trust is
/// granted after the fact with `trust`, since the runtime that will be trusted needs
/// this stub's port before it can start.
#[cfg(unix)]
pub(crate) struct PeerStub {
    listener: Listener,
    identity: TransportIdentity,
    recorder: Arc<MessageRecorder>,
    /// The trust list in force and the handlers beside the recorder; the dispatcher
    /// is rebuilt from both whenever either changes.
    list: Mutex<TrustList>,
    extra: Mutex<Vec<(&'static str, Arc<dyn Handler>)>>,
    trust_dir: TempDir,
    /// What the last `announce` carried, so a wait on the node filing this stub can
    /// announce it again unchanged.
    last_announce: Mutex<Option<Vec<u8>>>,
}

#[cfg(unix)]
impl PeerStub {
    /// How often a wait on the node announces this stub again.
    const REANNOUNCE: Duration = Duration::from_secs(1);

    pub(crate) async fn listen(tag: &str, client_mtu: usize) -> Self {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let recorder = Arc::new(MessageRecorder::default());
        let trust_dir = TempDir::new(tag);
        let handler = Self::gate(&TrustList::default(), &trust_dir, recorder.clone(), &[]);
        let listener = Listener::listen(
            handler,
            client_mtu,
            identity.clone(),
            session_destination_name(tag),
            &KNOWN_PATHS,
        )
        .await;
        Self {
            listener,
            identity,
            recorder,
            list: Mutex::new(TrustList::default()),
            extra: Mutex::new(Vec::new()),
            trust_dir,
            last_announce: Mutex::new(None),
        }
    }

    fn gate(
        list: &TrustList,
        trust_dir: &TempDir,
        recorder: Arc<MessageRecorder>,
        extra: &[(&'static str, Arc<dyn Handler>)],
    ) -> Arc<dyn RequestHandler> {
        list.write(&trust_dir.path);
        let trust = Arc::new(TrustStore::open(&trust_dir.path).unwrap());
        let dispatcher = Dispatcher::new(trust, Arc::new(LoggingKnockSink));
        dispatcher.register(MESSAGE_PATH, recorder).unwrap();
        for (path, handler) in extra {
            dispatcher.register(path, handler.clone()).unwrap();
        }
        Arc::new(dispatcher)
    }

    fn regate(&self) {
        self.listener.adapter.set_handler(Self::gate(
            &self.list.lock(),
            &self.trust_dir,
            self.recorder.clone(),
            &self.extra.lock(),
        ));
    }

    /// Serves `path` with `handler` beside the recorder.
    pub(crate) fn serve(&self, path: &'static str, handler: Arc<dyn Handler>) {
        self.extra.lock().push((path, handler));
        self.regate();
    }

    /// Trusts the instance at `destination_hex` bound to `identity_hex`, so its requests
    /// reach the recorder instead of knocking.
    pub(crate) fn trust(&self, destination_hex: &str, identity_hex: &str) {
        *self.list.lock() = TrustList::default().destination(destination_hex, identity_hex);
        self.regate();
    }

    /// Trusts every instance of `identity_hex`, as a peer that trusts all of a
    /// person's sessions does.
    pub(crate) fn trust_identity(&self, identity_hex: &str) {
        *self.list.lock() = TrustList::default().identity(identity_hex, true);
        self.regate();
    }

    /// Knows `identity_hex` without trusting any of its instances: a knock from one
    /// of them is admitted and refused `NoAccess`, which is the knock landing.
    pub(crate) fn know_identity(&self, identity_hex: &str) {
        *self.list.lock() = TrustList::default().identity(identity_hex, false);
        self.regate();
    }

    /// Announces as a Coyote node, which is what gets this stub into a runtime's peer
    /// table with a path.
    pub(crate) async fn announce(&self, display_name: Option<&str>) {
        let app_data = AnnounceAppData {
            version: 1,
            display_name: display_name.map(str::to_string),
        }
        .encode()
        .unwrap();
        *self.last_announce.lock() = Some(app_data.clone());
        self.listener.announce(Some(&app_data)).await;
    }

    /// Waits for `peers` to hold this stub under `to`, announcing again every
    /// `REANNOUNCE` until it does. An announce is one packet with no retry of its own,
    /// and the node reports its relay connected as soon as the socket is while the stub
    /// registers the accepted client a task later, so the first packet can leave with
    /// nobody to receive it. A node that heard it files the stub within one poll and
    /// never hears a second; the cadence stays far below the announce burst rate that
    /// trips ingress control.
    pub(crate) async fn wait_to_be_filed(&self, peers: &PeerTable, to: &str) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        let mut next_announce = tokio::time::Instant::now() + Self::REANNOUNCE;
        while peers.get(to).is_none() {
            let now = tokio::time::Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for the node to file the stub"
            );
            if now >= next_announce {
                let app_data = self.last_announce.lock().clone();
                self.listener.announce(app_data.as_deref()).await;
                next_announce = now + Self::REANNOUNCE;
            }
            sleep(POLL).await;
        }
    }

    /// Waits until `runtime` holds this stub filed, with a path, while `fetch_running`
    /// sees no spawned card fetch to it and no queued grant on the node. Call it after
    /// the node trusts the stub, since a trust grant can start that fetch, and a request
    /// made while it runs is handed the fetch's pending link and shares its fate. A stub
    /// not yet filed or without a path is announced again every `REANNOUNCE`, which
    /// files it, gives the node a path and lets the node ask for its card once more.
    pub(crate) async fn wait_until_reachable(&self, runtime: &MeshRuntime) {
        let to = self.destination_hex();
        let mut wait = ReachableWait::new(&to);
        let mut next_announce = tokio::time::Instant::now() + Self::REANNOUNCE;
        loop {
            let linkable = runtime.peers().get(&to).is_some() && runtime.path_known(&to).await;
            if wait.settled(linkable, runtime.card_cadence().fetch_running(&to)) {
                return;
            }
            let now = tokio::time::Instant::now();
            if !linkable && now >= next_announce {
                let app_data = self.last_announce.lock().clone();
                self.listener.announce(app_data.as_deref()).await;
                next_announce = now + Self::REANNOUNCE;
            }
            sleep(POLL).await;
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.listener.port
    }

    pub(crate) fn destination_hex(&self) -> String {
        self.listener.desc.address_hash.to_hex_string()
    }

    pub(crate) fn identity_hex(&self) -> String {
        self.identity.address_hash().to_hex_string()
    }

    /// The name this stub's instance is derived from, as a stored message names it.
    pub(crate) fn origin(&self) -> OriginName {
        OriginName::of(&self.listener.desc.name)
    }

    /// Every well-formed `/message` body received so far, in arrival order.
    pub(crate) fn seen(&self) -> Vec<PeerBody> {
        self.recorder.seen.lock().clone()
    }

    /// Takes the farewells received so far out of what `seen` returns, in arrival
    /// order, so a test that stops a node beside the stub can check the goodbye and
    /// read every other message as before.
    pub(crate) fn take_farewells(&self) -> Vec<PeerBody> {
        let mut seen = self.recorder.seen.lock();
        // Every body here came from this build's own encoder, so encoding the decoded
        // fields again gives back the bytes that were sent.
        let (farewells, rest) = seen.drain(..).partition(|body| {
            let fields_len = body.fields.as_ref().map_or(0, emitted_fields_len);
            is_farewell_as_kept(body.kind, body.fields.clone(), fields_len)
        });
        *seen = rest;
        farewells
    }

    /// Keeps every `/message` body that arrives from now on and answers none, so the
    /// sender's request runs out with its link up.
    pub(crate) fn stop_answering(&self) {
        self.recorder.silent.store(true, Ordering::Relaxed);
    }

    pub(crate) async fn stop(self) {
        self.listener.stop().await;
    }
}

/// A sighting whose destination really derives from its identity and name hash, as
/// `trust_destination` requires, for a peer that never announces on the wire.
#[cfg(unix)]
pub(crate) fn derived_sighting(aspect: &str, display_name: Option<&str>) -> PeerSighting {
    let Announced {
        destination_hash,
        identity_hash,
        name_hash,
    } = announced_as(TransportIdentity::new_from_rand(OsRng), aspect);
    PeerSighting {
        destination_hash,
        identity_hash,
        name_hash,
        public_key: None,
        display_name: display_name.map(str::to_string),
        protocol_version: 1,
    }
}

/// A connecting node: a bare transport with a `TcpClient`, and an identity to prove on
/// links.
#[cfg(unix)]
pub(crate) struct Connector {
    pub(crate) transport: Arc<Transport>,
    pub(crate) identity: TransportIdentity,
    pub(crate) announces: broadcast::Receiver<AnnounceEvent>,
    pub(crate) iface: AddressHash,
    pub(crate) iface_task: JoinHandle<()>,
}

#[cfg(unix)]
impl Connector {
    pub(crate) async fn connect(port: u16, mtu: usize) -> Self {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let transport = Arc::new(Transport::new(transport_config("a", &identity, false)));
        let announces = transport.recv_announces().await;
        let tcp = TcpClient::new(format!("127.0.0.1:{port}")).with_mtu(mtu);
        let status = tcp.runtime_status_handle();
        let context = transport.iface_manager().lock().await.new_context(tcp);
        let iface = *context.channel.address();
        let iface_task = tokio::spawn(TcpClient::spawn(context));
        wait_until("the connector to connect", || {
            TcpClientState::of(&status) == TcpClientState::Connected
        })
        .await;
        Self {
            transport,
            identity,
            announces,
            iface,
            iface_task,
        }
    }

    /// Consumes announces until the one for `hash` arrives and returns its description
    /// and app_data as the transport delivered them.
    pub(crate) async fn learn(&mut self, hash: &AddressHash) -> (DestinationDesc, Vec<u8>) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, self.announces.recv())
                .await
                .expect("the connector must hear the announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash == *hash {
                return (desc, event.app_data.as_slice().to_vec());
            }
        }
    }

    pub(crate) async fn stop(self) {
        // Bounded so a transport that stalls on the stop cannot hang the test.
        let _ = timeout(
            super::node::SHUTDOWN_GRACE,
            self.transport.stop_interface(self.iface),
        )
        .await;
        self.iface_task.abort();
    }
}

pub(crate) fn mesh_paths(tmp: &TempDir) -> MeshPaths {
    MeshPaths {
        identity_path: tmp.path.join("config").join("mesh").join("identity.key"),
        cache_dir: tmp.path.join("cache"),
        config_dir: tmp.path.join("config"),
    }
}

pub(crate) fn snapshot_fixture() -> MeshSnapshot {
    MeshSnapshot {
        objective: Some("ship it".into()),
        state: TurnState::idle_now(),
        repo: None,
        todo: TodoList::default(),
        brief: BriefState {
            mode: MeshBrief::Auto,
            text: None,
            digest_generated_at: None,
        },
        session: None,
        cwd: PathBuf::new(),
        steering: SteeringView::default(),
        captured_at: SystemTime::now(),
    }
}

pub(crate) fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    let needle = needle.as_bytes();
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Every `.rs` file under `src/mesh`, for the tests that grep the module's own source.
pub(crate) fn rust_sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut sources = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh"),
        &mut sources,
    );
    sources
}

/// A source file with its line endings normalised to `\n`, so the marker searches
/// the scanning tests do (`"#[cfg(test)]\nmod tests"` and the like) hold on a CRLF
/// checkout as well.
pub(crate) fn read_source(path: &Path) -> String {
    fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

#[cfg(unix)]
pub(crate) struct StartedRuntime {
    pub(crate) runtime: Arc<MeshRuntime>,
    pub(crate) session: Session,
    pub(crate) relay_handle: JoinHandle<()>,
    pub(crate) tmp: TempDir,
}

#[cfg(unix)]
impl StartedRuntime {
    /// A fresh node on the same identity, cache and config dirs, joined to `port`:
    /// what `.mesh on` after `.mesh off` builds. The caller has stopped the old node
    /// (through its slot, which is what writes the peer table); the new one starts
    /// from that table with a transport that holds no route yet.
    pub(crate) async fn restart_on(&mut self, port: u16) {
        self.restart_on_with(port, |_| {}).await;
    }

    /// `restart_on` with the new node's config adjusted first, for a node whose
    /// opt-ins must survive the restart.
    pub(crate) async fn restart_on_with(
        &mut self,
        port: u16,
        adjust: impl FnOnce(&mut MeshConfig),
    ) {
        self.runtime = TestNode::untagged()
            .rnsd_port(port)
            .adjust(adjust)
            .start_in(&self.tmp, &mut self.session)
            .await
            .unwrap();
    }

    /// Whether the node's transport has learned `destination`'s identity from an
    /// announce, which is what a request to it needs and what a peer table row alone
    /// does not give.
    pub(crate) async fn knows_identity_of(&self, destination: &str) -> bool {
        let hash = AddressHash::new_from_hex_string(destination).unwrap();
        self.runtime
            .transport_handle()
            .await
            .expect("the node is running")
            .destination_identity(&hash)
            .await
            .is_some()
    }

    /// Every announce and path response the node's transport accepts from now on.
    pub(crate) async fn announces(&self) -> broadcast::Receiver<AnnounceEvent> {
        self.runtime
            .transport_handle()
            .await
            .expect("the node is running")
            .recv_announces()
            .await
    }
}

/// A runtime joined to a loopback relay, with its identity and cache under a temp dir.
#[cfg(unix)]
pub(crate) async fn started_runtime(tag: &str) -> StartedRuntime {
    started_runtime_with(tag, |_| {}).await
}

/// `started_runtime` with the node's config adjusted first, for a test whose node
/// must stage or protect a directory of the test's choosing.
#[cfg(unix)]
pub(crate) async fn started_runtime_with(
    tag: &str,
    adjust: impl FnOnce(&mut MeshConfig),
) -> StartedRuntime {
    started_runtime_with_options(tag, NodeOptions::default(), adjust).await
}

/// `started_runtime_with` starting the node with `options` instead of the defaults.
#[cfg(unix)]
pub(crate) async fn started_runtime_with_options(
    tag: &str,
    options: NodeOptions,
    adjust: impl FnOnce(&mut MeshConfig),
) -> StartedRuntime {
    let (addr, relay_handle, _) = loopback_relay().await;
    let mut config = rnsd_config(addr.port());
    adjust(&mut config);
    started_runtime_at(tag, config, options, relay_handle).await
}

/// A runtime joined to whatever listens on `port`, such as a `PeerStub`. There is no
/// relay task, so `relay_handle` is a task already finished and aborting it does
/// nothing.
#[cfg(unix)]
pub(crate) async fn started_runtime_on(tag: &str, port: u16) -> StartedRuntime {
    started_runtime_on_with(tag, port, |_| {}).await
}

/// `started_runtime_on` with the node's config adjusted first.
#[cfg(unix)]
pub(crate) async fn started_runtime_on_with(
    tag: &str,
    port: u16,
    adjust: impl FnOnce(&mut MeshConfig),
) -> StartedRuntime {
    let mut config = rnsd_config(port);
    adjust(&mut config);
    started_runtime_at(
        tag,
        config,
        NodeOptions::default(),
        tokio::spawn(std::future::ready(())),
    )
    .await
}

#[cfg(unix)]
async fn started_runtime_at(
    tag: &str,
    config: MeshConfig,
    options: NodeOptions,
    relay_handle: JoinHandle<()>,
) -> StartedRuntime {
    started_runtime_as(tag, config, options, relay_handle, None).await
}

/// `started_runtime_on` for another session of `sibling`'s user: the node starts on
/// a copy of `sibling`'s identity key, so it announces a destination of its own under
/// the same identity.
#[cfg(unix)]
pub(crate) async fn started_session_of(
    tag: &str,
    port: u16,
    sibling: &StartedRuntime,
    adjust: impl FnOnce(&mut MeshConfig),
) -> StartedRuntime {
    let key = mesh_paths(&sibling.tmp).identity_path;
    let mut config = rnsd_config(port);
    adjust(&mut config);
    let relay_handle = tokio::spawn(std::future::ready(()));
    started_runtime_as(
        tag,
        config,
        NodeOptions::default(),
        relay_handle,
        Some(&key),
    )
    .await
}

#[cfg(unix)]
async fn started_runtime_as(
    tag: &str,
    config: MeshConfig,
    options: NodeOptions,
    relay_handle: JoinHandle<()>,
    identity_from: Option<&std::path::Path>,
) -> StartedRuntime {
    let mut node = TestNode::new(tag).config(config).options(options);
    if let Some(key) = identity_from {
        let key = key.to_path_buf();
        node = node.prepare(move |paths| {
            let to = &paths.identity_path;
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&key, to).unwrap();
        });
    }
    let TestNodeAttempt {
        tmp,
        session,
        result,
    } = node.try_start().await;
    StartedRuntime {
        runtime: result.unwrap(),
        session,
        relay_handle,
        tmp,
    }
}

/// A slot that hands its lines to the returned sink and holds no runtime yet.
pub(crate) fn notified_slot() -> (Arc<MeshSlot>, Arc<RecordingSink>) {
    let slot = Arc::new(MeshSlot::default());
    let notifier = Arc::new(RecordingSink::default());
    slot.set_notifier(Arc::clone(&notifier) as Arc<dyn NotificationSink>);
    (slot, notifier)
}

type PrepareDirs = Box<dyn FnOnce(&MeshPaths) + Send>;

/// A node a test starts under a fresh `TempDir` laid out by `mesh_paths`, with function
/// calling on unless told otherwise. `new` begins from `MeshConfig::default()`, which
/// joins the host's default rnsd; `rnsd_port` points it at a loopback port instead. An
/// `untagged` node has no `TempDir` of its own and starts only through `start_in`.
pub(crate) struct TestNode {
    tag: Option<String>,
    config: MeshConfig,
    function_calling: bool,
    options: NodeOptions,
    prepare: Option<PrepareDirs>,
}

/// What `TestNode::try_start` leaves: the outcome of the start and the session and
/// `TempDir` it ran against.
pub(crate) struct TestNodeAttempt {
    // `tmp` last for the same reason as on `TestNodeHandle`.
    pub(crate) result: anyhow::Result<Arc<MeshRuntime>>,
    pub(crate) session: Session,
    pub(crate) tmp: TempDir,
}

/// A started `TestNode`.
#[cfg(unix)]
pub(crate) struct TestNodeHandle {
    // Fields drop in declaration order, so the handle lets go of the node before
    // `TempDir::drop` removes its directory. A destructuring `let` drops its bindings
    // in reverse pattern order, so it names `tmp` before `runtime` for the same effect.
    pub(crate) runtime: Arc<MeshRuntime>,
    pub(crate) session: Session,
    pub(crate) tmp: TempDir,
}

impl TestNode {
    pub(crate) fn new(tag: &str) -> Self {
        Self {
            tag: Some(tag.to_string()),
            ..Self::untagged()
        }
    }

    pub(crate) fn untagged() -> Self {
        Self {
            tag: None,
            config: MeshConfig::default(),
            function_calling: true,
            options: NodeOptions::default(),
            prepare: None,
        }
    }

    /// Joins the rnsd shared instance on loopback `port`.
    #[cfg(unix)]
    pub(crate) fn rnsd_port(mut self, port: u16) -> Self {
        self.config.rnsd.port = Some(port);
        self
    }

    /// Replaces the config built so far, the rnsd join included; function calling,
    /// options and install are left alone.
    pub(crate) fn config(mut self, config: MeshConfig) -> Self {
        self.config = config;
        self
    }

    /// Changes the config after the rnsd join given so far.
    #[cfg(unix)]
    pub(crate) fn adjust(mut self, adjust: impl FnOnce(&mut MeshConfig)) -> Self {
        adjust(&mut self.config);
        self
    }

    #[cfg(unix)]
    pub(crate) fn options(mut self, options: NodeOptions) -> Self {
        self.options = options;
        self
    }

    pub(crate) fn function_calling(mut self, support: bool) -> Self {
        self.function_calling = support;
        self
    }

    /// Writes into the node's dirs just before it starts, for a test that starts on files
    /// left by an earlier run. `mesh_paths` only names the dirs, so a closure creates any
    /// it writes into. `try_start` runs it before making the `Session`; `start_in` runs it
    /// against the `Session` the caller already holds.
    #[cfg(unix)]
    pub(crate) fn prepare(mut self, prepare: impl FnOnce(&MeshPaths) + Send + 'static) -> Self {
        self.prepare = Some(Box::new(prepare));
        self
    }

    pub(crate) async fn try_start(mut self) -> TestNodeAttempt {
        let tmp = TempDir::new(
            self.tag
                .as_deref()
                .expect("an untagged TestNode starts through start_in, not try_start or start"),
        );
        if let Some(prepare) = self.prepare.take() {
            prepare(&mesh_paths(&tmp));
        }
        let mut session = Session::default();
        let result = self.launch(&tmp, &mut session).await;
        TestNodeAttempt {
            result,
            session,
            tmp,
        }
    }

    /// Starts on a `TempDir` and `Session` the test keeps, for a node that shares or
    /// reuses them. A `prepare` hook runs first.
    #[cfg(unix)]
    pub(crate) async fn start_in(
        mut self,
        tmp: &TempDir,
        session: &mut Session,
    ) -> anyhow::Result<Arc<MeshRuntime>> {
        assert!(
            self.tag.is_none(),
            "a tagged TestNode starts through try_start or start, not start_in"
        );
        if let Some(prepare) = self.prepare.take() {
            prepare(&mesh_paths(tmp));
        }
        self.launch(tmp, session).await
    }

    async fn launch(
        self,
        tmp: &TempDir,
        session: &mut Session,
    ) -> anyhow::Result<Arc<MeshRuntime>> {
        MeshRuntime::start(
            &self.config,
            self.function_calling,
            session,
            mesh_paths(tmp),
            self.options,
        )
        .await
    }

    #[cfg(unix)]
    pub(crate) async fn start(self) -> TestNodeHandle {
        let TestNodeAttempt {
            tmp,
            session,
            result,
        } = self.try_start().await;
        TestNodeHandle {
            runtime: result.unwrap(),
            session,
            tmp,
        }
    }
}

/// The `Routes` a route check reads, built from each of its parts.
#[cfg(unix)]
pub(crate) fn routes_over<'a>(
    transport: &'a Transport,
    rnsd: Option<&'a RnsdLanReader>,
    transitions: &'a InterfaceTransitions,
    book: &'a RouteBook,
) -> Routes<'a> {
    Routes {
        transport,
        rnsd,
        transitions,
        book,
    }
}

/// The RPC key a `FakeRnsd` holds and writes into the config it points a reader at.
#[cfg(unix)]
const FAKE_RNSD_KEY: [u8; 32] = [0x5a; 32];
#[cfg(unix)]
const RPC_CHALLENGE: &[u8] = b"#CHALLENGE#";
#[cfg(unix)]
const RPC_WELCOME: &[u8] = b"#WELCOME#";
#[cfg(unix)]
const RPC_DIGEST: &[u8] = b"{sha256}";

#[cfg(unix)]
fn rpc_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = i32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

#[cfg(unix)]
async fn recv_rpc_frame<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let mut payload = vec![0u8; usize::try_from(i32::from_be_bytes(header)).unwrap()];
    stream.read_exact(&mut payload).await?;
    Ok(payload)
}

#[cfg(unix)]
fn rpc_answer(message: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(&FAKE_RNSD_KEY).unwrap();
    mac.update(message);
    let mut out = RPC_DIGEST.to_vec();
    out.extend_from_slice(&mac.finalize().into_bytes());
    out
}

/// The request's verb and target: `("get", "path_table")`, `("drop", "path")`.
#[cfg(unix)]
fn rpc_verb(request: &Value) -> (String, String) {
    let map = request.as_map().unwrap();
    for (key, value) in map {
        let key = key.as_str().unwrap();
        if key == "get" || key == "drop" {
            return (key.to_string(), value.as_str().unwrap().to_string());
        }
    }
    panic!("no verb in {request:?}");
}

/// What `FakeRnsd::holding` answers `verb` with: a live one-hop row to each of `held`
/// over an interface its stats do not list, learned at `learned` or else at the read.
#[cfg(unix)]
fn holding_reply(
    held: &[AddressHash],
    learned: Option<SystemTime>,
    (verb, what): &(String, String),
) -> Value {
    match (verb.as_str(), what.as_str()) {
        ("get", "path_table") => {
            let learned = learned
                .unwrap_or_else(SystemTime::now)
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64();
            Value::Array(
                held.iter()
                    .map(|hash| {
                        map(vec![
                            ("hash", Value::Binary(hash.as_slice().to_vec())),
                            ("timestamp", Value::F64(learned)),
                            ("via", Value::Binary(vec![0x11; 16])),
                            ("hops", Value::from(1)),
                            ("expires", Value::F64(learned + 604_800.0)),
                            (
                                "interface",
                                Value::from("TCPInterface[Relay/127.0.0.1:4242]"),
                            ),
                        ])
                    })
                    .collect(),
            )
        }
        ("get", "interface_stats") => map(vec![("interfaces", Value::Array(Vec::new()))]),
        ("drop", "path") => Value::from(true),
        ("get", "first_hop_timeout") => Value::F64(6.05),
        _ => Value::Nil,
    }
}

/// A stand-in for rnsd's RPC listener: the CPython stdlib handshake, then one request
/// per connection answered with `reply`, the verbs kept in order.
#[cfg(unix)]
pub(crate) struct FakeRnsd {
    port: u16,
    asked: Arc<Mutex<Vec<(String, String)>>>,
    task: JoinHandle<()>,
}

#[cfg(unix)]
impl FakeRnsd {
    pub(crate) async fn start(
        reply: impl Fn(&(String, String)) -> Value + Send + Sync + 'static,
    ) -> Self {
        Self::serve(move |verb| Some(reply(verb))).await
    }

    /// `start` where a `None` reply holds the connection open and never answers.
    async fn serve(
        reply: impl Fn(&(String, String)) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let reply = Arc::new(reply);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, reply) = (log.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut message = RPC_DIGEST.to_vec();
                    message.extend_from_slice(&[0x42; 40]);
                    let mut challenge = RPC_CHALLENGE.to_vec();
                    challenge.extend_from_slice(&message);
                    stream.write_all(&rpc_frame(&challenge)).await.unwrap();
                    assert_eq!(
                        recv_rpc_frame(&mut stream).await.unwrap(),
                        rpc_answer(&message)
                    );
                    stream.write_all(&rpc_frame(RPC_WELCOME)).await.unwrap();
                    let theirs = recv_rpc_frame(&mut stream).await.unwrap();
                    let ours = rpc_answer(&theirs[RPC_CHALLENGE.len()..]);
                    stream.write_all(&rpc_frame(&ours)).await.unwrap();
                    assert_eq!(recv_rpc_frame(&mut stream).await.unwrap(), RPC_WELCOME);
                    let request = recv_rpc_frame(&mut stream).await.unwrap();
                    let request = rmpv::decode::read_value(&mut request.as_slice()).unwrap();
                    let verb = rpc_verb(&request);
                    log.lock().push(verb.clone());
                    let Some(reply) = reply(&verb) else {
                        std::future::pending::<()>().await;
                        return;
                    };
                    let mut packed = Vec::new();
                    rmpv::encode::write_value(&mut packed, &reply).unwrap();
                    stream.write_all(&rpc_frame(&packed)).await.unwrap();
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { port, asked, task }
    }

    /// A stand-in rnsd whose path table holds a live one-hop row to each of `held` at
    /// every read, over an interface its stats do not list.
    pub(crate) async fn holding(held: Vec<AddressHash>) -> Self {
        Self::start(move |verb| holding_reply(&held, None, verb)).await
    }

    /// `holding` with every row learned at `learned` rather than at the read, as rnsd
    /// keeps a row under the time it first learned it.
    pub(crate) async fn holding_learned_at(held: Vec<AddressHash>, learned: SystemTime) -> Self {
        Self::start(move |verb| holding_reply(&held, Some(learned), verb)).await
    }

    /// `holding` until `hang` is set; from then on every read of its path table is
    /// taken and never answered.
    pub(crate) async fn holding_until(held: Vec<AddressHash>, hang: Arc<AtomicBool>) -> Self {
        Self::serve(move |verb| {
            let read = verb.0 == "get" && verb.1 == "path_table";
            (!read || !hang.load(Ordering::Relaxed)).then(|| holding_reply(&held, None, verb))
        })
        .await
    }

    /// A stand-in rnsd that takes every read of its path table and never answers one.
    pub(crate) async fn hanging() -> Self {
        Self::serve(|(verb, what)| match (verb.as_str(), what.as_str()) {
            ("get", "path_table") => None,
            ("get", "interface_stats") => Some(map(vec![("interfaces", Value::Array(Vec::new()))])),
            ("drop", "path") => Some(Value::from(true)),
            ("get", "first_hop_timeout") => Some(Value::F64(6.05)),
            _ => Some(Value::Nil),
        })
        .await
    }

    pub(crate) fn asked(&self) -> Vec<(String, String)> {
        self.asked.lock().clone()
    }

    /// How many times rnsd's path table was read.
    pub(crate) fn path_table_reads(&self) -> usize {
        self.asked()
            .iter()
            .filter(|verb| *verb == &("get".to_string(), "path_table".to_string()))
            .count()
    }

    /// How many times rnsd was told to drop a path.
    pub(crate) fn drops(&self) -> usize {
        self.asked()
            .iter()
            .filter(|verb| *verb == &("drop".to_string(), "path".to_string()))
            .count()
    }

    /// An rnsd config dir under `tmp` that names this listener and its key, as a node's
    /// `NodeOptions::rnsd` takes it.
    pub(crate) fn locator(&self, tmp: &TempDir) -> RnsdLocator {
        let dir = tmp.path.join("rnsd");
        fs::create_dir_all(&dir).unwrap();
        let key: String = FAKE_RNSD_KEY
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        fs::write(
            dir.join("config"),
            format!(
                "[reticulum]\n  rpc_key = {key}\n  shared_instance_type = tcp\n  instance_control_port = {}\n",
                self.port
            ),
        )
        .unwrap();
        RnsdLocator {
            dir_override: Some(dir),
        }
    }

    pub(crate) fn reader(&self, tmp: &TempDir) -> RnsdLanReader {
        RnsdLanReader::new(self.locator(tmp), "default")
    }
}

#[cfg(unix)]
impl Drop for FakeRnsd {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A node whose shared instance is a `PeerStub` that announced, so the node holds its
/// own path to the stub, and whose local rnsd holds a path to `held` only. `held` and
/// `unheld` are filed from sightings that never go on the wire.
#[cfg(unix)]
pub(crate) struct RnsdHeldListing {
    pub(crate) node: TestNodeHandle,
    pub(crate) rnsd: FakeRnsd,
    pub(crate) stub: PeerStub,
    pub(crate) held: String,
    pub(crate) unheld: String,
    _rnsd_dir: TempDir,
}

#[cfg(unix)]
impl RnsdHeldListing {
    pub(crate) async fn start(tag: &str) -> Self {
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let sighting = |row: &str| derived_sighting(&format!("{tag}-{row}"), None);
        let rows = [sighting("held"), sighting("unheld")];
        let hash = |sighting: &PeerSighting| {
            AddressHash::new_from_hex_string(&sighting.destination_hash).unwrap()
        };
        let rnsd = FakeRnsd::holding(vec![hash(&rows[0])]).await;
        let rnsd_dir = TempDir::new(&format!("{tag}-rnsd"));
        let node = TestNode::new(tag)
            .config(rnsd_config(stub.port()))
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .start()
            .await;
        let peers = node.runtime.peers();
        stub.announce(Some("Stub")).await;
        stub.wait_to_be_filed(&peers, &stub.destination_hex()).await;
        let transport = node.runtime.transport_handle().await.unwrap();
        let to_stub = AddressHash::new_from_hex_string(&stub.destination_hex()).unwrap();
        assert!(
            transport.has_path(&to_stub).await,
            "the node holds its own path to the stub"
        );
        let now = SystemTime::now();
        let [held, unheld] = rows.map(|sighting| {
            let destination = sighting.destination_hash.clone();
            peers.observe(sighting, now);
            destination
        });
        Self {
            node,
            rnsd,
            stub,
            held,
            unheld,
            _rnsd_dir: rnsd_dir,
        }
    }
}

/// Two nodes joined through a relay that never replays an announce, each trusting the
/// other, A having filed B with its key. A is then started again on its own dirs beside
/// a stand-in rnsd that holds a path to B, so the restarted A knows B only from its peer
/// table and rnsd: its transport holds neither a path to B nor B's identity, and
/// nothing asks for them until A sends B something.
#[cfg(unix)]
pub(crate) struct RestartedBesideRnsd {
    pub(crate) a: StartedRuntime,
    pub(crate) to_b: String,
    slot_b: Arc<MeshSlot>,
    relay: TransportRelay,
    _b: StartedRuntime,
    _rnsd: FakeRnsd,
    _rnsd_dir: TempDir,
}

#[cfg(unix)]
impl RestartedBesideRnsd {
    pub(crate) async fn start(tag: &str) -> Self {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let mut a = started_runtime_on(&format!("{tag}-a"), relay.port).await;
        let b = started_runtime_on(&format!("{tag}-b"), relay.port).await;
        let to_a = a.runtime.current_destination_hash();
        let to_b = b.runtime.current_destination_hash();
        wait_for_peer(&a.runtime, &to_b).await;
        wait_for_peer(&b.runtime, &to_a).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        for (runtime, slot, to) in [(&a.runtime, &slot_a, &to_b), (&b.runtime, &slot_b, &to_a)] {
            runtime
                .trust()
                .trust_destination(
                    slot.as_ref(),
                    to,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
        }
        wait_for_peer(&a.runtime, &to_b).await;
        assert!(
            a.runtime
                .peers()
                .get(&to_b)
                .and_then(|peer| peer.verified_destination())
                .is_some(),
            "A filed B's key"
        );

        // The slot's stop writes the peer table the restarted A reads back.
        assert!(slot_a.stop().await.unwrap());
        let rnsd = FakeRnsd::holding(vec![AddressHash::new_from_hex_string(&to_b).unwrap()]).await;
        let rnsd_dir = TempDir::new(&format!("{tag}-rnsd"));
        a.runtime = TestNode::untagged()
            .rnsd_port(relay.port)
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .start_in(&a.tmp, &mut a.session)
            .await
            .unwrap();
        let restarted = Self {
            a,
            to_b,
            slot_b,
            relay,
            _b: b,
            _rnsd: rnsd,
            _rnsd_dir: rnsd_dir,
        };
        let hash = AddressHash::new_from_hex_string(&restarted.to_b).unwrap();
        let transport = restarted.a.runtime.transport_handle().await.unwrap();
        assert!(
            !transport.has_path(&hash).await,
            "the restarted A already holds its own path to B"
        );
        assert!(
            !restarted.a.knows_identity_of(&restarted.to_b).await,
            "the restarted A already holds B's identity"
        );
        restarted
    }

    pub(crate) async fn stop(self) {
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(self.a.runtime.clone()).unwrap();
        assert!(slot_a.stop().await.unwrap());
        assert!(self.slot_b.stop().await.unwrap());
        self.relay.stop().await;
    }
}

/// A node beside a stand-in rnsd that never answers a read of its path table, joined to
/// `stub` as its one relay and trusted peer, each trusting the other, and holding its
/// own path to the stub.
#[cfg(unix)]
pub(crate) struct BesideHungRnsd {
    pub(crate) node: TestNodeHandle,
    pub(crate) stub: PeerStub,
    _rnsd: FakeRnsd,
    _rnsd_dir: TempDir,
}

#[cfg(unix)]
impl BesideHungRnsd {
    pub(crate) async fn start(tag: &str) -> Self {
        let stub = PeerStub::listen(&format!("{tag}-peer"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let to = stub.destination_hex();
        let trusted = TrustList::default().destination(&to, &stub.identity_hex());
        let rnsd = FakeRnsd::hanging().await;
        let rnsd_dir = TempDir::new(&format!("{tag}-rnsd"));
        let node = TestNode::new(tag)
            .rnsd_port(stub.port())
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .prepare(move |paths| trusted.write(&paths.config_dir))
            .start()
            .await;
        stub.trust(
            &node.runtime.current_destination_hash(),
            node.runtime.fingerprint(),
        );
        stub.announce(None).await;
        stub.wait_to_be_filed(&node.runtime.peers(), &to).await;
        let transport = node.runtime.transport_handle().await.unwrap();
        assert!(
            transport
                .has_path(&AddressHash::new_from_hex_string(&to).unwrap())
                .await,
            "the node holds its own path to the peer"
        );
        Self {
            node,
            stub,
            _rnsd: rnsd,
            _rnsd_dir: rnsd_dir,
        }
    }

    pub(crate) async fn stop(self) {
        let slot = Arc::new(MeshSlot::default());
        slot.install(self.node.runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        self.stub.stop().await;
    }
}

/// One TCP client interface as rnsd's `interface_stats` lists it.
#[cfg(unix)]
pub(crate) fn rnsd_stat(name: &str, online: bool) -> Value {
    map(vec![
        ("name", Value::from(name)),
        ("short_name", Value::from("relay")),
        ("type", Value::from("TCPClientInterface")),
        ("status", Value::from(online)),
        ("rxb", Value::from(0)),
        ("txb", Value::from(0)),
    ])
}

/// What a `ScriptedAccess` answers with; until it is told, nothing at all.
#[cfg(unix)]
#[derive(Default)]
pub(crate) enum AccessScript {
    #[default]
    Silent,
    Answer(AccessOutcome),
    Refuse(RefusalCode),
}

/// Serves `/access` on a stub with whatever its script says, keeping each well-formed
/// request it was asked and refusing a malformed one `InvalidData`. A held stub answers
/// only once released, with the script in force by then.
#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ScriptedAccess {
    script: Mutex<AccessScript>,
    asked: Mutex<Vec<ValidAccess>>,
    held: AtomicBool,
    release: Notify,
}

#[cfg(unix)]
impl ScriptedAccess {
    pub(crate) fn answering(outcome: AccessOutcome) -> Arc<Self> {
        let access = Arc::new(Self::default());
        access.answer(outcome);
        access
    }

    pub(crate) fn set(&self, script: AccessScript) {
        *self.script.lock() = script;
    }

    pub(crate) fn answer(&self, outcome: AccessOutcome) {
        self.set(AccessScript::Answer(outcome));
    }

    pub(crate) fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }

    pub(crate) fn asked(&self) -> Vec<ValidAccess> {
        self.asked.lock().clone()
    }
}

#[cfg(unix)]
#[async_trait]
impl Handler for ScriptedAccess {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let Ok(access) = decode_access(&request.body) else {
            return Reply::Code(RefusalCode::InvalidData);
        };
        let id = access.id.clone();
        self.asked.lock().push(access);
        if self.held.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        match &*self.script.lock() {
            AccessScript::Silent => Reply::Silent,
            AccessScript::Answer(outcome) => Reply::Value(access_reply(&id, outcome)),
            AccessScript::Refuse(code) => Reply::Code(*code),
        }
    }
}

/// Serves `/fetch` on a stub, keeping every request body it heard. By default it answers
/// each request with the next queued reply, and not at all once none is left; one built
/// with `serving` answers as the serving half does for a single shared file and has no
/// queue to add to.
#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ScriptedFetch {
    script: FetchScript,
    heard: Mutex<Vec<Value>>,
}

#[cfg(unix)]
enum FetchScript {
    Queued(Mutex<VecDeque<Value>>),
    Serving { path: String, bytes: Vec<u8> },
}

#[cfg(unix)]
impl Default for FetchScript {
    fn default() -> Self {
        Self::Queued(Mutex::default())
    }
}

#[cfg(unix)]
impl ScriptedFetch {
    /// Answers `path` with `bytes` and every other path `not_shared`.
    pub(crate) fn serving(path: &str, bytes: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            script: FetchScript::Serving {
                path: path.to_string(),
                bytes: bytes.to_vec(),
            },
            heard: Mutex::default(),
        })
    }

    pub(crate) fn queue(&self, reply: Value) {
        match &self.script {
            FetchScript::Queued(replies) => replies.lock().push_back(reply),
            FetchScript::Serving { .. } => {
                panic!("a serving ScriptedFetch answers from its shared file, never from a queue")
            }
        }
    }

    pub(crate) fn heard(&self) -> Vec<Value> {
        self.heard.lock().clone()
    }
}

#[cfg(unix)]
#[async_trait]
impl Handler for ScriptedFetch {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let reply = match &self.script {
            FetchScript::Serving { path, bytes } => {
                Reply::Value(shared_file_reply(&request.body, path, bytes))
            }
            FetchScript::Queued(replies) => match replies.lock().pop_front() {
                Some(value) => Reply::Value(value),
                None => Reply::Silent,
            },
        };
        self.heard.lock().push(request.body);
        reply
    }
}

/// The `/fetch` reply to `body` from a peer sharing only `shared_path`, whose content is
/// `bytes`. Panics on a body without a path, which the node never sends.
#[cfg(unix)]
fn shared_file_reply(body: &Value, shared_path: &str, bytes: &[u8]) -> Value {
    let body = versioned_reader(body).unwrap();
    let path = body.get("path").and_then(Value::as_str).unwrap();
    let mut reply = vec![(Value::from("v"), Value::from(1u64))];
    if path == shared_path {
        let digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
        reply.extend([
            (Value::from("status"), Value::from("ok")),
            (Value::from("size"), Value::from(bytes.len() as u64)),
            (Value::from("sha256"), Value::Binary(digest.to_vec())),
            (Value::from("bytes"), Value::Binary(bytes.to_vec())),
        ]);
    } else {
        reply.push((Value::from("status"), Value::from("not_shared")));
    }
    Value::Map(reply)
}

/// An idle sink that keeps every note it is given, or refuses them all to stand in for
/// a full queue.
pub(crate) struct RecordingIdleSink {
    accept: bool,
    notes: Mutex<Vec<IdleNotify>>,
}

impl Default for RecordingIdleSink {
    fn default() -> Self {
        Self {
            accept: true,
            notes: Mutex::default(),
        }
    }
}

impl RecordingIdleSink {
    pub(crate) fn new(accept: bool) -> Arc<Self> {
        Arc::new(Self {
            accept,
            ..Self::default()
        })
    }

    pub(crate) fn notes(&self) -> MutexGuard<'_, Vec<IdleNotify>> {
        self.notes.lock()
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.notes
            .lock()
            .iter()
            .map(|note| note.text.plain())
            .collect()
    }
}

impl IdleSink for RecordingIdleSink {
    fn push(&self, note: IdleNotify) -> Result<(), IdleNotify> {
        if self.accept {
            self.notes.lock().push(note);
            Ok(())
        } else {
            Err(note)
        }
    }

    fn request_sync(&self) {}
}

/// A notification sink that keeps every rendered notification it is handed.
#[derive(Default)]
pub(crate) struct RecordingSink(Mutex<Vec<RenderedNotification>>);

impl RecordingSink {
    pub(crate) fn received(&self) -> MutexGuard<'_, Vec<RenderedNotification>> {
        self.0.lock()
    }

    /// The lines of every notification received, in arrival order.
    #[cfg(unix)]
    pub(crate) fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .iter()
            .flat_map(RenderedNotification::lines)
            .collect()
    }
}

impl NotificationSink for RecordingSink {
    fn notify(&self, rendered: RenderedNotification) {
        self.0.lock().push(rendered);
    }
}

/// `RawPeerMessage::fixture` as message `id` of `kind`, answering `in_reply_to` when
/// given, its words naming its id.
pub(crate) fn raw_message(kind: PeerKind, id: &str, in_reply_to: Option<&str>) -> RawPeerMessage {
    RawPeerMessage {
        content: format!("words of {id}"),
        message_id: id.to_string(),
        in_reply_to: in_reply_to.map(str::to_string),
        kind,
        ..RawPeerMessage::fixture()
    }
}

/// `raw_message` as it lands, through the sanitiser.
pub(crate) fn peer_message(kind: PeerKind, id: &str, in_reply_to: Option<&str>) -> PeerMessage {
    PeerMessage::new(raw_message(kind, id, in_reply_to))
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn t_epoch_counts_from_the_unix_epoch() {
        assert_eq!(t_epoch(0), UNIX_EPOCH);
        assert_eq!(t_epoch(1_000), UNIX_EPOCH + Duration::from_secs(1_000));
    }

    #[test]
    fn t_recent_counts_from_ten_thousand_seconds_ago() {
        let base = t_recent(0);
        let after = SystemTime::now();
        let latest = after - Duration::from_secs(10_000);
        assert!(base <= latest, "base {base:?} is later than {latest:?}");
        // The base is fixed at the first call anywhere in this process, possibly long
        // before this test started, so only a loose bound holds.
        let lag = latest.duration_since(base).unwrap();
        assert!(lag < Duration::from_secs(3_600), "base lags by {lag:?}");
        assert_eq!(t_recent(5), t_recent(0) + Duration::from_secs(5));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Every start and draw a `u16` can hold lands in the pool without overflowing.
    #[test]
    fn pool_port_stays_in_the_pool_and_wraps_at_its_end() {
        let span = pool_span();
        assert_eq!(pool_port(0, 0), CLOSED_PORT_POOL.start);
        assert_eq!(pool_port(span - 1, 0), CLOSED_PORT_POOL.end - 1);
        assert_eq!(pool_port(span - 1, 1), CLOSED_PORT_POOL.start);
        assert!(CLOSED_PORT_POOL.contains(&pool_port(u16::MAX, u16::MAX)));
        for start in [0, 1, span / 2, span - 1, span, u16::MAX] {
            for drawn in [0, 1, span - 1, span, u16::MAX] {
                assert!(CLOSED_PORT_POOL.contains(&pool_port(start, drawn)));
            }
        }
    }

    /// The counter hands out each draw below the span once and stops at the span.
    #[test]
    fn draw_counts_up_to_the_span_and_stops_there() {
        let drawn = AtomicU16::new(pool_span() - 1);
        assert_eq!(draw(&drawn), pool_span() - 1);
        assert_eq!(drawn.load(Ordering::Relaxed), pool_span());
        let past = std::panic::catch_unwind(|| draw(&drawn));
        assert!(past.is_err(), "a draw past the span panics");
        assert_eq!(drawn.load(Ordering::Relaxed), pool_span());
    }

    /// Neighbouring process ids start in both halves of the pool, never past its end.
    #[test]
    fn pool_start_spreads_process_ids_over_the_whole_pool() {
        let span = pool_span();
        for pid in [0, 1, u32::MAX] {
            assert!(pool_start(pid) < span, "pid {pid}");
        }
        let starts: Vec<u16> = (0..1000).map(pool_start).collect();
        assert!(starts.iter().all(|&start| start < span));
        assert!(starts.iter().any(|&start| start < span / 2));
        assert!(starts.iter().any(|&start| start >= span / 2));
    }

    /// Successive draws in one process are all in the pool and never repeat.
    #[tokio::test]
    async fn closed_port_hands_out_distinct_ports_from_the_pool() {
        let mut ports = Vec::new();
        for _ in 0..50 {
            ports.push(closed_port().await);
        }
        assert!(ports.iter().all(|port| CLOSED_PORT_POOL.contains(port)));
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), 50);
    }
}
