mod announces;
mod brief_board;
mod delivery;
mod envoy_delivery;
mod interfaces;
mod names;
mod route_hooks;
mod runtime;
mod slot;
mod tasks;
// Tests that start a runtime are unix-only: they run on the loopback fixtures under
// `test_support`, which have only been run on unix so far.
#[cfg(test)]
mod tests;
mod watcher;

#[cfg(test)]
use announces::{
    AnnounceFiler, AnnouncedDestination, DISCOVERED_FIRES_PER_SEC, DiscoveredThrottle,
    record_announce,
};
pub(crate) use announces::{FailedContact, LastFailure};
use announces::{
    LastFailures, announce_destination, announce_periodically, note_recently_seen, note_return,
    note_version_refusal, receive_announces, refuse_incompatible_peer,
};
#[cfg(all(test, unix))]
pub(crate) use announces::{delay_next_announce_of, fail_next_announce_of};
use brief_board::BriefBoard;
#[cfg(all(test, unix))]
pub(crate) use delivery::DRAINED_ON_ABANDON;
#[cfg(all(test, unix))]
use delivery::REGISTERED_REQUEST_PATHS;
use delivery::{
    AllowedRequestHook, BodyDedup, EnvoyOffer, HeldEnd, HeldMessage, HumanReply, OwnEntryMarks,
    ReceivedFacts, RefusalPath, SharedCloseLog, abandon_start, answer_held_by_envoy,
    close_question, decline_not_told, drain_request_handlers, envoy_bound, fold_lines,
    fold_report_lines, register_destination,
};
pub(crate) use delivery::{
    AlreadyClosed, Background, CloseError, ClosedQuestion, Closer, CorrelationOpen,
    ForegroundLending, SendMode, TrackedOpen, TrackedSend, already_closed, dismiss_held_by_envoy,
    refusal_reply,
};
#[cfg(test)]
pub(crate) use delivery::{DECLINE_NOT_TOLD_LEAD, DECLINE_NOT_TOLD_TAIL};
use envoy_delivery::{EnvoyDelivery, EnvoyHost};
pub(crate) use interfaces::{
    DialAdvice, DialFailure, InterfaceState, InterfaceStatus, LocalEndpoint, WatchedInterface,
};
use interfaces::{Joined, JoinedInterface, join_local};
#[cfg(test)]
pub(crate) use interfaces::{
    LOCAL_JOIN_FAILURE_LEAD, LOCAL_JOIN_FAILURE_REASON, LOCAL_JOIN_FAILURE_TAIL,
};
#[cfg(all(test, unix))]
use interfaces::{dial_failure_sentence, disconnect_sentence};
pub(crate) use names::{AddressName, NameTarget, peer_session_name};
#[cfg(test)]
use runtime::SCOPE_APP_NAME;
pub(crate) use runtime::{
    AskPolicy, AskRefusal, ContactRefusal, MeshRuntime, RowRefusal, TrustedContact,
    arm_destination_caps, production_stamp_policy, session_destination_name,
};
use runtime::{InstanceQuestions, InstanceScope, Rebinding, node_facts, non_blank, stop_transport};
#[cfg(test)]
pub(crate) use runtime::{test_stamp_policy, transport_config, transport_config_with};
#[cfg(all(test, unix))]
pub(crate) use slot::FullEnvoy;
pub(crate) use slot::MeshSlot;
#[cfg(test)]
pub(crate) use slot::RecordingEnvoy;
use slot::reopen_pending;
#[cfg(test)]
pub(crate) use slot::{
    EXPIRED_ACCESS_LEAD, EXPIRED_ACCESS_TAIL, EXPIRED_FROM, EXPIRED_QUESTION_LEAD,
    EXPIRED_QUESTION_TAIL, RETURN_LINE_FROM, RETURN_LINE_LEAD, RETURN_LINE_MANY,
    RETURN_LINE_MANY_OLDEST, RETURN_LINE_MANY_TAIL, RETURN_LINE_ONE, RETURN_LINE_ONE_TAIL,
};
use tasks::{
    ask_for_configured_nodes, moves_fetch_turn, persist_tables, persist_tables_periodically,
    prune_envoy_memory, request_path_to_node, resolve_configured_nodes, sweep_envoy_memory,
    sweep_peers, sweep_pending, sweep_unused_envoy_stores,
};
#[cfg(test)]
use watcher::{GreetingBudget, ReconnectGreeting, upstream_line};
#[cfg(test)]
pub(crate) use watcher::{
    UPSTREAM_ANNOUNCED_TAIL, UPSTREAM_FAILED_TAIL, UPSTREAM_NETWORK_CHANGED,
    UPSTREAM_PAST_CAP_LEAD, UPSTREAM_PAST_CAP_TAIL, UPSTREAM_RECONNECTED_TAIL,
};
#[cfg(all(test, unix))]
use watcher::{greet, greet_upstream_change};
use watcher::{knows_peers, lan_silent_note, rnsd_note_inputs, watch_interfaces};

use crate::config::mesh_config::{
    DEFAULT_LOCAL_RNSD_INSTANCE, DEFAULT_LOCAL_RNSD_PORT, EnvoyMemoryConfig, MeshConfig,
};
use crate::config::mesh_digest::MeshDigestHook;
use crate::config::mesh_envoy::{ENVOY_QUEUE_MAX, LEFT_BEFORE_ENVOY_RAN};
use crate::config::{ForkRekey, LivePrefix, Session, paths};
use crate::mesh::access::{AccessHandler, AccessRouting, AccessSurface, put_back};
use crate::mesh::announce::{
    AnnounceAppData, HEARTBEAT_PERIOD_SECS, HEARTBEAT_SECS, MOVE_GREETINGS_PER_HOUR,
    REANNOUNCE_FLOOR_SECS, RECONNECT_GREETINGS_PER_HOUR, announce_app_data,
};
use crate::mesh::brief::{Brief, Digest, assemble_brief, digest_objective_for};
use crate::mesh::card::{CardSource, DISPLAY_NAME_MAX_CHARS, StatusHandler, build_card};
#[cfg(all(test, unix))]
use crate::mesh::card_cadence::PendingGrants;
use crate::mesh::card_cadence::{
    BoundRefusals, CadenceTrustObserver, CardCadence, CardStopsOnSiblingTrust, CardTrigger,
    drive_card_cadence,
};
use crate::mesh::card_memory::CardMemory;
use crate::mesh::card_refusals::card_refusals_path;
use crate::mesh::decline::{DeclineKind, PeerDecline};
use crate::mesh::envoy::{EnvoyJob, EnvoySink};
use crate::mesh::envoy_sessions::{
    EnvoyMemoryError, EnvoyMemorySink, EnvoySessions, EnvoyTurn, Forgotten, RememberedOf,
    UnusedStores,
};
use crate::mesh::events::{
    BriefUpdateSource, MeshEvent, MeshHookSink, MeshHooks, NodeFacts, Routed, TrustHookObserver,
};
use crate::mesh::file_share::{FetchHandler, FetchServing, ListHandler, PeerMemory, ShareSource};
use crate::mesh::grants::GrantStore;
use crate::mesh::identity::IdentityLock;
#[cfg(test)]
use crate::mesh::idle::NoticeOrigin;
use crate::mesh::idle::{IdleNotify, IdleSink};
use crate::mesh::inbox::InboxStaging;
use crate::mesh::instances::{self, InstanceRow, InstanceSession};
use crate::mesh::knock::{
    ChannelKnockSink, DroppedKnocks, KNOCK_LINK_TIMEOUT, KNOCK_QUEUE_CAPACITY,
    KNOCK_REQUEST_TIMEOUT, KnockError, KnockFallback, KnockGate, KnockIntro, KnockOutcome,
    KnockRouting, KnockSurface, KnockVia, drain_knocks, knock_message,
};
use crate::mesh::knocks::{KnockCache, KnockRecord};
use crate::mesh::lan_count::{
    LanReading, QuickRead, ReadEffort, RnsdLanReader, RnsdLocator, RnsdReading, lan_reading,
};
use crate::mesh::limits::{FoldNotice, PeerLimitConfig, PeerLimits, PeerRefusal, RefusalReason};
use crate::mesh::lock::InstanceLock;
use crate::mesh::message::{
    CHECK_INBOX_NEXT_ACTION, Disposition, Farewell, FirstContactMiss, INBOX_FULL_TEXT_POINTER,
    ModelNotes, OutboundPeer, PEER_INBOX_CAPACITY, PEER_LINE_MAX_CHARS, PRESENCE_LEAVING, Part,
    PartLimits, PeerAdmission, PeerInbox, PeerKind, PeerMessage, PeerMessageHandler, PeerRouting,
    PeerSurface, PeerVia, RawPart, RawPeerMessage, ReceivedBody, RepliesForOtherSessions, Route,
    SendError, SendOutcome, collect_next_action, from_received_body, is_farewell_as_kept,
    is_wire_id, unix_now,
};
use crate::mesh::notify::{
    NoticeText, Notification, NotificationSink, QuotingError, Source, StderrNotifier, error_notice,
    mesh_notification,
};
use crate::mesh::peers::{
    AnnounceStamp, FarewellTime, LeftMark, PEER_STALE_AFTER, PEER_TABLE_MAX_ENTRIES, PEER_TTL,
    PeerChange, PeerRecord, PeerSighting, PeerTable,
};
use crate::mesh::pending::{
    Answered, CorrelationKind, Correlations, DEFAULT_COLLECT_TIMEOUT, InboundKind, InboundRecord,
    InboundStore, OtherSessionAsk, PENDING_QUESTION_MAX_CHARS, PENDING_RECORD_VERSION,
    PendingRecord, PendingState, PendingStore, SentBy, access_not_a_question, other_sessions_asked,
};
use crate::mesh::people::{Namer, Who, hash_after};
use crate::mesh::periodic::{FirstTick, run_periodic, spawn_periodic};
use crate::mesh::propagation::{
    self, OutboundMessage, PropagationError, PropagationNode, PropagationNodeError,
    PropagationOptions,
};
use crate::mesh::propagation_fetch::{self, FetchOptions, FetchReport, InboundSink, SyncError};
use crate::mesh::propagation_nodes::{
    CONFIGURED_NODE_ASK_GAP, ConfiguredPropagationNodes, NodePurpose, NodeSelectionError,
    PROPAGATION_NODE_TABLE_FILE, PersistTrigger, PropagationNodeTable,
};
use crate::mesh::protocol::{Compatibility, MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION};
#[cfg(all(test, unix))]
use crate::mesh::request::RequestHandler;
use crate::mesh::request::{
    ACCESS_PATH, AllowObserver, Dispatcher, Envelope, FETCH_PATH, KNOCK_PATH, KNOWN_PATHS,
    LIST_PATH, LibraryHandler, MAX_FETCH_RESPONSE_BYTES, MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH,
    OriginName, PathHash, RefusalCode, RequestError, RequestOptions, STATUS_PATH, redact_hashes,
    request as link_request, short,
};
use crate::mesh::routes::{LinkTry, RouteBook, Routes};
use crate::mesh::sent_threads::SentThreads;
use crate::mesh::session_directory::SessionDirectory;
use crate::mesh::shares::ShareLocations;
use crate::mesh::snapshot::MeshSnapshot;
use crate::mesh::trust::{
    Decision, InstancePresence, Mark, Rule, Tier, TrustStore, Verdict, decode_name_hash,
    parse_hash, row_derives,
};
use crate::mesh::upstream::{
    InterfaceTransitions, MoveGreeting, TransitionSettle, UpstreamChange, UpstreamPoll,
    host_addresses,
};
use crate::mesh::{
    PATH_REQUEST_TIMEOUT, Rfc3339, age_text, canonical_hash, display_text, hex_lower, identity,
    mesh_cache_dir,
};
use crate::supervisor::notification::SystemNotification;

use anyhow::{Context, Result, anyhow, bail};
use arc_swap::{ArcSwap, ArcSwapOption};
use parking_lot::RwLock;
use rns_transport::destination::DestinationDesc;
use rns_transport::destination::request::RequestAllow;
use rns_transport::destination::{DestinationName, SingleInputDestination};
use rns_transport::error::RnsError;
use rns_transport::hash::AddressHash;
use rns_transport::identity::Identity;
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::identity_bridge::{to_core_private_identity, to_transport_private_identity};
#[cfg(unix)]
use rns_transport::iface::local::LocalUnixEndpoint;
use rns_transport::iface::tcp_client::TcpClient;
use rns_transport::stamp::StampPolicy;
use rns_transport::transport::{
    AnnounceEvent, DialFailureKind, DisconnectReason, InterfaceEvent, SharedInstanceEndpoint,
    SharedInstanceEvent, SharedInstanceOptions, Transport, TransportConfig,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

/// Budget for each join and lock wait around the node's lifecycle: `stop` gives the node's
/// tasks one window, and a second window, opened before the transport stops, bounds the
/// transport's own stop, the TCP client joins and the request handler drain together,
/// except that the joins and the drain always keep `POST_STOP_GRACE` after the stop
/// returns (the library's stop has its own budget of the same length, so it can use the
/// whole window); `start` gives registering the destination one, and `abandon_start`
/// bounds its unwinding with it.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// What the TCP client joins and the request handler drain keep after the transport's stop
/// returns, however much of `SHUTDOWN_GRACE` the stop used.
pub(crate) const POST_STOP_GRACE: Duration = Duration::from_secs(2);
/// Budget for each step `rekey` takes under the `destination` lock: registering and
/// releasing a destination, attaching announce data. The fork's announce has
/// `ANNOUNCE_STAMP_GRACE` instead.
pub(crate) const REKEY_GRACE: Duration = Duration::from_secs(5);
/// Budget for the announce `start`, `announce_now`, `announce_on_connect` and `rekey`
/// send: a destination's first announce waits on its stamp being ground locally before
/// it goes out, which a debug build or a busy host can stretch past a few seconds. An
/// announce that runs out of it is dropped with its stamp half ground; nothing finishes
/// it later. The grind's length is random, and a debug build on a loaded CI host (the
/// pty tests run several nodes grinding at once) has run past 30 s, so a build with
/// debug assertions allows 120 s.
pub(crate) const ANNOUNCE_STAMP_GRACE: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(120)
} else {
    Duration::from_secs(30)
};
/// How long a request the user typed waits on the path request sent to a peer that had
/// gone and left no path, capped by the request's link timeout. A peer that is back
/// answers within a second or so, and a typed command should not fail for want of a
/// path that arrives just after.
const GONE_PATH_GRACE: Duration = Duration::from_secs(2);
/// How long the shared-instance client waits before redialing rnsd after a drop; the row
/// reads `lost, retrying` until a redial lands.
const LOCAL_RECONNECT_WAIT: Duration = Duration::from_secs(2);
/// The note under an empty result the user asked for, `.mesh people list` with nobody in
/// it or a name that resolves to nobody, on a node that knows no peer and sits on no
/// relay (`MeshRuntime::silent_lan_note`). It is never printed unasked.
pub(crate) const LAN_SILENT_NOTE: &str = "No one seen yet. If another host on your network should be here, many Wi-Fi routers block the multicast Coyote uses to find them; a relay works instead - see https://github.com/Dark-Alex-17/coyote/wiki/Mesh-Troubleshooting#when-the-lan-is-silent.";
/// How often the peer table is written back if it changed; `stop` writes it regardless.
const PEER_PERSIST_INTERVAL_SECS: u64 = 30;
/// How often a node whose config sets `envoy_memory.prune_unused_after_days` sweeps every
/// instance's envoy memory store for ones left unused that long, after the sweep at join.
pub(crate) const ENVOY_STORE_SWEEP_SECS: u64 = 86_400;
/// Refusal shared by `MeshSlot::install` and the `.mesh on` pre-check.
pub(crate) const MESH_ALREADY_ON: &str = "Mesh is already on in this process. Run `.mesh off` first, then `.mesh on` to start it again with the current settings.";
/// Floor between two snapshot captures made at progress points inside a turn. Turn
/// boundaries publish regardless of it.
pub(crate) const MESH_PROGRESS_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// How many (sending identity, message id) pairs the slot remembers as handed to the
/// envoy. A body reaches a receiver twice when a link delivery's acknowledgement is lost
/// and the sender falls back to store-and-forward. 4096 matches the fetch path's
/// `DEDUP_CAPACITY`; past it the oldest pair is forgotten first and its repeat is filed
/// twice, which the inbox tolerates. The window lives in memory alone: a restart forgets it.
pub(crate) const BODY_DEDUP_CAPACITY: usize = 4096;
/// How long a pair stays remembered. A day covers the default sync interval and the
/// default request timeout with a wide margin; a receiver syncing less often than daily,
/// or a sender whose request timeout exceeds a day, may see the envoy run a late repeat
/// again, bounded by the sender's budgets.
pub(crate) const BODY_DEDUP_HORIZON: Duration = Duration::from_secs(24 * 60 * 60);
/// How many of its own inbox entries the slot remembers filing. Twice the peer inbox's
/// cap, so every own entry still in the inbox is marked with room to spare; past it the
/// oldest mark is forgotten first, and by then the entry it marked has been pushed out
/// of the inbox, since each later mark is a later delivery.
pub(crate) const OWN_ENTRY_MARKS: usize = 2 * PEER_INBOX_CAPACITY;

/// What the asker reads in the `refused` reply `.mesh envoy dismiss` sends.
pub(crate) const HUMAN_DECLINED: &str = "the human declined to answer";

/// Where a node keeps its identity, the user's trust list and its disposable state.
pub(crate) struct MeshPaths {
    pub identity_path: PathBuf,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
}

impl MeshPaths {
    pub(crate) fn from_env() -> Self {
        Self {
            identity_path: identity::identity_path(),
            cache_dir: paths::cache_dir(),
            config_dir: paths::config_dir(),
        }
    }
}

/// The translation `MeshRuntime::start` applies to a `mesh.fetch.inbox_dir` that does
/// not exist; `paths::translate_sandboxed_home_dir` by default, a stand-in in tests.
pub(crate) type InboxDirTranslation = Arc<dyn Fn(&Path) -> Option<PathBuf> + Send + Sync>;

pub(crate) struct NodeOptions {
    pub connect_timeout: Duration,
    /// The handle the node fires its `mesh.*` events through; the slot that installs
    /// the node shares it, so pass `MeshSlot::hooks`.
    pub hooks: MeshHooks,
    pub translate_inbox_dir: InboxDirTranslation,
    /// The agent the session is running, announced after the display name. It is read
    /// once at start and fixed for the node's life: the agent cannot change under a
    /// running node, since every agent switch leaves the mesh and joins afresh.
    pub agent: Option<String>,
    /// Where the node looks for the local rnsd's config when it reads that rnsd's LAN
    /// host count.
    pub rnsd: RnsdLocator,
    /// The worker's work root, already made absolute; `None` resolves
    /// `mesh.worker.work_root` against the cache dir. A worker passes its own because it
    /// has moved its cwd into that root, where a relative configured path no longer
    /// resolves to the same place.
    pub work_root: Option<PathBuf>,
    /// The stamps the node's transport emits and requires. Only tests choose it;
    /// everything else runs `production_stamp_policy`.
    #[cfg(test)]
    pub stamp_policy: StampPolicy,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            connect_timeout: TcpClient::DEFAULT_CONNECT_TIMEOUT,
            hooks: MeshHooks::default(),
            translate_inbox_dir: Arc::new(paths::translate_sandboxed_home_dir),
            agent: None,
            rnsd: RnsdLocator::default(),
            work_root: None,
            #[cfg(test)]
            stamp_policy: test_stamp_policy(),
        }
    }
}

impl NodeOptions {
    #[cfg(test)]
    fn stamp_policy(&self) -> StampPolicy {
        self.stamp_policy.clone()
    }

    #[cfg(not(test))]
    fn stamp_policy(&self) -> StampPolicy {
        production_stamp_policy()
    }
}

/// Timeouts for one knock: the direct attempt, then the fallback post.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KnockOptions {
    pub request: RequestOptions,
    pub propagation: PropagationOptions,
}

impl Default for KnockOptions {
    fn default() -> Self {
        Self {
            request: RequestOptions {
                request_timeout: KNOCK_REQUEST_TIMEOUT,
                link_timeout: KNOCK_LINK_TIMEOUT,
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: PropagationOptions::default(),
        }
    }
}

/// `mesh.request_timeout_secs` and `mesh.link_timeout_secs` as deadlines; `None` leaves a
/// path's own. Applied to `/message`, `/knock`, `/list`, `/access` and `/status`; `/fetch`
/// and the `mesh__peers` status sweep keep their constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestTimeouts {
    request: Option<Duration>,
    link: Option<Duration>,
}

impl From<&MeshConfig> for RequestTimeouts {
    fn from(mesh: &MeshConfig) -> Self {
        Self {
            request: mesh.request_timeout_secs.map(Duration::from_secs),
            link: mesh.link_timeout_secs.map(Duration::from_secs),
        }
    }
}

impl RequestTimeouts {
    /// `defaults` with each configured deadline applied where it is the longer; a
    /// configured value never shortens a path's own.
    pub(crate) fn raise(&self, defaults: RequestOptions) -> RequestOptions {
        RequestOptions {
            request_timeout: self.request.map_or(defaults.request_timeout, |configured| {
                configured.max(defaults.request_timeout)
            }),
            link_timeout: self.link.map_or(defaults.link_timeout, |configured| {
                configured.max(defaults.link_timeout)
            }),
            ..defaults
        }
    }
}
