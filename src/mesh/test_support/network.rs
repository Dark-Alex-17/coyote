use crate::config::{MeshConfig, Session};
use crate::mesh::access::{
    AccessMessage, AccessOptions, ValidAccess, decode_access_message, validate_access,
};
use crate::mesh::announce::AnnounceAppData;
use crate::mesh::brief::Digest;
use crate::mesh::card::{
    BRANCH_MAX_CHARS, CardSource, DISPLAY_NAME_MAX_CHARS, OBJECTIVE_MAX_CHARS, REPO_NAME_MAX_CHARS,
    RequesterCard, StatusCard, TODO_GOAL_MAX_CHARS, build_card,
};
use crate::mesh::envoy::{ClosedQuestion, EnvoyJob, EnvoySink};
use crate::mesh::events::{MeshHookSink, MeshHooks, RecordingHookSink};
use crate::mesh::idle::{IdleNotify, IdleSink, NoticeOrigin};
use crate::mesh::invite::{
    self, AcceptOutcome, ConnectOutcome, ConnectTrust, InviteCode, ReplyCode, accept_reply,
};
use crate::mesh::invites::{InviteScope, InviteStore, NewInvite};
use crate::mesh::knock::{
    ChannelKnockSink, KNOCK_QUEUE_CAPACITY, KnockGate, KnockMessage, KnockSurface,
    decode_knock_message, drain_knocks,
};
use crate::mesh::knocks::KnockCache;
use crate::mesh::limits::PeerRefusal;
use crate::mesh::message::{
    PEER_WIRE_VERSION, PeerLxmf, PeerSendOptions, decode_peer_lxmf, from_request_body,
    received_reply,
};
use crate::mesh::node::{KnockOptions, MeshRuntime, MeshSlot, SHUTDOWN_GRACE};
use crate::mesh::notify::Source;
use crate::mesh::peers::{PeerSighting, PeerTable};
use crate::mesh::propagation::test_support::{FakeNode, stored_message};
use crate::mesh::propagation::{PropagationOptions, pn_announce_app_data};
use crate::mesh::propagation_fetch::InboundMessage;
use crate::mesh::request as link;
use crate::mesh::request::request_frame;
use crate::mesh::request::{
    ACCESS_PATH, AdmittedRequest, Dispatcher, FETCH_PATH, Handler, KNOCK_PATH, KnockEvent,
    KnockSink, LIST_PATH, MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH, STATUS_PATH,
};
use crate::mesh::request::{
    Admission, HANDLER_TIMEOUT, InboundRequest, LibraryHandler, Reply, RequestHandler,
};
use crate::mesh::request::{
    DEFAULT_LINK_TIMEOUT, Deadline, RequestOptions, SizeBranch, identify, open_link,
    request_on_link,
};
use crate::mesh::request::{Envelope, OriginName, PathHash, RequestId};
use crate::mesh::request::{RefusalCode, RequestError};
use crate::mesh::session_destination_name;
use crate::mesh::snapshot::{MeshSnapshot, RepoInfo, TurnState};
use crate::mesh::test_support::{
    Connector, INTEROP_TIMEOUT, LEGACY_LINK_MTU, Listener, MeshOn, POLL, TempDir, TestNode,
    TransportRelay, TrustList, map, mesh_paths, rnsd_config, snapshot_fixture, wait_for_peer,
    wait_until,
};
use crate::mesh::trust::{TrustChange, TrustRecord, TrustStore};
use crate::mesh::{decode_hex, destination_address, hex_lower, mesh_config_dir};
use crate::testing::{debug_snapshot, warn_snapshot};

use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use rmpv::Value;
use rns_transport::PacketContext;
use rns_transport::destination::link::{Link, LinkEvent, LinkEventData, LinkId};
use rns_transport::destination::request::ResponseFrame;
use rns_transport::destination::{DestinationDesc, DestinationName, SingleInputDestination};
use rns_transport::hash::AddressHash;
use rns_transport::identity::Identity;
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::identity_bridge::{to_core_identity, to_core_private_identity};
use rns_transport::iface::tcp_server::TcpServer;
use rns_transport::rand_core::OsRng;
use rns_transport::resource::{ResourceEvent, ResourceEventKind};
use rns_transport::transport::{AnnounceEvent, Transport};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

/// How a refusal names a peer nobody named: its short user and session hashes.
pub(crate) fn unnamed_who(identity: &str, destination: &str) -> String {
    format!(
        "{} / {}",
        identity[..8].to_ascii_lowercase(),
        destination[..8].to_ascii_lowercase()
    )
}

/// How long a dropped `Script::Hang` handler takes to go away; see `Abandoned`.
const ABANDON_DELAY: Duration = Duration::from_millis(250);
/// How long a request these tests never answer waits before it gives up.
pub(crate) const SHORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a request these tests answer with a `MAX_REQUEST_PAYLOAD_BYTES` resource waits.
/// The budget covers the whole Resource transfer the library assembles before the
/// receipt resolves. The 525-part random body takes under a second over loopback on an
/// idle machine and closer to two at a third of one core, and the receiver's window
/// shrinks on every part it judges late, so the budget is several times the slowest
/// transfer measured.
pub(crate) const TRANSFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Bytes of array header, request id and bin32 header around a response frame's body.
const RESPONSE_FRAME_OVERHEAD: usize = 24;
/// Bytes of array header, time, path hash and bin32 header around a request frame's body.
pub(crate) const REQUEST_FRAME_OVERHEAD: usize = 33;

pub(crate) fn link_deadline() -> Deadline {
    Deadline::after(DEFAULT_LINK_TIMEOUT)
}

pub(crate) fn fresh_destination_name() -> DestinationName {
    let instance_id = Session::default().ensure_mesh_instance_id().to_string();
    session_destination_name(&instance_id)
}

/// What the handler observed about one request, kept in plain data for assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) link_id: LinkId,
    pub(crate) request_id: RequestId,
    pub(crate) identity: Option<AddressHash>,
    /// The requester's instance as the dispatcher derived it; `None` when the recorder
    /// stands in for the dispatcher and nothing derived one.
    pub(crate) destination: Option<AddressHash>,
    pub(crate) path_hash: PathHash,
}

pub(crate) enum Script {
    Reply(Reply),
    /// Acknowledges whatever `/message` body arrives by its own id, as a node would.
    Acknowledge,
    Hang,
}

/// Counts hung handlers the server dropped, which is how it cancels them. The drop blocks
/// for `ABANDON_DELAY` first so a stop that returns without waiting for the drop is
/// caught: without the delay the drop is quicker than the rest of the teardown.
struct Abandoned<'a>(&'a AtomicUsize);

impl Drop for Abandoned<'_> {
    fn drop(&mut self) {
        std::thread::sleep(ABANDON_DELAY);
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Echoes the request body unless a scripted reply is queued; records every request and
/// every hung handler that was dropped.
#[derive(Default)]
pub(crate) struct Recorder {
    pub(crate) seen: Mutex<Vec<Seen>>,
    pub(crate) bodies: Mutex<Vec<Value>>,
    script: Mutex<VecDeque<Script>>,
    abandoned: AtomicUsize,
}

impl Recorder {
    pub(crate) fn queue(&self, script: Script) {
        self.script.lock().push_back(script);
    }

    pub(crate) fn seen_count(&self) -> usize {
        self.seen.lock().len()
    }

    pub(crate) fn abandoned_count(&self) -> usize {
        self.abandoned.load(Ordering::SeqCst)
    }

    pub(crate) fn last(&self) -> Seen {
        self.seen
            .lock()
            .last()
            .cloned()
            .expect("a request was seen")
    }

    /// The body of the last request, out of its envelope.
    pub(crate) fn last_body(&self) -> Value {
        self.bodies
            .lock()
            .last()
            .cloned()
            .expect("a request was seen")
    }

    /// The requests seen on `path`, with their bodies out of the envelope, oldest
    /// first.
    pub(crate) fn seen_on(&self, path: &str) -> Vec<(Seen, Value)> {
        let path = PathHash::of(path);
        let seen = self.seen.lock().clone();
        let bodies = self.bodies.lock().clone();
        seen.into_iter()
            .zip(bodies)
            .filter(|(seen, _)| seen.path_hash == path)
            .collect()
    }

    /// Every request seen off `path` is the status-card fetch that a message from a
    /// session the other node trusts prompts, at most once.
    pub(crate) fn assert_only_a_card_fetch_besides(&self, path: &str) {
        let path = PathHash::of(path);
        let others: Vec<PathHash> = self
            .seen
            .lock()
            .iter()
            .map(|seen| seen.path_hash)
            .filter(|hash| *hash != path)
            .collect();
        assert!(
            others.iter().all(|hash| *hash == PathHash::of(STATUS_PATH)) && others.len() <= 1,
            "requests besides the expected ones: {others:?}"
        );
    }

    async fn record(&self, seen: Seen, body: Value) -> Reply {
        self.seen.lock().push(seen);
        self.bodies.lock().push(body.clone());
        let next = self.script.lock().pop_front();
        match next {
            Some(Script::Reply(reply)) => reply,
            Some(Script::Acknowledge) => match from_request_body(&body) {
                Ok(peer) => Reply::Value(received_reply(&peer.id)),
                Err(_) => Reply::Code(RefusalCode::InvalidData),
            },
            Some(Script::Hang) => {
                let _abandoned = Abandoned(&self.abandoned);
                std::future::pending().await
            }
            None => Reply::Value(body),
        }
    }
}

/// In place of the dispatcher, the recorder sees raw bodies: it echoes the body out of
/// an envelope when the requester sent one and the bytes as they came otherwise.
#[async_trait]
impl RequestHandler for Recorder {
    fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
        Admission::Admit
    }

    async fn handle(&self, request: InboundRequest) -> Reply {
        let seen = Seen {
            link_id: request.link_id,
            request_id: request.request_id,
            identity: request.identity.map(|identity| identity.address_hash),
            destination: None,
            path_hash: request.path_hash,
        };
        let body = match Envelope::from_value(request.data.clone()) {
            Ok(envelope) => envelope.body,
            Err(_) => request.data,
        };
        self.record(seen, body).await
    }
}

/// The same recorder behind the dispatcher's seam, on whichever test path it is given.
#[async_trait]
impl Handler for Recorder {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let seen = Seen {
            link_id: request.link_id,
            request_id: request.request_id,
            identity: Some(request.identity.address_hash),
            destination: Some(request.destination_hash),
            path_hash: request.path_hash,
        };
        self.record(seen, request.body).await
    }
}

/// Never answers and never finishes, without the drop delay `Recorder` adds, for tests
/// that park many handlers at once.
#[derive(Default)]
pub(crate) struct Stall {
    pub(crate) entered: AtomicUsize,
}

#[async_trait]
impl RequestHandler for Stall {
    fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
        Admission::Admit
    }

    async fn handle(&self, _request: InboundRequest) -> Reply {
        self.entered.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}

#[derive(Default)]
pub(crate) struct SpySink {
    pub(crate) knocks: Mutex<Vec<KnockEvent>>,
}

impl SpySink {
    pub(crate) fn count(&self) -> usize {
        self.knocks.lock().len()
    }

    pub(crate) fn only(&self) -> (String, String, PathHash, Option<Value>) {
        let knocks = self.knocks.lock();
        assert_eq!(knocks.len(), 1, "exactly one knock");
        let knock = &knocks[0];
        (
            knock.identity_hash.clone(),
            knock.destination_hash.clone(),
            knock.path_hash,
            knock.data.clone(),
        )
    }

    pub(crate) fn only_name_hash(&self) -> String {
        let knocks = self.knocks.lock();
        assert_eq!(knocks.len(), 1, "exactly one knock");
        knocks[0].name_hash.clone()
    }
}

impl KnockSink for SpySink {
    fn knock(&self, knock: KnockEvent) {
        self.knocks.lock().push(knock);
    }
}

pub(crate) const TEST_PATH: &str = "/test";

/// Every path a `Responder` answers on: the node's own and the ones these tests ask
/// for by name. A path outside this list is never delivered to the handler, which is
/// what the unregistered-path tests rely on.
pub(crate) const TEST_PATHS: [&str; 13] = [
    KNOCK_PATH,
    STATUS_PATH,
    MESSAGE_PATH,
    LIST_PATH,
    FETCH_PATH,
    ACCESS_PATH,
    TEST_PATH,
    "/echo",
    "/big",
    "/slow",
    "/sync",
    "/who",
    "/card",
];

/// A `Listener` serving a fresh Coyote destination.
pub(crate) struct Responder {
    pub(crate) transport: Arc<Transport>,
    pub(crate) adapter: Arc<LibraryHandler>,
    pub(crate) dest: Arc<tokio::sync::Mutex<SingleInputDestination>>,
    pub(crate) desc: DestinationDesc,
    pub(crate) identity: TransportIdentity,
    iface: AddressHash,
    pub(crate) port: u16,
}

impl Responder {
    pub(crate) async fn listen(handler: Arc<dyn RequestHandler>, client_mtu: usize) -> Self {
        Self::listen_with_timeout(handler, client_mtu, HANDLER_TIMEOUT).await
    }

    /// `listen` with the handler bound by `handler_timeout` instead of `HANDLER_TIMEOUT`.
    pub(crate) async fn listen_with_timeout(
        handler: Arc<dyn RequestHandler>,
        client_mtu: usize,
        handler_timeout: Duration,
    ) -> Self {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let Listener {
            transport,
            adapter,
            dest,
            desc,
            iface,
            port,
        } = Listener::listen_with_timeout(
            handler,
            client_mtu,
            identity.clone(),
            fresh_destination_name(),
            &TEST_PATHS,
            handler_timeout,
        )
        .await;
        Self {
            transport,
            adapter,
            dest,
            desc,
            identity,
            iface,
            port,
        }
    }

    pub(crate) async fn announce(&self, app_data: Option<&[u8]>) {
        let packet = self.dest.lock().await.announce(OsRng, app_data).unwrap();
        self.transport.send_packet(packet).await;
    }

    /// Turns announce ingress control off on every interface of this transport, which
    /// on an interface this young would otherwise hold a second announce for minutes.
    pub(crate) async fn hear_every_announce(&self) {
        let manager = self.transport.iface_manager();
        let mut manager = manager.lock().await;
        for iface in manager.interface_hashes() {
            let mut config = manager.shared_config(&iface).cloned().unwrap_or_default();
            config.ingress_control = Some(false);
            manager.set_shared_config(iface, config);
        }
    }

    pub(crate) fn origin(&self) -> OriginName {
        OriginName::of(&self.desc.name)
    }

    /// `body` as this node sends it when it is the one requesting.
    pub(crate) fn envelope(&self, body: Value) -> Envelope {
        Envelope::new(self.origin(), body)
    }

    pub(crate) async fn stop(self) {
        self.stop_listening().await;
    }

    /// Stops this responder's listener without consuming it, so nothing answers for
    /// its destination any more.
    pub(crate) async fn stop_listening(&self) {
        self.transport
            .iface_manager()
            .lock()
            .await
            .stop_interface(self.iface);
    }
}

/// A `Connector` with no destination of its own; `origin` is the instance it claims
/// in every request.
pub(crate) struct Requester {
    pub(crate) transport: Arc<Transport>,
    pub(crate) identity: TransportIdentity,
    pub(crate) origin: OriginName,
    announces: broadcast::Receiver<AnnounceEvent>,
    pub(crate) iface: AddressHash,
    iface_task: JoinHandle<()>,
}

impl Requester {
    pub(crate) async fn connect(port: u16, mtu: usize) -> Self {
        let Connector {
            transport,
            identity,
            announces,
            iface,
            iface_task,
        } = Connector::connect(port, mtu).await;
        Self {
            transport,
            identity,
            origin: OriginName::of(&fresh_destination_name()),
            announces,
            iface,
            iface_task,
        }
    }

    /// Consumes announces until the one for `hash` arrives and returns its description,
    /// which is what a requester links to.
    pub(crate) async fn learn(&mut self, hash: &AddressHash) -> DestinationDesc {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, self.announces.recv())
                .await
                .expect("the requester must hear the responder's announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash == *hash {
                return desc;
            }
        }
    }

    pub(crate) fn envelope(&self, body: Value) -> Envelope {
        Envelope::new(self.origin, body)
    }

    /// Turns announce ingress control off on this requester's interface, which on an
    /// interface this young would otherwise hold a second announce for minutes.
    pub(crate) async fn hear_every_announce(&self) {
        let manager = self.transport.iface_manager();
        let mut manager = manager.lock().await;
        let mut config = manager
            .shared_config(&self.iface)
            .cloned()
            .unwrap_or_default();
        config.ingress_control = Some(false);
        manager.set_shared_config(self.iface, config);
    }

    pub(crate) async fn request(
        &self,
        desc: &DestinationDesc,
        path: &str,
        data: Value,
    ) -> Result<Value, RequestError> {
        link::request(
            &self.transport,
            &self.identity,
            desc,
            path,
            self.envelope(data),
            RequestOptions::default(),
        )
        .await
    }

    pub(crate) async fn stop(self) {
        // Bounded so a transport that stalls on the stop cannot hang the test.
        let _ = timeout(SHUTDOWN_GRACE, self.transport.stop_interface(self.iface)).await;
        self.iface_task.abort();
    }
}

/// A bare responder and requester joined over a legacy-MTU loopback link.
pub(crate) async fn pair(
    handler: Arc<dyn RequestHandler>,
) -> (Responder, Requester, DestinationDesc) {
    let responder = Responder::listen(handler, LEGACY_LINK_MTU).await;
    let mut requester = Requester::connect(responder.port, LEGACY_LINK_MTU).await;
    responder.announce(None).await;
    let desc = requester.learn(&responder.desc.address_hash).await;
    (responder, requester, desc)
}

pub(crate) fn identity_hex(requester: &Requester) -> String {
    requester
        .identity
        .as_identity()
        .address_hash
        .to_hex_string()
}

/// The requester's own instance, as the dispatcher derives it from the origin the
/// requester names and the identity it proves. This is what a trust list keys on.
pub(crate) fn requester_destination(requester: &Requester) -> AddressHash {
    destination_address(
        &requester.origin.0,
        &requester.identity.as_identity().address_hash,
    )
}

pub(crate) fn requester_destination_hex(requester: &Requester) -> String {
    requester_destination(requester).to_hex_string()
}

pub(crate) fn short_options() -> RequestOptions {
    RequestOptions {
        request_timeout: SHORT_REQUEST_TIMEOUT,
        ..RequestOptions::default()
    }
}

pub(crate) fn timed_out(path: &str) -> RequestError {
    timed_out_after(path, SHORT_REQUEST_TIMEOUT)
}

pub(crate) fn timed_out_after(path: &str, after: Duration) -> RequestError {
    RequestError::Timeout {
        path: path.to_string(),
        after,
    }
}

/// A link the requester has proven its identity on, as the responder sees it.
pub(crate) async fn identified_link(
    requester: &Requester,
    responder: &Responder,
    desc: &DestinationDesc,
) -> Arc<tokio::sync::Mutex<Link>> {
    let transport = &requester.transport;
    let link = open_link(transport, desc, TEST_PATH, link_deadline())
        .await
        .unwrap();
    identify(
        transport,
        &link,
        &requester.identity,
        TEST_PATH,
        link_deadline(),
    )
    .await
    .unwrap();
    let link_id = *link.lock().await.id();
    wait_for_identity(responder, link_id).await;
    link
}

/// Waits until the responder's transport has recorded the peer's identity on
/// `link_id`, which is where the library reads it from for every request.
pub(crate) async fn wait_for_identity(responder: &Responder, link_id: LinkId) {
    let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
    loop {
        if let Some(link) = responder.transport.find_in_link(&link_id).await
            && link.lock().await.identified_peer_identity().is_some()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the responder to record the identity"
        );
        sleep(POLL).await;
    }
}

/// One request over `link` from the requester's own instance, as `Requester::request`
/// sends it but without opening or identifying a link first.
pub(crate) async fn request_on(
    requester: &Requester,
    link: &Arc<tokio::sync::Mutex<Link>>,
    path: &str,
    data: Value,
    request_timeout: Duration,
) -> Result<Value, RequestError> {
    request_on_link(
        &requester.transport,
        link,
        path,
        requester.envelope(data).into_value(),
        request_timeout,
    )
    .await
}

/// The response payloads `events` carries once at least `n` have arrived. The receipt
/// resolves on the library's dispatch worker; the `LinkEvent::Data` for the same packet
/// is published a tick later on a broadcast channel, so a snapshot taken right after the
/// receipt can run ahead of it under load.
pub(crate) async fn awaited_response_payloads(
    events: &mut broadcast::Receiver<LinkEventData>,
    n: usize,
) -> Vec<Vec<u8>> {
    let mut payloads = response_payloads(events);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while payloads.len() < n && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        payloads.extend(response_payloads(events));
    }
    payloads
}

/// The response payloads `events` has carried so far, as the requester's transport
/// received them.
pub(crate) fn response_payloads(events: &mut broadcast::Receiver<LinkEventData>) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let LinkEvent::Data(payload) = event.event
            && payload.context() == PacketContext::Response
        {
            payloads.push(payload.as_slice().to_vec());
        }
    }
    payloads
}

/// Which way the library sent the one request made since `events` was subscribed, as
/// the library itself reports it: a request that travels as a Resource ends in one
/// of the sender-side resource events on the requester's transport, a request that
/// fits a packet raises none. Inbound resource events (a response arriving as a
/// Resource) are not sender-side and do not count. No wait is needed before reading:
/// the library publishes the sender-side event while it processes the proof, which
/// the single inbound worker dequeues before the response packet, so by the time the
/// request has returned the event is already in the channel.
pub(crate) fn request_went_as(events: &mut broadcast::Receiver<ResourceEvent>) -> SizeBranch {
    let mut outbound = false;
    loop {
        match events.try_recv() {
            Ok(event) => match event.kind {
                ResourceEventKind::OutboundComplete
                | ResourceEventKind::OutboundFailed
                | ResourceEventKind::OutboundRejected { .. }
                | ResourceEventKind::OutboundCancelled => outbound = true,
                _ => {}
            },
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
    if outbound {
        SizeBranch::Resource
    } else {
        SizeBranch::Packet
    }
}

pub(crate) fn assert_debug_logged(needle: &str) {
    let debugs = debug_snapshot();
    assert!(
        debugs.iter().any(|message| message.contains(needle)),
        "no debug message contains {needle:?}"
    );
}

/// Whether the requester logged sending `request_id` for `path` on `branch`: its own
/// record of the packet-or-resource choice, which the responder's handler never sees.
pub(crate) fn request_sent_as(request_id: RequestId, path: &str, branch: SizeBranch) -> bool {
    let branch = match branch {
        SizeBranch::Packet => "packet",
        SizeBranch::Resource => "resource",
    };
    let line = format!("Sending mesh request {request_id} for {path} as a {branch} (");
    debug_snapshot()
        .iter()
        .any(|message| message.starts_with(&line))
}

/// A body whose request frame, envelope included, encodes to exactly `target` bytes;
/// the bin header grows at 256 bytes so the search is over lengths rather than
/// arithmetic.
pub(crate) fn request_body_of_encoded_len(origin: OriginName, target: usize) -> Value {
    (0..target)
        .map(|n| Value::Binary(vec![0xab; n]))
        .find(|body| {
            let enveloped = Envelope::new(origin, body.clone()).into_value();
            request_frame("/echo", enveloped).encode().len() == target
        })
        .unwrap_or_else(|| panic!("no body encodes a {target}-byte request frame"))
}

pub(crate) fn response_body_of_encoded_len(target: usize) -> Value {
    (0..target)
        .map(|n| Value::Binary(vec![0xcd; n]))
        .find(|body| {
            ResponseFrame::new(RequestId::from([0; 16]), body.clone())
                .encode()
                .len()
                == target
        })
        .unwrap_or_else(|| panic!("no body encodes a {target}-byte response frame"))
}

/// Roughly what a peer card carries: enough to need a resource in either direction.
pub(crate) fn card() -> Value {
    Value::Map(vec![
        (Value::from("display_name"), Value::from("Alex Clarke")),
        (
            Value::from("session"),
            Value::from("mesh-transport-pairing-session"),
        ),
        (Value::from("objective"), Value::from("o".repeat(320))),
        (
            Value::from("state"),
            Value::Map(vec![
                (Value::from("phase"), Value::from("implementing")),
                (Value::from("tasks_done"), Value::from(7)),
                (Value::from("notes"), Value::from("n".repeat(160))),
            ]),
        ),
    ])
}

/// Sends a `/slow` request the responder is scripted to hang on, with
/// `SHORT_REQUEST_TIMEOUT`, and returns the in-flight request with what the responder
/// saw of it.
pub(crate) async fn hanging_request(
    requester: &Requester,
    recorder: &Recorder,
    desc: &DestinationDesc,
) -> (JoinHandle<Result<Value, RequestError>>, Seen) {
    hanging_request_on(requester, recorder, desc, "/slow", SHORT_REQUEST_TIMEOUT).await
}

/// `hanging_request` on `path` with `request_timeout`: `TRANSFER_REQUEST_TIMEOUT` when
/// the test goes on to answer the request as a resource, `SHORT_REQUEST_TIMEOUT` when
/// it never answers.
pub(crate) async fn hanging_request_on(
    requester: &Requester,
    recorder: &Recorder,
    desc: &DestinationDesc,
    path: &'static str,
    request_timeout: Duration,
) -> (JoinHandle<Result<Value, RequestError>>, Seen) {
    recorder.queue(Script::Hang);
    let before = recorder.seen_count();
    let transport = requester.transport.clone();
    let identity = requester.identity.clone();
    let origin = requester.origin;
    let desc = *desc;
    let in_flight = tokio::spawn(async move {
        link::request(
            &transport,
            &identity,
            &desc,
            path,
            Envelope::new(origin, Value::Nil),
            RequestOptions {
                request_timeout,
                ..RequestOptions::default()
            },
        )
        .await
    });
    wait_until("the responder to receive the hanging request", || {
        recorder.seen_count() > before
    })
    .await;
    (in_flight, recorder.last())
}

pub(crate) fn timed_out_slow_request() -> RequestError {
    timed_out_after("/slow", SHORT_REQUEST_TIMEOUT)
}

/// `answer_as_resource` for a `NodePair`: node B answers the request it `seen` from
/// node A, holding node A's interface manager across the send for the reason given
/// there.
pub(crate) async fn answer_pair_as_resource(pair: &NodePair, seen: &Seen, bytes: Vec<u8>) {
    let transport = pair.node_a.transport().await.unwrap();
    let manager = transport.iface_manager();
    let held = manager.lock().await;
    pair.responder
        .transport
        .send_response_resource(
            &seen.link_id,
            seen.request_id.to_bytes().to_vec(),
            bytes,
            None,
        )
        .await
        .unwrap();
    drop(held);
}

/// A response frame for `request_id` that encodes to one byte over `max`.
pub(crate) fn oversize_response(request_id: RequestId, body: Vec<u8>, max: usize) -> Vec<u8> {
    response_frame_of(request_id, body, max + 1)
}

/// A response frame for `request_id` that encodes to exactly `len` bytes.
pub(crate) fn response_frame_of(request_id: RequestId, body: Vec<u8>, len: usize) -> Vec<u8> {
    let bytes = ResponseFrame::new(request_id, Value::Binary(body)).encode();
    assert_eq!(bytes.len(), len);
    bytes
}

/// A response body that encodes one byte over `max` and compresses to a single
/// part: a repeating byte sequence rather than a constant, so a body reassembled out
/// of order would not compare equal. For the per-path bound only the assembled length
/// matters, and a one-part transfer keeps the window ladder, and the time it takes to
/// climb on a loaded machine, out of a test about that bound.
pub(crate) fn compressible_response_body(max: usize) -> Vec<u8> {
    compressible_body_framing_to(max + 1)
}

/// `compressible_response_body` for a response frame of exactly `len` bytes.
pub(crate) fn compressible_body_framing_to(len: usize) -> Vec<u8> {
    (0..=u8::MAX)
        .cycle()
        .take(len - RESPONSE_FRAME_OVERHEAD)
        .collect()
}

/// A started `MeshRuntime` (node A) connected to a bare responder (node B), so either
/// side can request from the other.
pub(crate) struct NodePair {
    pub(crate) responder: Responder,
    pub(crate) recorder_b: Arc<Recorder>,
    pub(crate) node_a: Arc<MeshRuntime>,
    pub(crate) recorder_a: Arc<Recorder>,
    pub(crate) a_desc: DestinationDesc,
    relay: Option<TransportRelay>,
    _tmp: TempDir,
}

impl NodePair {
    /// Node A with a recorder in place of the dispatcher `start` installs.
    pub(crate) async fn start(tag: &str) -> Self {
        let pair = Self::start_as_started(tag).await;
        pair.node_a.set_request_handler(pair.recorder_a.clone());
        pair
    }

    /// Node A exactly as `start` leaves it, serving through its own dispatcher.
    pub(crate) async fn start_as_started(tag: &str) -> Self {
        Self::start_with(tag, |_| {}, |_| TrustList::default()).await
    }

    /// `start_as_started` with node A's config adjusted by `configure` and its trust
    /// list built from the responder, written before the start that loads it.
    pub(crate) async fn start_with(
        tag: &str,
        configure: impl FnOnce(&mut MeshConfig),
        trust: impl FnOnce(&Responder) -> TrustList,
    ) -> Self {
        Self::start_joined(tag, &[], configure, trust).await
    }

    /// `start_with` with node A joined to a relay that dials the responder and every
    /// server on `ports`, so A reaches each of them through it.
    pub(crate) async fn start_via_relay(
        tag: &str,
        ports: &[u16],
        trust: impl FnOnce(&Responder) -> TrustList,
    ) -> Self {
        Self::start_joined(tag, ports, |_| {}, trust).await
    }

    async fn start_joined(
        tag: &str,
        ports: &[u16],
        configure: impl FnOnce(&mut MeshConfig),
        trust: impl FnOnce(&Responder) -> TrustList,
    ) -> Self {
        let recorder_b = Arc::new(Recorder::default());
        // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the responder matches it.
        let responder = Responder::listen(recorder_b.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut b_announces = responder.transport.recv_announces().await;
        let relay = if ports.is_empty() {
            None
        } else {
            let relay = TransportRelay::start().await;
            relay.dial(responder.port).await;
            for port in ports {
                relay.dial(*port).await;
            }
            Some(relay)
        };

        let tmp = TempDir::new(tag);
        let paths = mesh_paths(&tmp);
        trust(&responder).write(&paths.config_dir);
        let mut config = rnsd_config(relay.as_ref().map_or(responder.port, |relay| relay.port));
        configure(&mut config);
        let mut session = Session::default();
        let node_a = TestNode::untagged()
            .config(config)
            .start_in(&tmp, &mut session)
            .await
            .unwrap();
        let recorder_a = Arc::new(Recorder::default());
        let a_hash = node_a.destination_hash().await;
        let a_desc = loop {
            let event = timeout(INTEROP_TIMEOUT, b_announces.recv())
                .await
                .expect("node B must hear node A's start announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash.to_hex_string() == a_hash {
                break desc;
            }
        };
        Self {
            responder,
            recorder_b,
            node_a,
            recorder_a,
            a_desc,
            relay,
            _tmp: tmp,
        }
    }

    /// Announces node B so node A has a path to it, waiting until A files B as a peer.
    /// B counts as heard in A's run already, so the announce starts no background
    /// card fetch that would take one of B's scripted replies.
    /// After the announce the row alone is enough to link: A files it from a direct
    /// loopback announce its transport has already taken B's path from. A trust grant
    /// made later can still start a fetch; `test_support::wait_for_peer` waits one out.
    pub(crate) async fn introduce_b_to_a(&self) {
        let b_app_data = AnnounceAppData {
            version: 1,
            display_name: Some("Bea".to_string()),
        }
        .encode()
        .unwrap();
        let b_hash = self.responder.desc.address_hash.to_hex_string();
        self.node_a.card_cadence().note_heard(&b_hash);
        self.responder.announce(Some(&b_app_data)).await;
        let peers = self.node_a.peers();
        wait_until("node A to file node B as a peer", || {
            peers
                .snapshot()
                .iter()
                .any(|peer| peer.destination_hash == b_hash)
        })
        .await;
    }

    /// Node A's trust records less the grant its start seeds for its own identity.
    pub(crate) fn trust_records_of_others(&self) -> Vec<TrustRecord> {
        let own = self.node_a.fingerprint();
        self.node_a
            .trust()
            .records()
            .into_iter()
            .filter(|record| record.hash != own)
            .collect()
    }

    /// Node B asks node A for its status card as `identity`, sending `body`.
    pub(crate) async fn status_of_a(
        &self,
        identity: &TransportIdentity,
        body: Value,
    ) -> StatusCard {
        let reply = link::request(
            &self.responder.transport,
            identity,
            &self.a_desc,
            STATUS_PATH,
            self.responder.envelope(body),
            RequestOptions::default(),
        )
        .await
        .unwrap();
        StatusCard::from_value(&reply).unwrap()
    }

    /// Node B asks node A's `path` as itself.
    pub(crate) async fn b_asks_a(&self, path: &str, body: Value, options: RequestOptions) -> Value {
        self.b_asks_destination(&self.a_desc, path, body, options)
            .await
    }

    /// Node B asks `path` of `desc`, a destination of node A's other than the one it
    /// started as, the way `b_asks_a` asks the original.
    pub(crate) async fn b_asks_destination(
        &self,
        desc: &DestinationDesc,
        path: &str,
        body: Value,
        options: RequestOptions,
    ) -> Value {
        link::request(
            &self.responder.transport,
            &self.responder.identity,
            desc,
            path,
            self.responder.envelope(body),
            options,
        )
        .await
        .unwrap()
    }

    /// Node B's transport asks node A's `path` proving `identity` instead of B's own,
    /// the way `status_of_a` does: a second peer behind the same link endpoint.
    pub(crate) async fn asks_a_as(
        &self,
        identity: &TransportIdentity,
        path: &str,
        body: Value,
        options: RequestOptions,
    ) -> Value {
        link::request(
            &self.responder.transport,
            identity,
            &self.a_desc,
            path,
            self.responder.envelope(body),
            options,
        )
        .await
        .unwrap()
    }

    /// Stops node A through a slot, the way the REPL does, and returns how long it took.
    pub(crate) async fn stop_node_a(self) -> Duration {
        let slot = Arc::new(MeshSlot::default());
        slot.install(self.node_a).unwrap();
        let stopping = Instant::now();
        assert!(slot.stop().await.unwrap());
        let stopped_in = stopping.elapsed();
        self.responder.stop().await;
        stopped_in
    }

    /// Takes node B off the network while node A, and anything else A joined, stays
    /// up: B's listener stops and the relay, if A joined one, forgets its path to B, so
    /// nothing answers for B any more.
    pub(crate) async fn stop_b(&self) {
        self.responder.stop_listening().await;
        if let Some(relay) = &self.relay {
            relay
                .expire_path(&self.responder.desc.address_hash.to_hex_string())
                .await;
        }
    }

    /// Node A's config dir, where its global share list lives.
    pub(crate) fn config_dir_a(&self) -> PathBuf {
        mesh_paths(&self._tmp).config_dir
    }
}

/// A `NodePair` with each side holding what the invite verbs work on: node A its slot
/// and invite store, node B the real dispatcher over its own trust list in front of
/// `recorder_b`, a peer table holding node A's announce and a bare slot for messages
/// fetched off a propagation node.
pub(crate) struct InvitePair {
    pub(crate) pair: NodePair,
    pub(crate) slot_a: Arc<MeshSlot>,
    pub(crate) invites_a: InviteStore,
    pub(crate) trust_b: Arc<TrustStore>,
    pub(crate) mesh_b: MeshOn,
    pub(crate) slot_b: Arc<MeshSlot>,
    _b_tmp: TempDir,
}

impl InvitePair {
    /// `pair` before any invite: node B trusts nobody and node A has filed B.
    pub(crate) async fn over(pair: NodePair, tag: &str) -> Self {
        let (trust_b, b_tmp) = TrustList::default().open(&format!("{tag}-b"));
        let dispatcher = Dispatcher::new(trust_b.clone(), Arc::new(SpySink::default()));
        dispatcher
            .register(MESSAGE_PATH, pair.recorder_b.clone())
            .unwrap();
        pair.responder.adapter.set_handler(Arc::new(dispatcher));
        let peers_b = PeerTable::load(b_tmp.path.join("peers.json"), SystemTime::now()).unwrap();
        peers_b.observe(
            PeerSighting {
                destination_hash: pair.a_desc.address_hash.to_hex_string(),
                identity_hash: pair.a_desc.identity.address_hash.to_hex_string(),
                name_hash: hex_lower(pair.a_desc.name.as_name_hash_slice()),
                public_key: None,
                display_name: Some("Ada".to_string()),
                protocol_version: 1,
            },
            SystemTime::now(),
        );
        pair.introduce_b_to_a().await;
        let (slot_a, _idle) = installed_slot(&pair);
        let invites_a = InviteStore::new(pair.node_a.cache_dir());
        Self {
            pair,
            slot_a,
            invites_a,
            trust_b,
            mesh_b: MeshOn(Arc::new(peers_b), Mutex::new(Vec::new())),
            slot_b: Arc::new(MeshSlot::default()),
            _b_tmp: b_tmp,
        }
    }

    pub(crate) fn own_a(&self) -> [u8; 16] {
        decode_hex(&self.pair.node_a.current_destination_hash())
            .unwrap()
            .try_into()
            .unwrap()
    }

    pub(crate) fn own_b(&self) -> [u8; 16] {
        self.pair
            .responder
            .desc
            .address_hash
            .as_slice()
            .try_into()
            .unwrap()
    }

    /// Node A makes a session invite, as `.mesh invite` does.
    pub(crate) fn mint(&self, uses: u32, lifetime: Duration, now: SystemTime) -> InviteCode {
        let invite = NewInvite {
            scope: InviteScope::Session,
            lifetime,
            uses,
            label: None,
        };
        self.invites_a.create(self.own_a(), invite, now).unwrap()
    }

    /// Node B answers `invite` with the session scope.
    pub(crate) fn connect(&self, invite: &InviteCode, now: SystemTime) -> Result<ConnectOutcome> {
        invite::connect(
            &self.trust_b,
            &self.mesh_b,
            &self.own_b(),
            invite,
            InviteScope::Session,
            now,
        )
    }

    /// Node A enters `reply`, as `.mesh invite accept` does.
    pub(crate) fn accept(&self, reply: &ReplyCode, now: SystemTime) -> Result<AcceptOutcome> {
        accept_reply(
            &self.invites_a,
            &self.pair.node_a.trust(),
            self.slot_a.as_ref(),
            &self.own_a(),
            reply,
            now,
        )
    }

    /// Node A mints a one-use invite, node B connects to it and A accepts B's reply,
    /// each trusting the other's session; returns once A can link to B.
    async fn meet(&self) {
        let now = SystemTime::now();
        let invite = self.mint(1, Duration::from_secs(3600), now);
        let connected = self.connect(&invite, now).unwrap();
        let ConnectTrust::Session(trusted) = &connected.trusted else {
            panic!("not a session trust: {:?}", connected.trusted);
        };
        assert_eq!(
            trusted.destination_hash,
            self.pair.a_desc.address_hash.to_hex_string()
        );
        assert_eq!(trusted.change, TrustChange::Added);
        let b_instance = self.pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(
            self.accept(&connected.reply, now).unwrap(),
            AcceptOutcome::Trusted {
                scope: InviteScope::Session,
                destination_hash: b_instance.clone(),
                identity_hash: self
                    .pair
                    .responder
                    .desc
                    .identity
                    .address_hash
                    .to_hex_string(),
                change: TrustChange::Added,
                label: None,
            }
        );
        wait_for_peer(&self.pair.node_a, &b_instance).await;
    }
}

/// Two sessions that have met through an invite over a direct link.
pub(crate) async fn invite_pair(tag: &str) -> InvitePair {
    let rig = InvitePair::over(NodePair::start_as_started(tag).await, tag).await;
    rig.meet().await;
    rig
}

/// `invite_pair` on `pair_with_propagation_node`.
pub(crate) async fn invite_pair_via_propagation(tag: &str) -> (InvitePair, FakeNode) {
    let (pair, node) = pair_with_propagation_node(tag).await;
    let rig = InvitePair::over(pair, tag).await;
    rig.meet().await;
    (rig, node)
}

/// The library's warning that it refused a request advertisement on `link_id`, if it
/// has. The link id renders the way `AddressHash`'s `Display` does, between slashes.
pub(crate) fn library_request_refusal_on(link_id: LinkId) -> Option<String> {
    let opening = format!("reject_request_advertisement link={link_id} hash=");
    warn_snapshot()
        .into_iter()
        .find(|line| line.contains(&opening))
}

/// Whether the library has refused a request advertisement on `link_id` one byte over
/// the destination's cap. The advertisement's hash sits between the link and the
/// sizes, and the transfer size depends on compression, so only the data size and the
/// limit are matched. The library warns on a link's first refusal; that line ends with
/// the limit followed by `rejected=1`.
pub(crate) fn library_refused_oversize_request(link_id: LinkId) -> bool {
    let sizes = format!("data_size={} transfer_size=", MAX_REQUEST_PAYLOAD_BYTES + 1);
    let limit = format!(" limit={MAX_REQUEST_PAYLOAD_BYTES} rejected=1");
    library_request_refusal_on(link_id)
        .is_some_and(|line| line.contains(&sizes) && line.ends_with(&limit))
}

/// Records every line the gate surfaces.
#[derive(Default)]
pub(crate) struct RecordingSurface {
    notes: Mutex<Vec<IdleNotify>>,
}

impl RecordingSurface {
    pub(crate) fn count(&self) -> usize {
        self.notes.lock().len()
    }

    pub(crate) fn only(&self) -> (Source, NoticeOrigin, String) {
        let notes = self.notes.lock();
        assert_eq!(notes.len(), 1, "exactly one surfaced line");
        (
            notes[0].source,
            notes[0].origin.clone(),
            notes[0].text.plain(),
        )
    }
}

impl KnockSurface for RecordingSurface {
    fn surface(&self, note: IdleNotify) -> bool {
        self.notes.lock().push(note);
        true
    }
}

/// The knock path as `MeshRuntime::start` wires it, in front of `responder`: the real
/// dispatcher over `list`, a bounded channel, a drain task and a gate surfacing into
/// `surface`.
pub(crate) struct KnockRig {
    pub(crate) gate: Arc<KnockGate>,
    pub(crate) cancel: CancellationToken,
    _tmp: TempDir,
}

pub(crate) fn knock_rig(
    responder: &Responder,
    list: &TrustList,
    tag: &str,
    surface: Weak<dyn KnockSurface>,
) -> KnockRig {
    let (trust, tmp) = list.open(tag);
    let (sink, rx) = ChannelKnockSink::new(KNOCK_QUEUE_CAPACITY);
    responder
        .adapter
        .set_handler(Arc::new(Dispatcher::new(trust.clone(), sink)));
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
    let gate = Arc::new(KnockGate::new(
        trust,
        peers,
        KnockCache::new(&tmp.path, 24),
        MeshHooks::default(),
    ));
    gate.attach(surface);
    let cancel = CancellationToken::new();
    tokio::spawn(drain_knocks(rx, gate.clone(), cancel.clone()));
    KnockRig {
        gate,
        cancel,
        _tmp: tmp,
    }
}

/// `short_knock_options` with the fallback's window shortened too: a post the node
/// accepts spends the whole window waiting, and loopback needs far less of it.
pub(crate) fn fallback_knock_options() -> KnockOptions {
    KnockOptions {
        request: short_options(),
        propagation: PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..Default::default()
        },
    }
}

/// A destination nobody serves and node A has never heard announced.
pub(crate) fn ghost_destination() -> (TransportIdentity, DestinationDesc) {
    let identity = TransportIdentity::new_from_rand(OsRng);
    let desc =
        SingleInputDestination::new(identity.clone(), session_destination_name("ghost")).desc;
    (identity, desc)
}

/// A `NodePair` whose node A is also joined to a fake propagation node, announced
/// with a zero stamp cost and already filed by A, so an unreachable knock has
/// somewhere to fall back to.
pub(crate) async fn pair_with_propagation_node(tag: &str) -> (NodePair, FakeNode) {
    pair_with_propagation_node_trusting(tag, |_| TrustList::default()).await
}

/// `pair_with_propagation_node` with node A's trust list built from the responder.
pub(crate) async fn pair_with_propagation_node_trusting(
    tag: &str,
    trust: impl FnOnce(&Responder) -> TrustList,
) -> (NodePair, FakeNode) {
    let node = FakeNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
    let pair = NodePair::start_via_relay(tag, &[node.port], trust).await;
    node.announce(&pn_announce_app_data(true, 0, 256)).await;
    let table = pair.node_a.propagation_nodes();
    wait_until("node A to learn the propagation node", || {
        table.select().is_ok()
    })
    .await;
    (pair, node)
}

/// The knock the fake node was handed, read as `ghost`'s node would read it off a
/// fetch: decrypted with the ghost's key, checked against `knocker`'s signature and
/// then decoded as the fetch path decodes it.
pub(crate) fn stored_knock(
    bytes: &[u8],
    ghost: &TransportIdentity,
    knocker: &Identity,
) -> KnockMessage {
    let wire = stored_message(bytes, &to_core_private_identity(ghost));
    assert_eq!(wire.verify(&to_core_identity(knocker)), Ok(true));
    decode_knock_message(&InboundMessage {
        transient_id: [0u8; 32],
        message_id: [0u8; 32],
        source_identity_hash: knocker.address_hash.to_hex_string(),
        source_delivery_hash: String::new(),
        timestamp: wire.payload.timestamp,
        title: wire.payload.title.map(|bytes| bytes.into_vec()),
        content: wire.payload.content.map(|bytes| bytes.into_vec()),
        fields: wire.payload.fields,
        raw_fields: None,
        stamp_value: None,
    })
}

/// `fallback_knock_options` for an access request.
pub(crate) fn fallback_access_options() -> AccessOptions {
    AccessOptions {
        request: short_options(),
        propagation: PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..Default::default()
        },
    }
}

pub(crate) fn access_request(id: &str, paths: &[&str], reason: &str) -> ValidAccess {
    validate_access(
        id,
        paths.iter().map(|path| (*path).to_string()).collect(),
        reason,
    )
    .unwrap()
}

/// The access request the fake node was handed, read as `ghost`'s node would read it
/// off a fetch: decrypted with the ghost's key, checked against `requester`'s
/// signature and then decoded as the fetch path decodes it.
pub(crate) fn stored_access(
    bytes: &[u8],
    ghost: &TransportIdentity,
    requester: &Identity,
) -> AccessMessage {
    let wire = stored_message(bytes, &to_core_private_identity(ghost));
    assert_eq!(wire.verify(&to_core_identity(requester)), Ok(true));
    decode_access_message(&InboundMessage {
        transient_id: [0u8; 32],
        message_id: [0u8; 32],
        source_identity_hash: requester.address_hash.to_hex_string(),
        source_delivery_hash: String::new(),
        timestamp: wire.payload.timestamp,
        title: wire.payload.title.map(|bytes| bytes.into_vec()),
        content: wire.payload.content.map(|bytes| bytes.into_vec()),
        fields: wire.payload.fields,
        raw_fields: None,
        stamp_value: None,
    })
}

/// A `CardSource` of plain data, standing in for the slot behind a status provider.
#[derive(Default)]
pub(crate) struct FixtureSource {
    pub(crate) snapshot: Option<MeshSnapshot>,
    pub(crate) objective_override: Option<String>,
    pub(crate) display_name: Option<String>,
}

impl FixtureSource {
    /// Distinctive literals in every field the card carries, so a byte scan of a
    /// refusal can prove none of them left the node.
    pub(crate) fn secretive() -> Self {
        let mut snapshot = snapshot_fixture();
        snapshot.objective = Some("OBJ-SECRET-7".into());
        snapshot.repo = Some(RepoInfo {
            root: PathBuf::from("/home/u/REPO-SECRET-8"),
            branch: Some("main".into()),
        });
        Self {
            snapshot: Some(snapshot),
            objective_override: None,
            display_name: Some("Zed Quill".into()),
        }
    }

    /// Every text field at its cap once sanitised, so the card is as large as it gets.
    pub(crate) fn maximal() -> Self {
        let mut snapshot = snapshot_fixture();
        snapshot.objective = Some("o".repeat(OBJECTIVE_MAX_CHARS + 50));
        snapshot.state = TurnState::working_now();
        snapshot.repo = Some(RepoInfo {
            root: PathBuf::from("/r").join("r".repeat(REPO_NAME_MAX_CHARS + 50)),
            branch: Some("b".repeat(BRANCH_MAX_CHARS + 50)),
        });
        snapshot.todo.goal = "g".repeat(TODO_GOAL_MAX_CHARS + 50);
        snapshot.todo.add("one", None).unwrap();
        Self {
            snapshot: Some(snapshot),
            objective_override: None,
            display_name: Some("n".repeat(DISPLAY_NAME_MAX_CHARS + 50)),
        }
    }

    /// The card the provider is expected to serve from this source as of `now`.
    pub(crate) fn card(&self, now: SystemTime) -> StatusCard {
        build_card(
            self.snapshot.as_ref(),
            self.objective_override.as_deref(),
            None,
            self.display_name.as_deref(),
            None,
            &[],
            now,
        )
    }
}

impl CardSource for FixtureSource {
    fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
        self.snapshot.clone().map(Arc::new)
    }

    fn objective_override(&self) -> Option<Arc<String>> {
        self.objective_override.clone().map(Arc::new)
    }

    fn digest(&self) -> Option<Arc<Digest>> {
        None
    }

    fn display_name(&self) -> Option<String> {
        self.display_name.clone()
    }

    fn about(&self) -> Option<String> {
        None
    }

    fn person_name(&self) -> Option<String> {
        None
    }

    fn shared_session(&self) -> Option<String> {
        None
    }

    fn view(&self, _requester: Option<&crate::mesh::card::Requester>) -> RequesterCard {
        RequesterCard {
            caps: Vec::new(),
            extra_fields: Vec::new(),
        }
    }
}

/// The parts of a card that do not depend on when it was served.
pub(crate) fn timeless(mut card: StatusCard) -> StatusCard {
    card.served_at_secs = 0;
    card.snapshot_age_secs = None;
    card
}

/// Node A's trust list with node B's own instance on it, which is what B's requests
/// derive to when B asks as itself, and what A's sends to B check.
pub(crate) fn trusting_b(responder: &Responder) -> TrustList {
    TrustList::default().destination(
        &responder.desc.address_hash.to_hex_string(),
        &responder.desc.identity.address_hash.to_hex_string(),
    )
}

/// An idle sink that keeps every line it is given.
#[derive(Default)]
pub(crate) struct RecordingIdle(pub(crate) Mutex<Vec<IdleNotify>>);

impl IdleSink for RecordingIdle {
    fn push(&self, note: IdleNotify) -> Result<(), IdleNotify> {
        self.0.lock().push(note);
        Ok(())
    }

    fn request_sync(&self) {}
}

/// Node A installed into a slot with a recording idle sink in front of it.
pub(crate) fn installed_slot(pair: &NodePair) -> (Arc<MeshSlot>, Arc<RecordingIdle>) {
    let slot = Arc::new(MeshSlot::default());
    let idle = Arc::new(RecordingIdle::default());
    slot.set_idle(idle.clone() as Arc<dyn IdleSink>);
    slot.install(pair.node_a.clone()).unwrap();
    (slot, idle)
}

/// `short_options` for the direct attempt and a short fallback window, as
/// `fallback_knock_options` shortens a knock's.
pub(crate) fn peer_send_options() -> PeerSendOptions {
    PeerSendOptions {
        request: short_options(),
        propagation: PropagationOptions {
            reject_window: Duration::from_millis(300),
            ..Default::default()
        },
        store_and_forward: true,
    }
}

/// The peer message the fake node was handed, read as `recipient` would read it off
/// a fetch: decrypted with its key, checked against `sender`'s signature and decoded
/// as the fetch path decodes it.
pub(crate) fn stored_peer(
    bytes: &[u8],
    recipient: &TransportIdentity,
    sender: &Identity,
) -> PeerLxmf {
    decode_peer_lxmf(&stored_inbound(bytes, recipient, sender))
}

/// The message the fake node was handed, as `recipient`'s fetch hands it to its sinks:
/// decrypted with its key and checked against `sender`'s signature.
pub(crate) fn stored_inbound(
    bytes: &[u8],
    recipient: &TransportIdentity,
    sender: &Identity,
) -> InboundMessage {
    let wire = stored_message(bytes, &to_core_private_identity(recipient));
    assert_eq!(wire.verify(&to_core_identity(sender)), Ok(true));
    InboundMessage {
        transient_id: [0u8; 32],
        message_id: [0u8; 32],
        source_identity_hash: sender.address_hash.to_hex_string(),
        source_delivery_hash: String::new(),
        timestamp: wire.payload.timestamp,
        title: wire.payload.title.map(|bytes| bytes.into_vec()),
        content: wire.payload.content.map(|bytes| bytes.into_vec()),
        fields: wire.payload.fields,
        raw_fields: None,
        stamp_value: None,
    }
}

/// An envoy that takes everything and counts what it was offered.
#[derive(Default)]
pub(crate) struct CountingEnvoy(pub(crate) AtomicUsize);

impl EnvoySink for CountingEnvoy {
    fn accept(&self, _job: EnvoyJob) -> Result<(), PeerRefusal> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn answer_closed(&self, closed: ClosedQuestion, _text: &str) -> Result<(), ClosedQuestion> {
        Err(closed)
    }

    fn holds(&self, _id: &str) -> bool {
        false
    }

    fn interrupt(&self) {}
}

/// Node A's global share list allows `docs/**`, and its slot publishes a fresh
/// workspace as the share root with `docs/` empty and `src/x.rs` outside every allow.
pub(crate) fn share_docs_from_a(pair: &NodePair, slot: &MeshSlot, tag: &str) -> TempDir {
    let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
    fs::create_dir_all(shares.parent().unwrap()).unwrap();
    fs::write(shares, "version: 1\nallow:\n- pattern: 'docs/**'\n").unwrap();
    let workspace = TempDir::new(tag);
    fs::create_dir_all(workspace.path.join("docs")).unwrap();
    fs::create_dir_all(workspace.path.join("src")).unwrap();
    fs::write(workspace.path.join("src").join("x.rs"), b"fn main() {}\n").unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.cwd = workspace.path.clone();
    slot.publish(snapshot);
    workspace
}

pub(crate) fn fetch_body(path: &str, if_sha256: Option<[u8; 32]>) -> Value {
    map(vec![
        ("v", Value::from(PEER_WIRE_VERSION)),
        ("path", Value::from(path)),
        (
            "if_sha256",
            if_sha256.map_or(Value::Nil, |hash| Value::Binary(hash.to_vec())),
        ),
    ])
}

pub(crate) fn wire_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_map()
        .unwrap()
        .iter()
        .find(|(name, _)| name.as_str() == Some(key))
        .map(|(_, value)| value)
}

pub(crate) fn wire_status(value: &Value) -> &str {
    wire_field(value, "status").and_then(Value::as_str).unwrap()
}

/// Node B asks node A's `path` as itself.
pub(crate) async fn b_asks_a(
    pair: &NodePair,
    path: &str,
    body: Value,
    options: RequestOptions,
) -> Value {
    pair.b_asks_a(path, body, options).await
}

pub(crate) fn access_body(id: &str, paths: &[&str], reason: &str) -> Value {
    map(vec![
        ("v", Value::from(PEER_WIRE_VERSION)),
        ("id", Value::from(id)),
        (
            "paths",
            Value::Array(paths.iter().map(|path| Value::from(*path)).collect()),
        ),
        ("reason", Value::from(reason)),
    ])
}

/// The hook sink on both the node and its slot, since admission fires from the slot
/// and a served fetch from the node.
pub(crate) fn hook_sink_for(pair: &NodePair, slot: &MeshSlot) -> Arc<RecordingHookSink> {
    let sink = RecordingHookSink::attach(pair.node_a.hooks());
    slot.hooks().set(sink.clone() as Arc<dyn MeshHookSink>);
    sink
}
