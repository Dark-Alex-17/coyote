//! Inbound LXMF store-and-forward: fetching the messages a propagation node holds for this
//! node's `lxmf.delivery` destination. This is the client side of
//! `LXMRouter.request_messages_from_propagation_node` (`LXMRouter.py:592-598, 1784-1866`):
//! identify on the link, ask for the list, ask for the bodies, acknowledge them so the
//! node deletes them. Every fetched body is bounded, deduplicated, decrypted, verified
//! against the key its claimed source announced and checked against the trust list, in
//! that order, before anything outside this module sees it. What passes leaves through
//! `InboundSink` as plain owned data. A body whose claimed source has no known key yet is
//! first met by one path request for that source's destination, when the peer table knows
//! it; if the key is still unknown, the body is neither recorded nor acknowledged, so the
//! node keeps it for a later fetch, a bounded number of times.

use crate::mesh::lock::{LockFileFailure, LockWaitKind, open_and_lock};
use crate::mesh::peers::PeerTable;
use crate::mesh::propagation::{PropagationNode, lxmf_delivery_hash, lxmf_delivery_hash_of};
use crate::mesh::propagation_nodes::NodeSelectionError;
use crate::mesh::request::{
    DEFAULT_LINK_TIMEOUT, Deadline, MAX_REQUEST_PAYLOAD_BYTES, RefusalCode, RequestError, link_to,
    redact_hashes, request_on_link, short,
};
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::trust::{IdentityStanding, TrustStore};
use crate::mesh::wire_extent::{array_items, is_nil};
use crate::mesh::{
    PATH_REQUEST_TIMEOUT, canonical_hash, hex_lower, mesh_cache_dir, parse_rfc3339, rfc3339_utc,
    write_atomically,
};
use crate::utils::fs::{create_private_dir_all, read_holder_pid, write_holder_pid};

use async_trait::async_trait;
use lxmf_core::LxmfError;
use lxmf_core::constants::{DESTINATION_LENGTH, SIGNATURE_LENGTH};
use lxmf_core::identity::PrivateIdentity as CorePrivateIdentity;
use lxmf_core::message::WireMessage;
use lxmf_core::stamp::invalid_stamp_value;
use parking_lot::Mutex;
use rmpv::Value;
use rns_transport::hash::AddressHash;
use rns_transport::identity::{Identity, PUBLIC_KEY_LENGTH, PrivateIdentity as TransportIdentity};
use rns_transport::identity_bridge::{
    to_core_identity, to_core_private_identity, to_transport_private_identity,
};
use rns_transport::ratchets::decrypt_with_identity;
use rns_transport::transport::Transport;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

/// The request path every round of the conversation goes to (`LXMPeer.py:15`).
pub(crate) const GET_PATH: &str = "/get";

/// Ceiling on waiting for one round's response. Round 2 may carry up to
/// `FETCH_TRANSFER_LIMIT_KB` of bodies as a resource, which a slow link needs longer for
/// than a Coyote request/response; the reference scales its waits with the link RTT, a
/// fixed bound is simpler.
pub(crate) const FETCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How many transient ids of the node's list are considered at all. The reference client
/// walks the whole list (`LXMRouter.py:1803-1808`); a node can list any number, so the
/// rest of a longer list is left for the next fetch, once the acknowledged ones are gone.
pub(crate) const MAX_LISTED_IDS: usize = 1024;

/// How many bodies one round 2 asks for, walking the list in the node's order (smallest
/// stored size first, `LXMRouter.py:1722`). The reference caps this with
/// `propagation_transfer_max_messages` (`LXMRouter.py:1807`); the cap here also bounds
/// the id arrays in the request and the bodies accepted in the reply.
pub(crate) const MAX_WANTS_PER_FETCH: usize = 64;

/// The transfer limit sent in round 2, in the reference's kilobytes of 1000 bytes
/// (`LXMRouter.py:1748`, default `DELIVERY_LIMIT = 1000`, `:73`). The node skips any body
/// that would take the cumulative size over `limit * 1000`, counting 24 bytes of structure
/// and 16 per body (`:1753-1766`), so the reply it builds is at most
/// `FETCH_TRANSFER_LIMIT_KB * 1000 + 24 + 16 * MAX_WANTS_PER_FETCH` bytes, which must stay
/// under `MAX_REQUEST_PAYLOAD_BYTES`: a node honouring our limit then never trips the response
/// cap that drops the whole reply. 240 * 1000 + 24 + 16 * 64 = 241048 <= 262144.
pub(crate) const FETCH_TRANSFER_LIMIT_KB: u64 = 240;

const _: () = assert!(
    FETCH_TRANSFER_LIMIT_KB as usize * 1000 + 24 + 16 * MAX_WANTS_PER_FETCH
        <= MAX_REQUEST_PAYLOAD_BYTES
);

/// Largest fetched body that is looked at. The upstream transport assembles a resource of
/// up to 64 MiB (`resource.rs:86-90`) and the library's per-request response cap, armed by
/// `request_on_link`, keeps whole responses under `MAX_REQUEST_PAYLOAD_BYTES` (256 KiB); a
/// single message half that size is already far above anything LXMF clients send, and the
/// bound keeps one body from being the whole reply.
/// The reference has no per-body maximum; its per-transfer limit is the only one.
pub(crate) const MAX_FETCHED_MESSAGE_BYTES: usize = 128 * 1024;

/// Smallest body that can be a message: `LXMessage.LXMF_OVERHEAD` (`LXMessage.py:56-63`,
/// two 16-byte hashes, a 64-byte signature, an 8-byte timestamp and 8 bytes of msgpack
/// structure), the same floor `LXMRouter.lxmf_propagation` applies (`LXMRouter.py:2836`).
pub(crate) const MIN_FETCHED_MESSAGE_BYTES: usize = 112;

/// How many transient ids the dedup store keeps, and separately how many delivered message
/// ids. Past this, the oldest goes first. The reference keeps its caches unbounded for the
/// horizon below; a bound is what keeps a node that lists fresh ids forever from growing
/// our state without limit.
pub(crate) const DEDUP_CAPACITY: usize = 4096;

/// How long a transient or message id is remembered: `MESSAGE_EXPIRY * 6`, 180 days
/// (`LXMRouter.py:48, 1131`). Entries older than this are dropped on load and on insert.
pub(crate) const DEDUP_HORIZON: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// How many sightings of a body whose claimed source has no known key are left on the
/// node before it may be given up on. The transport's announce cache is empty after every
/// restart and a Coyote peer never announces `lxmf.delivery`, so the key may well arrive
/// later.
pub(crate) const MAX_UNKNOWN_SOURCE_DEFERRALS: u8 = 3;

/// How long a deferred body is kept at least: one peer heartbeat, so the sender gets one
/// announce in before the body is given up on.
pub(crate) const UNKNOWN_SOURCE_DEFERRAL_HORIZON: Duration =
    Duration::from_secs(crate::mesh::announce::HEARTBEAT_PERIOD_SECS);

/// How many deferred transient ids are tracked. Past this, the one first deferred longest
/// ago goes first; a node serving unresolvable bodies without end cannot grow the table.
pub(crate) const MAX_DEFERRED_IDS: usize = 256;

/// How many senders one fetch asks the mesh for. A node serving bodies from many
/// unknown senders cannot make one sync flood the mesh with path requests; a sender
/// past the cap stays unasked and a later sync asks for it.
pub(crate) const MAX_SOURCE_ASKS_PER_FETCH: usize = 4;

/// Room left on the key-lookup deadline beyond a full path request before an ask is
/// made, since the transport's wait can run slightly past its own timeout.
const SOURCE_ASK_HEADROOM: Duration = Duration::from_secs(1);

pub(crate) const PROPAGATION_STORE_VERSION: u64 = 1;

const PROPAGATION_STORE: Store = Store {
    store: "propagation fetch state",
    record: "propagation fetch state",
    version: PROPAGATION_STORE_VERSION,
    remedy: Remedy::Cache,
};

/// The delivery stamp cost this node demands of a fetched message. It announces no
/// delivery stamp cost, so nothing is demanded and the supplied value is only logged. The
/// propagation stamp cannot be observed here at all: the node strips it before serving
/// (`LXMRouter.py:1771`).
pub(crate) const REQUIRED_DELIVERY_STAMP_COST: u32 = 0;

type TransientId = [u8; 32];

/// `path_requested` says the caller already sent a path request for the node during this
/// fetch, so a link that finds no path fails without asking again. `retry_every` is the
/// automatic sync's interval, `None` while it is off, for the errors that name the retry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FetchOptions {
    pub link_timeout: Duration,
    pub request_timeout: Duration,
    pub path_requested: bool,
    pub retry_every: Option<Duration>,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            link_timeout: DEFAULT_LINK_TIMEOUT,
            request_timeout: FETCH_REQUEST_TIMEOUT,
            path_requested: false,
            retry_every: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncError {
    NoPropagationNode(NodeSelectionError),
    /// Another fetch is in progress on this runtime; calls are refused rather than queued.
    AlreadyRunning,
    /// Another Coyote process sharing the store holds the fetch lock at `path`; `pid` is
    /// what that holder wrote into the lock file, when it could be read back.
    HeldByOtherProcess {
        path: PathBuf,
        pid: Option<u32>,
    },
    Cancelled,
    /// Link establishment, a send, a bounded wait or the link request failed.
    Link(RequestError),
    /// No link to the node came up within `after`, so it was never asked for its list.
    /// `retry_every` is the automatic sync's interval, `None` while it is off. The node may
    /// be restarting, so unlike a peer's this says nothing of it having left the mesh.
    ListLinkTimeout {
        node: String,
        after: Duration,
        retry_every: Option<Duration>,
    },
    /// Round 1, the request for the node's message list, reached the node whole on an
    /// active link and nothing of an answer came back within `after`. A node that does not
    /// allow this identity answers `ERROR_NO_ACCESS` rather than staying silent
    /// (`LXMRouter.message_get_request`), so the silence is the node or the way to it.
    ListUnanswered {
        node: String,
        after: Duration,
    },
    /// The link closed while round 1 waited for the list. A node that stops answering
    /// usually ends this way before the request deadline: the link's own liveness check
    /// gives up on it first.
    ListLinkClosed {
        node: String,
    },
    /// `ERROR_NO_IDENTITY` (`LXMPeer.py:24`): the node saw no identity on the link.
    NodeSawNoIdentity {
        node: String,
    },
    /// `ERROR_NO_ACCESS` (`LXMPeer.py:25`): the node has `auth_required` set and our
    /// identity is not on its `allowed_list` (`LXMRouter.py:1698-1706`).
    NodeRefusedAccess {
        node: String,
        identity_hash: String,
    },
    /// Any other refusal sentinel.
    NodeRefused(RefusalCode),
    /// The round 1 reply was not a list of 32-byte transient ids.
    MalformedList(String),
    /// The round 2 reply was not a list of binary bodies.
    MalformedBodies(String),
    /// The store on disk was written by a Coyote reading a different layout.
    StoreVersion {
        path: PathBuf,
        found: u64,
    },
    Store(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPropagationNode(err) => fmt::Display::fmt(err, f),
            Self::AlreadyRunning => {
                write!(
                    f,
                    "A propagation fetch is already running in this Coyote session; wait for it to finish"
                )
            }
            Self::HeldByOtherProcess {
                path,
                pid: Some(pid),
            } => write!(
                f,
                "A propagation fetch is already running in another Coyote process (pid {pid}) holding '{}'; wait for it to finish",
                path.display()
            ),
            Self::HeldByOtherProcess { path, pid: None } => write!(
                f,
                "A propagation fetch is already running in another Coyote process holding '{}'; wait for it to finish",
                path.display()
            ),
            Self::Cancelled => write!(f, "The propagation fetch was cancelled"),
            Self::Link(RequestError::LocalTimeout { after, .. }) => write!(
                f,
                "This session's own mesh transport did not finish its part of the sync within {}, handing a request to the connection or looking up a sender's key, so this says nothing about the mailbox server; .mesh messaging sync tries again",
                seconds(*after)
            ),
            Self::Link(RequestError::IdentifyTimeout { after, .. }) => write!(
                f,
                "This session's own mesh transport did not send its identity proof to the mailbox server within {}, so this says nothing about the mailbox server, which was never asked for its messages; .mesh messaging sync tries again",
                seconds(*after)
            ),
            Self::Link(RequestError::ResponseIncomplete { after, .. }) => write!(
                f,
                "The mailbox server started to answer, but the answer had not finished arriving within {}, so the way to it is slow or was cut; .mesh messaging sync tries again",
                seconds(*after)
            ),
            Self::Link(RequestError::RequestIncomplete { after, .. }) => write!(
                f,
                "The request to the mailbox server was too large for one packet, and its upload had not finished within {}, so the mailbox server never had all of it to answer; .mesh messaging sync tries again",
                seconds(*after)
            ),
            Self::Link(RequestError::ResponseOversize { max }) => write!(
                f,
                "The mailbox server answered with more than the {max} bytes this sync allows, so the answer was dropped; run .mesh messaging sync again, and if it fails the same way, tell the mailbox server's operator that it serves more than a sync asks for"
            ),
            Self::Link(err) => write!(f, "{err}"),
            Self::ListLinkTimeout {
                node,
                after,
                retry_every,
            } => {
                write!(
                    f,
                    "Mailbox server {node} did not open a connection within {}; it may be restarting or out of reach. ",
                    seconds(*after)
                )?;
                match retry_every {
                    Some(every) => write!(
                        f,
                        "The automatic sync retries every {}, or run .mesh messaging sync again",
                        seconds(*every)
                    )?,
                    None => f.write_str("Run .mesh messaging sync again")?,
                }
                f.write_str("; .mesh config show shows when it is seen again")
            }
            Self::ListUnanswered { node, after } => write!(
                f,
                "Mailbox server {node} did not answer the request for its message list within {}, so it may be down, busy or out of reach on this path (a mailbox server that does not allow your user ID refuses it rather than staying silent); .mesh messaging sync tries again, and .mesh config show shows when it was last seen",
                seconds(*after)
            ),
            Self::ListLinkClosed { node } => write!(
                f,
                "The connection to mailbox server {node} closed before it answered the request for its message list, so the mailbox server stopped answering or the way to it broke; .mesh messaging sync tries again, and .mesh config show shows when it was last seen"
            ),
            Self::NodeSawNoIdentity { node } => write!(
                f,
                "Mailbox server {node} answered that this session never proved who it is on the connection, so that proof did not reach it. Retry; if this persists the mailbox server may be running an incompatible version"
            ),
            Self::NodeRefusedAccess {
                node,
                identity_hash,
            } => write!(
                f,
                "Mailbox server {node} requires authorisation (auth_required) and its allowed list does not include your user ID {identity_hash}. Ask the mailbox server's operator to add it"
            ),
            Self::NodeRefused(code) => {
                write!(f, "The mailbox server refused the request: {code}")
            }
            Self::MalformedList(reason) => write!(
                f,
                "The mailbox server answered the list request with something other than a list of transient ids: {reason}"
            ),
            Self::MalformedBodies(reason) => write!(
                f,
                "The mailbox server answered the get request with something other than a list of message bodies: {reason}"
            ),
            Self::StoreVersion { path, found } => {
                f.write_str(&PROPAGATION_STORE.version_refusal(path, None, *found))
            }
            Self::Store(reason) => {
                write!(
                    f,
                    "The propagation fetch state could not be written: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for SyncError {}

impl From<NodeSelectionError> for SyncError {
    fn from(err: NodeSelectionError) -> Self {
        Self::NoPropagationNode(err)
    }
}

impl SyncError {
    /// This error with the node's destination hash `hex`, where a link error's own text
    /// spells it, replaced by `label`, as `PropagationError::naming_node` does for a post.
    pub(crate) fn naming_node(self, hex: &str, label: &str) -> Self {
        match self {
            Self::Link(err) => {
                Self::Link(crate::mesh::propagation::naming_node_in(err, hex, label))
            }
            other => other,
        }
    }
}

/// `60 s` for a whole number of seconds, `0.5 s` otherwise.
fn seconds(after: Duration) -> String {
    if after.subsec_nanos() == 0 {
        format!("{} s", after.as_secs())
    } else {
        format!("{:.1} s", after.as_secs_f64())
    }
}

/// The store's file name under the mesh cache directory.
const PROPAGATION_STORE_FILE: &str = "propagation.json";

/// Held for one fetch across every Coyote process of this identity; a sibling of the store
/// file, taken with the same advisory lock the instance lock uses. Two sessions of one
/// identity share `<cache_dir>/mesh/propagation.json`, and the store is read at the start
/// of a fetch and written back at the end, so without this a concurrent fetch would
/// overwrite the other's remembered ids. Released when the `File` drops; the file itself
/// is never removed, for the reason `InstanceLock` gives. The holder's pid is written into
/// the file to word a refusal; `try_lock` alone decides who holds it. The store is loaded
/// through the lock (`FetchStore::open_locked`), which it then keeps.
pub(crate) struct FetchLock {
    _file: File,
    store_path: PathBuf,
}

impl FetchLock {
    /// Locks the store under `cache_dir` through its `.lock` sibling, refusing while any
    /// process, including this one, holds it.
    pub(crate) fn acquire(cache_dir: &Path) -> Result<Self, SyncError> {
        let store_path = mesh_cache_dir(cache_dir).join(PROPAGATION_STORE_FILE);
        if let Some(parent) = store_path.parent() {
            create_private_dir_all(parent).map_err(|err| {
                SyncError::Store(format!("create directory '{}': {err}", parent.display()))
            })?;
        }
        let path = store_path.with_added_extension("lock");
        let mut file = match open_and_lock(&path, LockWaitKind::Try) {
            Ok(file) => file,
            Err(LockFileFailure::Open(err)) => {
                return Err(SyncError::Store(format!(
                    "open '{}': {err}",
                    path.display()
                )));
            }
            Err(LockFileFailure::Refused(err)) => {
                return Err(SyncError::Store(format!("{err:#}")));
            }
            Err(LockFileFailure::Held(mut file)) => {
                return Err(SyncError::HeldByOtherProcess {
                    path,
                    pid: read_holder_pid(&mut file),
                });
            }
            Err(LockFileFailure::Lock(err)) => {
                return Err(SyncError::Store(format!(
                    "lock '{}': {err}",
                    path.display()
                )));
            }
        };
        write_holder_pid(&mut file)
            .map_err(|err| SyncError::Store(format!("write '{}': {err}", path.display())))?;
        Ok(Self {
            _file: file,
            store_path,
        })
    }
}

/// A link request failure as the fetch reports it: the two refusals the reference
/// distinguishes (`LXMRouter.py:1785-1795`) become their own errors with their remedies,
/// as does a link that never came up, which names the node and when the sync retries.
fn link_error(
    err: RequestError,
    node: &str,
    identity_hash: &str,
    retry_every: Option<Duration>,
) -> SyncError {
    match err {
        RequestError::LinkActivationTimeout { after, .. } => SyncError::ListLinkTimeout {
            node: node.to_string(),
            after,
            retry_every,
        },
        RequestError::Refused(RefusalCode::NoIdentity) => SyncError::NodeSawNoIdentity {
            node: node.to_string(),
        },
        RequestError::Refused(RefusalCode::NoAccess) => SyncError::NodeRefusedAccess {
            node: node.to_string(),
            identity_hash: identity_hash.to_string(),
        },
        RequestError::Refused(code) => SyncError::NodeRefused(code),
        other => SyncError::Link(other),
    }
}

/// Round 1's failure as the fetch reports it: the node's silence to the list request, and
/// the link closing under it, are their own errors, anything else is `link_error`'s. Logged
/// here, since a refusal or a silence otherwise leaves the request's send as the last line
/// of the fetch.
fn round_one_error(
    err: RequestError,
    node: &str,
    identity_hash: &str,
    retry_every: Option<Duration>,
) -> SyncError {
    let err = match err {
        RequestError::Timeout { after, .. } => SyncError::ListUnanswered {
            node: node.to_string(),
            after,
        },
        RequestError::LinkClosed => SyncError::ListLinkClosed {
            node: node.to_string(),
        },
        other => link_error(other, node, identity_hash, retry_every),
    };
    debug!(
        "Propagation fetch from {node}: round 1 ended without a list: {}",
        redact_hashes(&err.to_string())
    );
    err
}

/// `link_error` for every failure that ends the fetch outside round 1, logged for the
/// reason `round_one_error` logs: the request's send would otherwise be the fetch's last
/// line.
fn fetch_error(
    err: RequestError,
    node: &str,
    identity_hash: &str,
    retry_every: Option<Duration>,
) -> SyncError {
    let err = link_error(err, node, identity_hash, retry_every);
    debug!(
        "Propagation fetch from {node}: ended on an error: {}",
        redact_hashes(&err.to_string())
    );
    err
}

/// One fetched message that passed every check, as plain owned data. Nothing of the wire
/// types crosses this boundary.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InboundMessage {
    /// `sha256` of the body as served, the id the node and the dedup store know it by.
    pub transient_id: TransientId,
    /// `sha256(destination || source || payload)`, LXMF's own message id.
    pub message_id: [u8; 32],
    /// Lower-hex of the identity that signed the message.
    pub source_identity_hash: String,
    /// Lower-hex of the sender's `lxmf.delivery` destination, the message's `source`.
    pub source_delivery_hash: String,
    pub timestamp: f64,
    pub title: Option<Vec<u8>>,
    pub content: Option<Vec<u8>>,
    pub fields: Option<Value>,
    /// `fields` as the sender encoded it, so a cap is judged on the bytes that arrived;
    /// `None` when the message was not read off the wire.
    pub raw_fields: Option<Vec<u8>>,
    /// The work value of the delivery stamp the sender attached, when it attached one.
    pub stamp_value: Option<u32>,
}

/// What a sink did with a message that passed the fetch's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Delivered,
    /// Taken as presence rather than mail: a farewell, which marks its sender left.
    Presence,
    /// Refused by the stage it was routed to, which logs why: an instance the trust list
    /// does not allow, a malformed payload, or no session slot to take it.
    Dropped,
}

pub(crate) trait InboundSink: Send + Sync {
    fn deliver(&self, message: InboundMessage) -> Delivery;
}

/// Asked of every message that passed the checks, before anything about it is recorded:
/// `Some` leaves it on the node for another reader of this identity's mailbox, named in
/// the returned text for the log, instead of taking it here.
pub(crate) trait HoldPolicy: Send + Sync {
    fn leave_on_node(&self, message: &InboundMessage) -> Option<String>;
}

/// The transient ids this process left on the node for another reader, oldest first and
/// at most `MAX_DEFERRED_IDS`, so a later fetch neither downloads them again nor names
/// them as `haves`. Held in memory only: an id in the fetch store goes out as a `have`
/// on the next fetch of any reader, since the store is shared, and the node would delete
/// the message before its reader had it. After a restart each is downloaded once more.
#[derive(Debug, Default)]
pub(crate) struct LeftIds {
    ids: VecDeque<TransientId>,
}

impl LeftIds {
    pub(crate) fn contains(&self, id: &TransientId) -> bool {
        self.ids.contains(id)
    }

    /// `false` when `id` was already held. Past the cap the oldest is forgotten.
    pub(crate) fn insert(&mut self, id: TransientId) -> bool {
        if self.contains(&id) {
            return false;
        }
        self.ids.push_back(id);
        while self.ids.len() > MAX_DEFERRED_IDS {
            self.ids.pop_front();
        }
        true
    }
}

/// Notes each delivered message in the debug log by its hashes and lengths; the title and
/// content are the sender's bytes and are never logged raw.
pub(crate) struct LoggingInboundSink;

impl InboundSink for LoggingInboundSink {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        debug!(
            "Propagated message {} from {} (delivery {}): {} title bytes, {} content bytes, stamp value {}",
            short(&hex_lower(&message.message_id)),
            short(&message.source_identity_hash),
            short(&message.source_delivery_hash),
            message.title.as_ref().map_or(0, Vec::len),
            message.content.as_ref().map_or(0, Vec::len),
            message
                .stamp_value
                .map_or_else(|| "none".to_string(), |value| value.to_string())
        );
        Delivery::Delivered
    }
}

/// `received` splits into `delivered`, `presence`, `duplicates`, `discarded`, `deferred`
/// and the bodies this fetch left for another reader, which `left_for_session` counts
/// together with the listed ones an earlier fetch left; `acknowledged` is what round 3
/// told the node to delete, every received body but the deferred and left ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchReport {
    pub node: String,
    pub listed: usize,
    pub wanted: usize,
    pub received: usize,
    pub delivered: usize,
    /// Bodies handed over as presence rather than mail: farewells.
    pub presence: usize,
    pub duplicates: usize,
    pub discarded: usize,
    pub deferred: usize,
    /// Of `deferred`, the bodies whose sender this fetch asked the mesh for before
    /// deferring them.
    pub deferred_after_ask: usize,
    pub acknowledged: usize,
    /// Messages left on the node for another reader of this identity's mailbox: those
    /// this fetch received and left, and those listed that an earlier fetch of this
    /// process left, which were not asked for again.
    pub left_for_session: usize,
}

/// Why a body was deferred after this node asked the mesh for its sender's announce.
pub(crate) const ASKED_FOR_SOURCE: &str =
    "the sender is not known yet; asked the mesh to look for it";

impl FetchReport {
    /// Whether the node holds more for this node than the fetch took: a body deferred for
    /// its sender's announce, or a page that filled `MAX_WANTS_PER_FETCH`. The follow-up
    /// fetch asks the same node.
    pub(crate) fn more_to_come(&self) -> bool {
        self.deferred > 0 || self.wanted == MAX_WANTS_PER_FETCH
    }

    fn new(node: String) -> Self {
        Self {
            node,
            listed: 0,
            wanted: 0,
            received: 0,
            delivered: 0,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: 0,
            left_for_session: 0,
        }
    }

    /// The bodies this fetch received and left for another reader: what `received` holds
    /// besides the other outcomes, with none of the listed ids an earlier fetch left.
    pub(crate) fn left_received(&self) -> usize {
        self.received.saturating_sub(
            self.delivered + self.presence + self.duplicates + self.discarded + self.deferred,
        )
    }
}

/// Round 1: `[None, None]` asks for the list (`LXMRouter.py:594-595`).
pub(crate) fn list_request() -> Value {
    Value::Array(vec![Value::Nil, Value::Nil])
}

/// Round 2: `[wants, haves, limit]` (`LXMRouter.py:1812-1814`). `haves` are purged on the
/// node (`:1730-1736`), `wants` are served up to `limit` kilobytes (`:1748-1772`).
pub(crate) fn get_request(wants: &[TransientId], haves: &[TransientId]) -> Value {
    Value::Array(vec![
        ids_value(wants),
        ids_value(haves),
        Value::from(FETCH_TRANSFER_LIMIT_KB),
    ])
}

/// Round 3: `[None, haves]` (`LXMRouter.py:1854-1856`), which deletes `haves` on the node.
pub(crate) fn ack_request(haves: &[TransientId]) -> Value {
    Value::Array(vec![Value::Nil, ids_value(haves)])
}

fn ids_value(ids: &[TransientId]) -> Value {
    Value::Array(ids.iter().map(|id| Value::Binary(id.to_vec())).collect())
}

/// The round 1 reply: a flat array of 32-byte binaries (`LXMRouter.py:1724-1726`), of
/// which at most `MAX_LISTED_IDS` are considered. Anything else is malformed, as the
/// reference treats a non-list (`:1824-1827`).
pub(crate) fn parse_listed_ids(value: Value) -> Result<Vec<TransientId>, SyncError> {
    let items = match value {
        Value::Array(items) => items,
        other => {
            return Err(SyncError::MalformedList(format!(
                "not an array ({})",
                value_kind(&other)
            )));
        }
    };
    if items.len() > MAX_LISTED_IDS {
        debug!(
            "Propagation node listed {} transient ids; considering the first {MAX_LISTED_IDS}",
            items.len()
        );
    }
    items
        .iter()
        .take(MAX_LISTED_IDS)
        .enumerate()
        .map(|(index, item)| match item {
            Value::Binary(bytes) => TransientId::try_from(bytes.as_slice()).map_err(|_| {
                SyncError::MalformedList(format!(
                    "transient id {index} is {} bytes, expected 32",
                    bytes.len()
                ))
            }),
            other => Err(SyncError::MalformedList(format!(
                "transient id {index} is {}, expected binary",
                value_kind(other)
            ))),
        })
        .collect()
}

/// The round 2 reply: a flat array of binary bodies (`LXMRouter.py:1771, 1778`), each
/// `destination hash || encrypted message` with the propagation stamp already stripped.
/// At most `MAX_WANTS_PER_FETCH` are considered, since that is all that was asked for.
pub(crate) fn parse_bodies(value: Value) -> Result<Vec<Vec<u8>>, SyncError> {
    let items = match value {
        Value::Array(items) => items,
        other => {
            return Err(SyncError::MalformedBodies(format!(
                "not an array ({})",
                value_kind(&other)
            )));
        }
    };
    if items.len() > MAX_WANTS_PER_FETCH {
        debug!(
            "Propagation node served {} bodies for at most {MAX_WANTS_PER_FETCH} wanted; considering the first {MAX_WANTS_PER_FETCH}",
            items.len()
        );
    }
    items
        .into_iter()
        .take(MAX_WANTS_PER_FETCH)
        .enumerate()
        .map(|(index, item)| match item {
            Value::Binary(bytes) => Ok(bytes),
            other => Err(SyncError::MalformedBodies(format!(
                "body {index} is {}, expected binary",
                value_kind(&other)
            ))),
        })
        .collect()
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Nil => "nil",
        Value::Boolean(_) => "a boolean",
        Value::Integer(_) => "an integer",
        Value::F32(_) | Value::F64(_) => "a float",
        Value::String(_) => "a string",
        Value::Binary(_) => "binary",
        Value::Array(_) => "an array",
        Value::Map(_) => "a map",
        Value::Ext(..) => "an extension",
    }
}

fn transient_id_of(body: &[u8]) -> TransientId {
    Sha256::digest(body).into()
}

/// The last completed sync. The `/get` protocol has no server-side cursor: the node
/// forgets what it served once round 3 acknowledges it, so this only records when and
/// with whom the last sync happened and how much it brought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncCursor {
    pub node: String,
    pub last_synced_at: SystemTime,
    pub last_received: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreFile {
    version: u64,
    seen: Vec<SeenRecord>,
    delivered: Vec<DeliveredRecord>,
    deferred: Vec<DeferredRecord>,
    cursor: Option<CursorRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeenRecord {
    transient_id: String,
    seen_at: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveredRecord {
    message_id: String,
    delivered_at: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeferredRecord {
    transient_id: String,
    attempts: u8,
    first_seen_at: String,
    /// Defaults to false, so a store written before the field existed loads inside the
    /// same version with every deferral unasked, and the next sync asks for each once.
    #[serde(default)]
    asked: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorRecord {
    node: String,
    last_synced_at: String,
    last_received: u64,
}

enum StoreParse {
    Version(u64),
    Corrupt(String),
}

/// What the file held, validated but not yet bounded.
struct Loaded {
    seen: Vec<(TransientId, SystemTime)>,
    delivered: Vec<([u8; 32], SystemTime)>,
    deferred: Vec<(TransientId, Deferred)>,
    cursor: Option<SyncCursor>,
}

impl Loaded {
    fn empty() -> Self {
        Self {
            seen: Vec::new(),
            delivered: Vec::new(),
            deferred: Vec::new(),
            cursor: None,
        }
    }
}

/// Up to `DEDUP_CAPACITY` 32-byte hashes with when each was recorded, none older than
/// `DEDUP_HORIZON`, the oldest evicted first. `what` names an entry in the log.
struct BoundedSet {
    what: &'static str,
    at: BTreeMap<[u8; 32], SystemTime>,
    by_age: BTreeSet<(SystemTime, [u8; 32])>,
}

impl BoundedSet {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            at: BTreeMap::new(),
            by_age: BTreeSet::new(),
        }
    }

    fn contains(&self, id: &[u8; 32]) -> bool {
        self.at.contains_key(id)
    }

    fn len(&self) -> usize {
        self.at.len()
    }

    /// Oldest first.
    fn iter(&self) -> impl Iterator<Item = &(SystemTime, [u8; 32])> {
        self.by_age.iter()
    }

    fn insert_at(&mut self, id: [u8; 32], recorded_at: SystemTime, now: SystemTime) -> bool {
        self.expire(now);
        if is_past_horizon(recorded_at, now) || self.at.contains_key(&id) {
            return false;
        }
        self.at.insert(id, recorded_at);
        self.by_age.insert((recorded_at, id));
        while self.at.len() > DEDUP_CAPACITY {
            let (_, oldest) = self
                .by_age
                .pop_first()
                .expect("a set over its capacity is not empty");
            self.at.remove(&oldest);
            debug!(
                "Forgot {} {} to stay within {DEDUP_CAPACITY} remembered",
                self.what,
                short(&hex_lower(&oldest))
            );
        }
        true
    }

    fn expire(&mut self, now: SystemTime) {
        while let Some((recorded_at, id)) = self.by_age.first().copied() {
            if !is_past_horizon(recorded_at, now) {
                break;
            }
            self.by_age.remove(&(recorded_at, id));
            self.at.remove(&id);
            debug!(
                "Forgot {} {} seen more than {} days ago",
                self.what,
                short(&hex_lower(&id)),
                DEDUP_HORIZON.as_secs() / (24 * 60 * 60)
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Deferred {
    pub attempts: u8,
    pub first_seen_at: SystemTime,
    /// Whether a path request for the body's sender has gone out. Once it has, later
    /// sightings do not ask again.
    pub asked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deferral {
    /// Left on the node; `attempts` sightings have been deferred so far.
    Retry { attempts: u8 },
    /// Deferred `attempts` times over `held`, at least `MAX_UNKNOWN_SOURCE_DEFERRALS` and
    /// `UNKNOWN_SOURCE_DEFERRAL_HORIZON`; the body is now discarded.
    BudgetSpent { attempts: u8, held: Duration },
}

/// Transient ids already processed, so a body the node serves again (or another node
/// serves) is dropped before it is decrypted; message ids already delivered, so junk
/// filling the transient set cannot make a message deliverable again; transient ids
/// deferred for want of a key; plus the last-sync cursor. Bounded by construction
/// (`DEDUP_CAPACITY`, `DEDUP_HORIZON`, `MAX_DEFERRED_IDS`) and mirrored to
/// `<cache_dir>/mesh/propagation.json`.
pub(crate) struct FetchStore {
    path: PathBuf,
    /// `Some` on every production path; only a test loads a store without it.
    _lock: Option<FetchLock>,
    seen: BoundedSet,
    delivered: BoundedSet,
    deferred: BTreeMap<TransientId, Deferred>,
    cursor: Option<SyncCursor>,
    unsaved_deliveries: bool,
}

impl FetchStore {
    /// Loads the store `lock` guards and holds the lock until the store drops, so no
    /// other fetch reads or writes the file meanwhile. Entries past the horizon at `now`
    /// are dropped and, should the file hold more than the capacity, the oldest beyond
    /// it. A missing file is an empty store. A file from a different layout version is
    /// refused, since the remedy depends on which Coyote wrote it; one that cannot be read
    /// or parsed is moved aside to `<path>.corrupt` with a warning and the store starts
    /// empty, since it is cache and must never keep a fetch from running.
    pub(crate) fn open_locked(lock: FetchLock, now: SystemTime) -> Result<Self, SyncError> {
        let path = lock.store_path.clone();
        Self::read_store(path, Some(lock), now)
    }

    /// `open_locked` on the file at `path`, without the lock.
    #[cfg(test)]
    pub(crate) fn load(path: PathBuf, now: SystemTime) -> Result<Self, SyncError> {
        Self::read_store(path, None, now)
    }

    fn read_store(
        path: PathBuf,
        lock: Option<FetchLock>,
        now: SystemTime,
    ) -> Result<Self, SyncError> {
        let loaded = match fs::read(&path) {
            Ok(bytes) => match parse_store_file(&bytes) {
                Ok(loaded) => loaded,
                Err(StoreParse::Version(found)) => {
                    return Err(SyncError::StoreVersion { path, found });
                }
                Err(StoreParse::Corrupt(what)) => set_aside_corrupt(&path, what),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Loaded::empty(),
            Err(err) => set_aside_corrupt(&path, format!("could not be read: {err}")),
        };
        let mut store = Self {
            path,
            _lock: lock,
            seen: BoundedSet::new("propagated transient"),
            delivered: BoundedSet::new("delivered message"),
            deferred: BTreeMap::new(),
            cursor: loaded.cursor,
            unsaved_deliveries: false,
        };
        for (id, seen_at) in loaded.seen {
            store.seen.insert_at(id, seen_at, now);
        }
        for (id, delivered_at) in loaded.delivered {
            store.delivered.insert_at(id, delivered_at, now);
        }
        store.deferred.extend(loaded.deferred);
        store.evict_deferred();
        Ok(store)
    }

    pub(crate) fn contains(&self, id: &TransientId) -> bool {
        self.seen.contains(id)
    }

    /// Records `id` as processed at `now`, ending any deferral of it; `false` when it was
    /// already there, in which case its original `seen_at` stands, as the reference's cache
    /// keeps first sight (`LXMRouter.py:2849-2853`).
    pub(crate) fn insert(&mut self, id: TransientId, now: SystemTime) -> bool {
        self.deferred.remove(&id);
        self.seen.insert_at(id, now, now)
    }

    pub(crate) fn was_delivered(&self, message_id: &[u8; 32]) -> bool {
        self.delivered.contains(message_id)
    }

    pub(crate) fn record_delivered(&mut self, message_id: [u8; 32], now: SystemTime) -> bool {
        self.unsaved_deliveries = true;
        self.delivered.insert_at(message_id, now, now)
    }

    /// Writes the store if it records a delivery not yet on disk, so a fetch dropped
    /// while it waits on the network does not deliver those bodies again next sync.
    fn persist_deliveries(&mut self) -> Result<(), SyncError> {
        if self.unsaved_deliveries {
            self.persist()?;
            self.unsaved_deliveries = false;
        }
        Ok(())
    }

    /// Counts one more sighting of `id` without a key for its source. Sightings are
    /// deferred until `MAX_UNKNOWN_SOURCE_DEFERRALS` have been and
    /// `UNKNOWN_SOURCE_DEFERRAL_HORIZON` has passed since the first; the next spends the
    /// budget, and the caller records the id as processed instead. `asked` marks the
    /// deferral asked for; an unasked sighting never clears an earlier ask.
    pub(crate) fn defer(&mut self, id: TransientId, now: SystemTime, asked: bool) -> Deferral {
        if let Some(entry) = self.deferred.get_mut(&id) {
            entry.asked |= asked;
            let held = now.duration_since(entry.first_seen_at).unwrap_or_default();
            if entry.attempts >= MAX_UNKNOWN_SOURCE_DEFERRALS
                && held >= UNKNOWN_SOURCE_DEFERRAL_HORIZON
            {
                return Deferral::BudgetSpent {
                    attempts: entry.attempts,
                    held,
                };
            }
            entry.attempts = entry.attempts.saturating_add(1);
            return Deferral::Retry {
                attempts: entry.attempts,
            };
        }
        self.deferred.insert(
            id,
            Deferred {
                attempts: 1,
                first_seen_at: now,
                asked,
            },
        );
        self.evict_deferred();
        Deferral::Retry { attempts: 1 }
    }

    pub(crate) fn deferral_of(&self, id: &TransientId) -> Option<Deferred> {
        self.deferred.get(id).copied()
    }

    fn evict_deferred(&mut self) {
        while self.deferred.len() > MAX_DEFERRED_IDS {
            let oldest = self
                .deferred
                .iter()
                .min_by_key(|(_, entry)| entry.first_seen_at)
                .map(|(id, _)| *id)
                .expect("a table over its capacity is not empty");
            self.deferred.remove(&oldest);
            debug!(
                "Forgot deferred transient {} to stay within {MAX_DEFERRED_IDS} deferred",
                short(&hex_lower(&oldest))
            );
        }
    }

    pub(crate) fn record_sync(&mut self, node: &str, now: SystemTime, received: usize) {
        self.cursor = Some(SyncCursor {
            node: node.to_string(),
            last_synced_at: now,
            last_received: received as u64,
        });
    }

    pub(crate) fn cursor(&self) -> Option<&SyncCursor> {
        self.cursor.as_ref()
    }

    pub(crate) fn len(&self) -> usize {
        self.seen.len()
    }

    pub(crate) fn persist(&self) -> Result<(), SyncError> {
        let file = StoreFile {
            version: PROPAGATION_STORE_VERSION,
            seen: self
                .seen
                .iter()
                .map(|(seen_at, id)| SeenRecord {
                    transient_id: hex_lower(id),
                    seen_at: rfc3339_utc(*seen_at),
                })
                .collect(),
            delivered: self
                .delivered
                .iter()
                .map(|(delivered_at, id)| DeliveredRecord {
                    message_id: hex_lower(id),
                    delivered_at: rfc3339_utc(*delivered_at),
                })
                .collect(),
            deferred: self
                .deferred
                .iter()
                .map(|(id, entry)| DeferredRecord {
                    transient_id: hex_lower(id),
                    attempts: entry.attempts,
                    first_seen_at: rfc3339_utc(entry.first_seen_at),
                    asked: entry.asked,
                })
                .collect(),
            cursor: self.cursor.as_ref().map(|cursor| CursorRecord {
                node: cursor.node.clone(),
                last_synced_at: rfc3339_utc(cursor.last_synced_at),
                last_received: cursor.last_received,
            }),
        };
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|err| SyncError::Store(format!("serialize: {err}")))?;
        write_atomically(&self.path, &json).map_err(|err| SyncError::Store(format!("{err:#}")))
    }
}

fn is_past_horizon(recorded_at: SystemTime, now: SystemTime) -> bool {
    // A time in the future (clock stepped back) reads as just recorded, not as expired.
    now.duration_since(recorded_at).unwrap_or_default() >= DEDUP_HORIZON
}

/// `Version` for a store the caller refuses; `Corrupt` for one it sets aside, which one bad record is enough to make.
fn parse_store_file(bytes: &[u8]) -> Result<Loaded, StoreParse> {
    let file: StoreFile = PROPAGATION_STORE
        .decode_versioned(bytes, Format::Json)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                StoreParse::Corrupt(PROPAGATION_STORE.unversioned_cause_with(&err))
            }
            Undecoded::Version(found) => StoreParse::Version(found),
            Undecoded::Malformed(err) => {
                StoreParse::Corrupt(PROPAGATION_STORE.not_this_version(&err))
            }
        })?;
    let seen = file
        .seen
        .iter()
        .map(|record| {
            Ok((
                hash_field(&record.transient_id, "transient id")?,
                time_field(&record.seen_at, "seen_at")?,
            ))
        })
        .collect::<Result<Vec<_>, StoreParse>>()?;
    let delivered = file
        .delivered
        .iter()
        .map(|record| {
            Ok((
                hash_field(&record.message_id, "message id")?,
                time_field(&record.delivered_at, "delivered_at")?,
            ))
        })
        .collect::<Result<Vec<_>, StoreParse>>()?;
    let deferred = file
        .deferred
        .iter()
        .map(|record| {
            Ok((
                hash_field(&record.transient_id, "transient id")?,
                Deferred {
                    attempts: record.attempts,
                    first_seen_at: time_field(&record.first_seen_at, "first_seen_at")?,
                    asked: record.asked,
                },
            ))
        })
        .collect::<Result<Vec<_>, StoreParse>>()?;
    let cursor = file
        .cursor
        .map(|record| {
            let last_synced_at = time_field(&record.last_synced_at, "last_synced_at")?;
            Ok(SyncCursor {
                node: record.node,
                last_synced_at,
                last_received: record.last_received,
            })
        })
        .transpose()?;
    Ok(Loaded {
        seen,
        delivered,
        deferred,
        cursor,
    })
}

fn hash_field(text: &str, field: &str) -> Result<[u8; 32], StoreParse> {
    hash_from_hex(text).ok_or_else(|| {
        StoreParse::Corrupt(format!(
            "holds a {field} that is not 64 hex digits: '{}'",
            excerpt(text)
        ))
    })
}

fn time_field(text: &str, field: &str) -> Result<SystemTime, StoreParse> {
    parse_rfc3339(text).ok_or_else(|| {
        StoreParse::Corrupt(format!(
            "holds a {field} that is not RFC 3339: '{}'",
            excerpt(text)
        ))
    })
}

fn hash_from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut id = [0u8; 32];
    for (byte, pair) in id.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(id)
}

/// At most 80 characters of a value quoted from the file, so a corrupt file cannot flood
/// the log through its own contents.
fn excerpt(text: &str) -> String {
    const LIMIT: usize = 80;
    match text.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// Warns about a store that cannot be used, renames it to `<path>.corrupt` (replacing any
/// earlier one) and returns the empty state the fetch starts with. A failed rename is only
/// warned about; the file is cache and nothing downstream depends on the move.
fn set_aside_corrupt(path: &Path, what_happened: String) -> Loaded {
    let aside = path.with_extension("json.corrupt");
    warn!(
        "Propagation fetch state '{}' {}. Starting with an empty store; already fetched messages may be delivered again. The file is kept at '{}'.",
        path.display(),
        redact_hashes(&what_happened),
        aside.display()
    );
    if let Err(err) = fs::rename(path, &aside) {
        warn!(
            "Failed to move the unusable propagation fetch state '{}' to '{}': {}",
            path.display(),
            aside.display(),
            redact_hashes(&err.to_string())
        );
    }
    Loaded::empty()
}

/// Why one fetched body went no further, in the order the checks run. `process` decides
/// from the verdict what the store remembers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Discard {
    /// Longer than `MAX_FETCHED_MESSAGE_BYTES`; refused before anything read it.
    Oversize { len: usize },
    /// Shorter than `MIN_FETCHED_MESSAGE_BYTES`; cannot hold a message.
    Undersize { len: usize },
    /// Its transient id, or once decrypted its message id, was already in the store.
    Duplicate,
    /// Not addressed to us, not decryptable to us, or not a message once decrypted.
    Undecryptable(String),
    /// No announced public key matches the `lxmf.delivery` hash it names as its source.
    /// Deferred rather than recorded: the node keeps the body for a later fetch. `asked`
    /// when this node asked the mesh for the source's announce while screening it.
    UnknownSource { asked: bool },
    /// `UnknownSource` once more after `MAX_UNKNOWN_SOURCE_DEFERRALS` deferrals and
    /// `UNKNOWN_SOURCE_DEFERRAL_HORIZON`; recorded and acknowledged like any other discard.
    UnknownSourceBudgetSpent,
    /// The signature does not verify against the key the claimed source announced.
    BadSignature,
    /// The signer is not on the trust list.
    UntrustedSource,
    /// The signer is blocked on the trust list.
    BlockedSource,
    /// Passed every check here but refused by the stage it was routed to. Recorded and
    /// acknowledged as a delivered body is, since serving it again changes nothing.
    Dropped,
}

impl Discard {
    /// Whether the body's transient id is recorded as processed, making the node's next
    /// listing of it a `have`. A body refused on length was never read, a duplicate is
    /// recorded already, and an unknown source is deferred instead.
    fn is_recorded(&self) -> bool {
        !matches!(
            self,
            Self::Oversize { .. }
                | Self::Undersize { .. }
                | Self::Duplicate
                | Self::UnknownSource { .. }
        )
    }
}

impl fmt::Display for Discard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oversize { len } => {
                write!(
                    f,
                    "{len} bytes, above the {MAX_FETCHED_MESSAGE_BYTES}-byte limit"
                )
            }
            Self::Undersize { len } => {
                write!(
                    f,
                    "{len} bytes, below the {MIN_FETCHED_MESSAGE_BYTES}-byte minimum"
                )
            }
            Self::Duplicate => write!(f, "already processed"),
            Self::Undecryptable(reason) => write!(f, "not a message for us: {reason}"),
            Self::UnknownSource { .. } => {
                write!(f, "no public key known for the claimed source")
            }
            Self::UnknownSourceBudgetSpent => write!(
                f,
                "no public key known for the claimed source after {MAX_UNKNOWN_SOURCE_DEFERRALS} or more deferrals over at least {} s; giving up on it",
                UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs()
            ),
            Self::BadSignature => {
                write!(f, "signature does not verify against the claimed source")
            }
            Self::UntrustedSource => write!(f, "signer is not trusted"),
            Self::BlockedSource => write!(f, "signer is blocked"),
            Self::Dropped => write!(f, "refused by the stage it was routed to"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BodyOutcome {
    Delivered,
    /// Handed over as presence rather than mail, a farewell: recorded and acknowledged
    /// as a delivered body is.
    Presence,
    /// Left on the node for a later fetch: neither recorded nor acknowledged. `asked` when
    /// this fetch asked the mesh for the sender's announce before deferring it.
    Deferred {
        attempts: u8,
        asked: bool,
    },
    Discarded(Discard),
    /// Left on the node for another reader of this identity's mailbox, as the hold
    /// policy decided: neither recorded nor acknowledged, and never delivered here.
    LeftForSession,
}

/// What came of asking the mesh for a sender's announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceAsk {
    /// A path request went out; `true` when an answer arrived within the wait.
    Asked(bool),
    /// No peer table row derives the sender, so there is no destination to ask for.
    NotInTable,
    /// The fetch's key-lookup deadline could not cover a full path request, so none went
    /// out and the sender stays unasked for a later sync.
    NoTimeLeft,
}

/// Turns the `lxmf.delivery` hash a message names as its source into the public key that
/// must have signed it. Async because the production lookup asks the transport.
#[async_trait]
pub(crate) trait SourceKeys: Send + Sync {
    async fn identity_for(&self, source: &AddressHash) -> Result<Option<Identity>, RequestError>;

    /// Asks the mesh for the announce that would make `identity_for(source)` answer, and
    /// waits for it within the lookup's bound.
    async fn ask_for_source(&self, _source: &AddressHash) -> Result<SourceAsk, RequestError> {
        Ok(SourceAsk::NotInTable)
    }
}

/// Keys from the peer table and the transport's announce cache. A Coyote peer announces
/// its own destination rather than `lxmf.delivery`, so the peer table's rows are resolved
/// once, up front, to the identities behind them and indexed by the delivery hash each
/// derives: a key the table kept and verified first, so a peer heard before a restart
/// resolves with no announce since, else the one the transport holds. A reference LXMF
/// peer announces `lxmf.delivery` itself, so its source hash is looked up in the
/// transport directly. Every row also maps the delivery hash its identity hash derives to
/// its destination, which is what `ask_for_source` asks the mesh for; the table is
/// bounded, so both indexes are.
struct TransportKeys<'a> {
    transport: &'a Transport,
    deadline: Deadline,
    by_delivery: HashMap<AddressHash, Identity>,
    destination_by_delivery: HashMap<AddressHash, AddressHash>,
}

impl<'a> TransportKeys<'a> {
    async fn build(
        transport: &'a Transport,
        peers: &PeerTable,
        deadline: Deadline,
    ) -> Result<Self, RequestError> {
        let mut by_delivery = HashMap::new();
        let mut destination_by_delivery = HashMap::new();
        for record in peers.snapshot() {
            let Some(hex) = canonical_hash(&record.destination_hash) else {
                continue;
            };
            let Ok(destination) = AddressHash::new_from_hex_string(&hex) else {
                continue;
            };
            if let Some(identity_hash) = canonical_hash(&record.identity_hash)
                .and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
            {
                destination_by_delivery.insert(lxmf_delivery_hash_of(&identity_hash), destination);
            }
            let identity = match record.verified_destination() {
                Some(desc) => Some(desc.identity),
                None => {
                    deadline
                        .bound_locally(GET_PATH, transport.destination_identity(&destination))
                        .await?
                }
            };
            if let Some(identity) = identity {
                by_delivery.insert(lxmf_delivery_hash(&identity), identity);
            }
        }
        Ok(Self {
            transport,
            deadline,
            by_delivery,
            destination_by_delivery,
        })
    }
}

#[async_trait]
impl SourceKeys for TransportKeys<'_> {
    /// The index first, then the transport under the source hash itself, then under the
    /// destination a peer table row maps it to, which an answered `ask_for_source` fills.
    async fn identity_for(&self, source: &AddressHash) -> Result<Option<Identity>, RequestError> {
        if let Some(identity) = self.by_delivery.get(source) {
            return Ok(Some(*identity));
        }
        if let Some(identity) = self
            .deadline
            .bound_locally(GET_PATH, self.transport.destination_identity(source))
            .await?
        {
            return Ok(Some(identity));
        }
        let Some(destination) = self.destination_by_delivery.get(source) else {
            return Ok(None);
        };
        let identity = self
            .deadline
            .bound_locally(GET_PATH, self.transport.destination_identity(destination))
            .await?;
        Ok(identity.filter(|identity| lxmf_delivery_hash(identity) == *source))
    }

    /// A path request for the destination of the peer table row whose identity derives
    /// `source`. The answer is an announce, which the transport and the announce loop
    /// file as they file any other. Every ask in one fetch shares the key-lookup deadline,
    /// so an ask that could not wait out a full path request with headroom is skipped
    /// rather than let the deadline expire and fail the whole fetch; that body defers
    /// unasked instead. The headroom check is what lets the wait carry the local label: the
    /// path request has its own timeout well inside the deadline, so the deadline itself
    /// only expires when this node runs late.
    async fn ask_for_source(&self, source: &AddressHash) -> Result<SourceAsk, RequestError> {
        let Some(destination) = self.destination_by_delivery.get(source) else {
            return Ok(SourceAsk::NotInTable);
        };
        if self.deadline.remaining() <= PATH_REQUEST_TIMEOUT + SOURCE_ASK_HEADROOM {
            return Ok(SourceAsk::NoTimeLeft);
        }
        let answer = self
            .deadline
            .bound_locally(
                GET_PATH,
                self.transport
                    .resolve_destination(destination, PATH_REQUEST_TIMEOUT),
            )
            .await?;
        Ok(SourceAsk::Asked(answer.is_some()))
    }
}

pub(crate) struct BodyPipeline<'a> {
    pub recipient: &'a CorePrivateIdentity,
    /// The recipient's `lxmf.delivery` hash, which every body for us starts with in
    /// cleartext.
    pub delivery: AddressHash,
    pub keys: &'a dyn SourceKeys,
    pub trust: &'a TrustStore,
    pub sink: &'a dyn InboundSink,
    /// Asked of every message that passed the checks, before it is recorded or delivered.
    pub hold: &'a dyn HoldPolicy,
    pub node: &'a str,
    /// The sources this fetch has asked the mesh for or found nothing to ask for, so one
    /// sender's bodies cost one ask however many of them the node serves. A skip for
    /// want of time is not kept, since it says nothing about the sender.
    pub asked: Mutex<HashMap<AddressHash, SourceAsk>>,
    /// The fetch's own stop: an ask waits on the network, so a stop that fires during
    /// one ends that wait at once and the body defers unasked, as when the time is
    /// spent, while the loop runs on to persist what it recorded.
    pub cancel: CancellationToken,
}

pub(crate) fn check_bounds(body: &[u8]) -> Result<(), Discard> {
    if body.len() > MAX_FETCHED_MESSAGE_BYTES {
        return Err(Discard::Oversize { len: body.len() });
    }
    if body.len() < MIN_FETCHED_MESSAGE_BYTES {
        return Err(Discard::Undersize { len: body.len() });
    }
    Ok(())
}

impl BodyPipeline<'_> {
    /// Bounds, dedups, decrypts, resolves and verifies the signer, consults the trust list,
    /// asks the hold policy, then delivers. Dedup runs before decryption as in the
    /// reference (`LXMRouter.py:2849-2853`) on the transient id, and again on the message
    /// id once decrypted (`:2239-2250`). The verdict decides what the store remembers: a
    /// delivered or discarded body's transient id is recorded (`:2851-2853`) so it is not
    /// tried again, except one refused on length, which was never read; a body whose
    /// source has no known key is deferred instead and left unrecorded, so the node keeps
    /// serving it until a key turns up or the deferral budget is spent. A body the hold
    /// policy leaves for another reader is not recorded either, since a recorded id is
    /// purged from the node on the next fetch of any reader. The signature is checked
    /// before the trust list is consulted, so the trust list is only ever asked about a
    /// proven signer. Only a transport wait that expires is an error; every verdict about
    /// the body is an outcome.
    pub(crate) async fn process(
        &self,
        body: &[u8],
        store: &mut FetchStore,
        now: SystemTime,
    ) -> Result<BodyOutcome, RequestError> {
        let transient_id = transient_id_of(body);
        match self.screen(body, &transient_id, store).await? {
            Ok(message) => {
                if let Some(reader) = self.hold.leave_on_node(&message) {
                    debug!(
                        "Propagation fetch from {}: left transient {} on the node for {reader}",
                        self.node,
                        short(&hex_lower(&transient_id))
                    );
                    return Ok(BodyOutcome::LeftForSession);
                }
                store.insert(transient_id, now);
                store.record_delivered(message.message_id, now);
                Ok(match self.sink.deliver(message) {
                    Delivery::Delivered => BodyOutcome::Delivered,
                    Delivery::Presence => BodyOutcome::Presence,
                    Delivery::Dropped => BodyOutcome::Discarded(Discard::Dropped),
                })
            }
            Err(unknown @ Discard::UnknownSource { asked }) => {
                match store.defer(transient_id, now, asked) {
                    Deferral::Retry { attempts } => {
                        let ask_note = if asked {
                            format!("; {ASKED_FOR_SOURCE}")
                        } else {
                            String::new()
                        };
                        debug!(
                            "Propagation fetch from {}: deferred transient {}: {unknown}{ask_note}, sighting {attempts} (kept for at least {MAX_UNKNOWN_SOURCE_DEFERRALS} sightings and {} s)",
                            self.node,
                            short(&hex_lower(&transient_id)),
                            UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs()
                        );
                        Ok(BodyOutcome::Deferred { attempts, asked })
                    }
                    Deferral::BudgetSpent { attempts, held } => {
                        store.insert(transient_id, now);
                        warn!(
                            "Propagation fetch from {}: giving up on transient {} after {attempts} deferrals over {} s; no key for its claimed source",
                            self.node,
                            short(&hex_lower(&transient_id)),
                            held.as_secs()
                        );
                        Ok(BodyOutcome::Discarded(Discard::UnknownSourceBudgetSpent))
                    }
                }
            }
            Err(discard) => Ok(self.discard(transient_id, discard, store, now)),
        }
    }

    fn discard(
        &self,
        transient_id: TransientId,
        discard: Discard,
        store: &mut FetchStore,
        now: SystemTime,
    ) -> BodyOutcome {
        if discard.is_recorded() {
            store.insert(transient_id, now);
        }
        debug!(
            "Propagation fetch from {}: discarded transient {}: {discard}",
            self.node,
            short(&hex_lower(&transient_id))
        );
        BodyOutcome::Discarded(discard)
    }

    /// Asks the mesh once per source per fetch, and only for a body not asked for at an
    /// earlier sync: asking again at every sync would put a path request on the mesh each
    /// time for a sender that may never return. A body skipped for want of time or past
    /// `MAX_SOURCE_ASKS_PER_FETCH` stays unasked, so a later sync asks. An answered ask
    /// is followed by one more key lookup. `Err(asked)` when the key is still unknown.
    /// The bodies delivered so far are written to disk before an ask waits on the
    /// network; if they cannot be, the ask is skipped rather than risk delivering them
    /// twice, and the write after the body loop reports the failure. A stop during the
    /// ask, or before it, reads as `NoTimeLeft`: nothing is learned about the sender, so
    /// the next sync asks.
    async fn ask_then_retry(
        &self,
        source: &AddressHash,
        transient_id: &TransientId,
        store: &mut FetchStore,
    ) -> Result<Result<Identity, bool>, RequestError> {
        if store
            .deferral_of(transient_id)
            .is_some_and(|deferral| deferral.asked)
        {
            return Ok(Err(false));
        }
        let source_full = source.to_hex_string();
        let source_hex = short(&source_full);
        let earlier = self.asked.lock().get(source).copied();
        let ask = match earlier {
            Some(ask) => return Ok(Err(matches!(ask, SourceAsk::Asked(_)))),
            None if self.asks_made() >= MAX_SOURCE_ASKS_PER_FETCH => {
                debug!(
                    "Propagation fetch from {}: claimed source {source_hex} not asked for yet: this fetch already asked the mesh for {MAX_SOURCE_ASKS_PER_FETCH} senders; a later sync asks",
                    self.node
                );
                return Ok(Err(false));
            }
            None => {
                if let Err(err) = store.persist_deliveries() {
                    debug!(
                        "Propagation fetch from {}: claimed source {source_hex} not asked for yet: the messages delivered so far could not be saved first ({}); a later sync asks",
                        self.node,
                        redact_hashes(&err.to_string())
                    );
                    return Ok(Err(false));
                }
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => SourceAsk::NoTimeLeft,
                    ask = self.keys.ask_for_source(source) => ask?,
                }
            }
        };
        if ask != SourceAsk::NoTimeLeft {
            self.asked.lock().insert(*source, ask);
        }
        match ask {
            SourceAsk::Asked(true) => Ok(self.keys.identity_for(source).await?.ok_or(true)),
            SourceAsk::Asked(false) => {
                debug!(
                    "Propagation fetch from {}: asked the mesh for claimed source {source_hex}, and no announce arrived within {} s",
                    self.node,
                    PATH_REQUEST_TIMEOUT.as_secs()
                );
                Ok(Err(true))
            }
            SourceAsk::NotInTable => {
                debug!(
                    "Propagation fetch from {}: claimed source {source_hex} is not in the peer table, so there is no destination to ask the mesh for",
                    self.node
                );
                Ok(Err(false))
            }
            SourceAsk::NoTimeLeft if self.cancel.is_cancelled() => {
                debug!(
                    "Propagation fetch from {}: claimed source {source_hex} not asked for yet: the fetch was stopped; the next sync asks",
                    self.node
                );
                Ok(Err(false))
            }
            SourceAsk::NoTimeLeft => {
                debug!(
                    "Propagation fetch from {}: claimed source {source_hex} not asked for yet: this fetch's key-lookup time is nearly spent; the next sync asks",
                    self.node
                );
                Ok(Err(false))
            }
        }
    }

    fn asks_made(&self) -> usize {
        self.asked
            .lock()
            .values()
            .filter(|ask| matches!(ask, SourceAsk::Asked(_)))
            .count()
    }

    async fn screen(
        &self,
        body: &[u8],
        transient_id: &TransientId,
        store: &mut FetchStore,
    ) -> Result<Result<InboundMessage, Discard>, RequestError> {
        if let Err(discard) = check_bounds(body) {
            return Ok(Err(discard));
        }
        if store.contains(transient_id) {
            return Ok(Err(Discard::Duplicate));
        }
        if body[..self.delivery.as_slice().len()] != *self.delivery.as_slice() {
            return Ok(Err(Discard::Undecryptable(
                "addressed to another session".to_string(),
            )));
        }
        let (wire, plain) = match unpack_paper_keeping_bytes(body, self.recipient) {
            Ok(unpacked) => unpacked,
            Err(err) => return Ok(Err(Discard::Undecryptable(err.to_string()))),
        };
        let message_id = match wire.try_message_id() {
            Ok(id) => id,
            Err(err) => return Ok(Err(Discard::Undecryptable(err.to_string()))),
        };
        if store.was_delivered(&message_id) {
            return Ok(Err(Discard::Duplicate));
        }
        let source = AddressHash::new(wire.source);
        let identity = match self.keys.identity_for(&source).await? {
            Some(identity) => identity,
            None => match self.ask_then_retry(&source, transient_id, store).await? {
                Ok(identity) => identity,
                Err(asked) => return Ok(Err(Discard::UnknownSource { asked })),
            },
        };
        if wire.verify(&to_core_identity(&identity)) != Ok(true) {
            return Ok(Err(Discard::BadSignature));
        }
        let identity_hex = identity.address_hash.to_hex_string();
        match self.trust.identity_standing(&identity_hex) {
            IdentityStanding::Unknown => return Ok(Err(Discard::UntrustedSource)),
            IdentityStanding::Blocked => return Ok(Err(Discard::BlockedSource)),
            IdentityStanding::Trusted { .. } => {}
        }
        let stamp_value = invalid_stamp_value(
            wire.payload.stamp.as_deref().map(Vec::as_slice),
            &message_id,
        );
        debug!(
            "Propagation fetch from {}: transient {} stamp cost demanded {REQUIRED_DELIVERY_STAMP_COST} supplied {}",
            self.node,
            short(&hex_lower(transient_id)),
            stamp_value.map_or_else(|| "none".to_string(), |value| value.to_string())
        );
        Ok(Ok(InboundMessage {
            transient_id: *transient_id,
            message_id,
            source_identity_hash: identity_hex,
            source_delivery_hash: source.to_hex_string(),
            timestamp: wire.payload.timestamp,
            title: wire.payload.title.map(|bytes| bytes.into_vec()),
            content: wire.payload.content.map(|bytes| bytes.into_vec()),
            fields: wire.payload.fields,
            raw_fields: payload_fields(&plain),
            stamp_value,
        }))
    }
}

/// `WireMessage::unpack_paper`, which keeps none of what it decrypts, written out so the
/// decrypted message comes back beside what it decoded to: `destination || source ||
/// signature || payload`. It fails as the library does, error texts included.
fn unpack_paper_keeping_bytes(
    paper: &[u8],
    recipient: &CorePrivateIdentity,
) -> Result<(WireMessage, Vec<u8>), LxmfError> {
    if paper.len() <= DESTINATION_LENGTH + PUBLIC_KEY_LENGTH {
        return Err(LxmfError::Decode("paper message too short".into()));
    }
    let decrypted = decrypt_with_identity(
        &to_transport_private_identity(recipient),
        recipient.address_hash().as_slice(),
        &paper[DESTINATION_LENGTH..],
    )
    .map_err(|err| LxmfError::Decode(format!("paper message decrypt failed: {err:?}")))?;
    let mut wire = Vec::with_capacity(DESTINATION_LENGTH + decrypted.len());
    wire.extend_from_slice(&paper[..DESTINATION_LENGTH]);
    wire.extend_from_slice(&decrypted);
    let message = WireMessage::unpack(&wire)?;
    Ok((message, wire))
}

/// The payload's `fields` element as sent, `None` when it is nil or absent as
/// `Payload::from_msgpack` reads it.
fn payload_fields(wire: &[u8]) -> Option<Vec<u8>> {
    let payload = wire.get(2 * DESTINATION_LENGTH + SIGNATURE_LENGTH..)?;
    let items = array_items(payload, 4)?;
    let fields = items.get(3).filter(|fields| !is_nil(fields))?;
    Some(fields.to_vec())
}

/// `wait` on the node, unless `cancel` fires first. Only the waits on the node are
/// cancelled this way: the body loop between rounds 2 and 3 runs to its end, its asks of
/// the mesh cut short by the same token, so what it records is persisted however the fetch
/// ends. The token is polled first, so a stopped fetch reads as `Cancelled` rather than
/// the `LinkClosed` or `Timeout` the library's receipt would report later.
async fn unless_cancelled<T>(
    cancel: &CancellationToken,
    wait: impl Future<Output = Result<T, RequestError>>,
    failed: impl Fn(RequestError) -> SyncError,
) -> Result<T, SyncError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SyncError::Cancelled),
        outcome = wait => outcome.map_err(failed),
    }
}

/// One sync with `node`: link, identify once, then the three rounds on that link. The
/// store is loaded by the caller and persisted here once the bodies are processed, before
/// round 3 goes out and whether or not the processing completed, so a crash or error
/// between the two leaves the ids remembered and the node still holding the bodies, and
/// the next fetch purges them as `haves` instead of receiving them again. `cancel` firing
/// abandons the fetch at whichever wait on the node it is in, with `Cancelled`; between
/// those waits it runs on, so what was recorded always reaches the disk.
///
/// `hold` is asked of every message that passes the checks; one it leaves for another
/// reader of the mailbox goes into `left`, which this fetch and later ones neither ask
/// for again nor name as `haves`, so the node keeps it for that reader.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch(
    transport: &Transport,
    identity: &TransportIdentity,
    node: &PropagationNode,
    peers: &PeerTable,
    trust: &TrustStore,
    store: &mut FetchStore,
    sink: &dyn InboundSink,
    hold: &dyn HoldPolicy,
    left: &Mutex<LeftIds>,
    options: &FetchOptions,
    cancel: CancellationToken,
) -> Result<FetchReport, SyncError> {
    let node_hex = node.destination.address_hash.to_hex_string();
    let node_short = short(&node_hex);
    let identity_hex = identity.as_identity().address_hash.to_hex_string();
    let failed =
        |err: RequestError| fetch_error(err, node_short, &identity_hex, options.retry_every);
    let mut report = FetchReport::new(node_hex.clone());

    if let Some(cursor) = store.cursor() {
        debug!(
            "Propagation fetch from {node_short}: last synced with {} at {} receiving {}, {} transient ids remembered",
            short(&cursor.node),
            rfc3339_utc(cursor.last_synced_at),
            cursor.last_received,
            store.len()
        );
    }

    let link = unless_cancelled(
        &cancel,
        link_to(
            transport,
            identity,
            &node.destination,
            GET_PATH,
            Deadline::after(options.link_timeout).with_path_requested(options.path_requested),
        ),
        failed,
    )
    .await?;
    debug!(
        "Propagation fetch from {node_short}: identified as {}, round 1 list requested",
        short(&identity_hex)
    );
    let listed = unless_cancelled(
        &cancel,
        request_on_link(
            transport,
            &link,
            GET_PATH,
            list_request(),
            options.request_timeout,
        ),
        |err| round_one_error(err, node_short, &identity_hex, options.retry_every),
    )
    .await?;
    let ids = parse_listed_ids(listed)?;
    report.listed = ids.len();
    if ids.is_empty() {
        debug!("Propagation fetch from {node_short}: listed 0, nothing to fetch");
        store.record_sync(&node_hex, SystemTime::now(), 0);
        store.persist()?;
        return Ok(report);
    }

    let mut wants = Vec::new();
    let mut haves = Vec::new();
    {
        let left = left.lock();
        for id in &ids {
            if store.contains(id) {
                haves.push(*id);
            } else if left.contains(id) {
                report.left_for_session += 1;
            } else if wants.len() < MAX_WANTS_PER_FETCH {
                wants.push(*id);
            }
        }
    }
    report.wanted = wants.len();
    debug!(
        "Propagation fetch from {node_short}: listed {}, wanting {}, have {}",
        ids.len(),
        wants.len(),
        haves.len()
    );
    if report.left_for_session > 0 {
        debug!(
            "Propagation fetch from {node_short}: not asking again for {} left on the propagation node for another session",
            report.left_for_session
        );
    }
    debug!(
        "Propagation fetch from {node_short}: round 2 requested {} bodies within {FETCH_TRANSFER_LIMIT_KB} kB",
        wants.len()
    );
    let served = unless_cancelled(
        &cancel,
        request_on_link(
            transport,
            &link,
            GET_PATH,
            get_request(&wants, &haves),
            options.request_timeout,
        ),
        failed,
    )
    .await?;
    let bodies = parse_bodies(served)?;
    report.received = bodies.len();
    debug!(
        "Propagation fetch from {node_short}: received {} bodies ({} bytes)",
        bodies.len(),
        bodies.iter().map(Vec::len).sum::<usize>()
    );
    if bodies.is_empty() {
        store.record_sync(&node_hex, SystemTime::now(), 0);
        store.persist()?;
        return Ok(report);
    }

    let keys = TransportKeys::build(transport, peers, Deadline::after(options.request_timeout))
        .await
        .map_err(failed)?;
    let recipient = to_core_private_identity(identity);
    let pipeline = BodyPipeline {
        recipient: &recipient,
        delivery: lxmf_delivery_hash(identity.as_identity()),
        keys: &keys,
        trust,
        sink,
        hold,
        node: node_short,
        asked: Mutex::default(),
        cancel: cancel.clone(),
    };
    let acks = process_and_persist(
        &pipeline,
        &bodies,
        store,
        left,
        &mut report,
        &node_hex,
        failed,
    )
    .await?;

    debug!(
        "Propagation fetch from {node_short}: round 3 acknowledging {} bodies, leaving {} deferred on the node",
        acks.len(),
        report.deferred
    );
    let left_now = report.left_received();
    if left_now > 0 {
        debug!(
            "Propagation fetch from {node_short}: round 3 also leaves {left_now} on the node for another session"
        );
    }
    unless_cancelled(
        &cancel,
        request_on_link(
            transport,
            &link,
            GET_PATH,
            ack_request(&acks),
            options.request_timeout,
        ),
        failed,
    )
    .await?;
    report.acknowledged = acks.len();
    debug!(
        "Propagation fetch from {node_short}: round 3 acknowledged {}; delivered {}, presence {}, duplicates {}, discarded {}, deferred {}",
        report.acknowledged,
        report.delivered,
        report.presence,
        report.duplicates,
        report.discarded,
        report.deferred
    );
    Ok(report)
}

/// Persists the store before the loop's outcome is looked at, so what it recorded survives
/// a transport error inside it; the sync is only recorded when the loop completed. Returns
/// the ids round 3 tells the node to delete: every body but the deferred and left ones,
/// each id once however often it was served. The body loop is non-cancellable by design,
/// so cancellation is not a loop exit path; aborting the `fetch_propagated` future
/// mid-loop skips the persist here, but not the one `ask_then_retry` makes before waiting
/// on the network, so only the bodies since the last ask can be delivered again.
async fn process_and_persist(
    pipeline: &BodyPipeline<'_>,
    bodies: &[Vec<u8>],
    store: &mut FetchStore,
    left: &Mutex<LeftIds>,
    report: &mut FetchReport,
    node_hex: &str,
    failed: impl Fn(RequestError) -> SyncError,
) -> Result<Vec<TransientId>, SyncError> {
    let processed = process_bodies(pipeline, bodies, store, left, report).await;
    if processed.is_ok() {
        store.record_sync(node_hex, SystemTime::now(), bodies.len());
    }
    store.persist()?;
    processed.map_err(failed)
}

async fn process_bodies(
    pipeline: &BodyPipeline<'_>,
    bodies: &[Vec<u8>],
    store: &mut FetchStore,
    left: &Mutex<LeftIds>,
    report: &mut FetchReport,
) -> Result<Vec<TransientId>, RequestError> {
    let mut acks = Vec::with_capacity(bodies.len());
    for body in bodies {
        match pipeline.process(body, store, SystemTime::now()).await? {
            BodyOutcome::Delivered => report.delivered += 1,
            BodyOutcome::Presence => report.presence += 1,
            BodyOutcome::Deferred { asked, .. } => {
                report.deferred += 1;
                if asked {
                    report.deferred_after_ask += 1;
                }
                continue;
            }
            BodyOutcome::LeftForSession => {
                if left.lock().insert(transient_id_of(body)) {
                    report.left_for_session += 1;
                }
                continue;
            }
            BodyOutcome::Discarded(Discard::Duplicate) => report.duplicates += 1,
            BodyOutcome::Discarded(_) => report.discarded += 1,
        }
        let id = transient_id_of(body);
        if !acks.contains(&id) {
            acks.push(id);
        }
    }
    Ok(acks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::access::{AccessRouting, AccessSurface, access_message, validate_access};
    use crate::mesh::destination_address;
    use crate::mesh::events::MeshHooks;
    use crate::mesh::knock::{
        KnockGate, KnockIntro, KnockRouting, KnockSurface, RecordingSurface, knock_message,
    };
    use crate::mesh::knocks::KnockCache;
    use crate::mesh::message::{
        OutboundPeer, PeerKind, PeerRouting, PeerSurface, farewell_message, peer_lxmf_message,
        unix_now,
    };
    use crate::mesh::node::{MeshSlot, transport_config};
    use crate::mesh::peers::PeerSighting;
    use crate::mesh::pending::{InboundKind, InboundStore};
    use crate::mesh::propagation::{OutboundMessage, build_signed_message};
    use crate::mesh::request::{OriginName, left_mesh_hint_when, request_frame};
    use crate::mesh::session_destination_name;
    use crate::mesh::test_support::{
        TempDir, TrustList, read_source, rust_sources, siblings_of, t_epoch, warning_naming,
    };
    use crate::supervisor::mailbox::EnvelopePayload;
    use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};

    use lxmf_core::message::Payload;
    use lxmf_core::stamp::generate_stamp;
    use parking_lot::Mutex;
    use rns_transport::identity_bridge::to_transport_identity;
    use rns_transport::rand_core::OsRng;
    use std::sync::{Arc, Weak};

    fn packed(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    /// Takes every message, as a mailbox with a single reader does.
    struct TakeAll;

    impl HoldPolicy for TakeAll {
        fn leave_on_node(&self, _message: &InboundMessage) -> Option<String> {
            None
        }
    }

    /// Leaves every message whose content is `content`, and counts what it was asked.
    struct LeaveContent {
        content: &'static [u8],
        asked: Mutex<usize>,
    }

    impl LeaveContent {
        fn new(content: &'static [u8]) -> Self {
            Self {
                content,
                asked: Mutex::new(0),
            }
        }
    }

    impl HoldPolicy for LeaveContent {
        fn leave_on_node(&self, message: &InboundMessage) -> Option<String> {
            *self.asked.lock() += 1;
            (message.content.as_deref() == Some(self.content)).then(|| "the other one".to_string())
        }
    }

    fn id(byte: u8) -> TransientId {
        [byte; 32]
    }

    /// `bin 32` of `id`, as msgpack writes a 32-byte binary.
    fn bin32(id: &TransientId) -> Vec<u8> {
        let mut out = vec![0xc4, 0x20];
        out.extend_from_slice(id);
        out
    }

    /// The reference's round 2 body for `wants`, `haves` and the default limit, hand-packed.
    fn expected_get(wants: &[TransientId], haves: &[TransientId]) -> Vec<u8> {
        let mut out = vec![0x93];
        for ids in [wants, haves] {
            assert!(ids.len() < 16, "fixarray only");
            out.push(0x90 | ids.len() as u8);
            for id in ids {
                out.extend(bin32(id));
            }
        }
        out.extend([0xcc, 0xf0]);
        out
    }

    /// The reference's round 3 body for `haves`, hand-packed.
    fn expected_ack(haves: &[TransientId]) -> Vec<u8> {
        assert!(haves.len() < 16, "fixarray only");
        let mut out = vec![0x92, 0xc0, 0x90 | haves.len() as u8];
        for id in haves {
            out.extend(bin32(id));
        }
        out
    }

    #[test]
    fn request_bodies_match_the_reference_bytes() {
        assert_eq!(packed(&list_request()), [0x92, 0xc0, 0xc0]);

        let mut round2 = vec![0x93, 0x91];
        round2.extend(bin32(&id(0xaa)));
        round2.push(0x91);
        round2.extend(bin32(&id(0xbb)));
        round2.extend([0xcc, 0xf0]);
        assert_eq!(packed(&get_request(&[id(0xaa)], &[id(0xbb)])), round2);
        assert_eq!(round2, expected_get(&[id(0xaa)], &[id(0xbb)]));
        assert_eq!(
            FETCH_TRANSFER_LIMIT_KB, 240,
            "the trailing cc f0 is the limit"
        );

        let mut round3 = vec![0x92, 0xc0, 0x91];
        round3.extend(bin32(&id(0xbb)));
        assert_eq!(packed(&ack_request(&[id(0xbb)])), round3);
        assert_eq!(round3, expected_ack(&[id(0xbb)]));

        // Empty wants with haves still goes out, so the node purges the haves.
        let mut purge_only = vec![0x93, 0x90, 0x91];
        purge_only.extend(bin32(&id(0xcc)));
        purge_only.extend([0xcc, 0xf0]);
        assert_eq!(packed(&get_request(&[], &[id(0xcc)])), purge_only);
    }

    #[test]
    fn request_frame_around_a_round_is_time_path_hash_and_body() {
        let frame = request_frame(GET_PATH, list_request()).encode();
        assert_eq!(frame.len(), 1 + 9 + 18 + 3);
        assert_eq!(frame[0], 0x93);
        assert_eq!(frame[1], 0xcb);
        assert_eq!(&frame[10..12], &[0xc4, 0x10]);
        assert_eq!(&frame[12..28], &Sha256::digest(b"/get")[..16]);
        assert_eq!(&frame[28..], &[0x92, 0xc0, 0xc0]);
    }

    fn list_error(value: Value) -> String {
        match parse_listed_ids(value) {
            Ok(ids) => panic!("expected a malformed list, parsed {} ids", ids.len()),
            Err(SyncError::MalformedList(reason)) => reason,
            Err(other) => panic!("expected MalformedList, got {other:?}"),
        }
    }

    #[test]
    fn listed_ids_refuse_anything_but_32_byte_binaries() {
        assert_eq!(list_error(Value::Nil), "not an array (nil)");
        assert_eq!(list_error(Value::from(7)), "not an array (an integer)");
        assert_eq!(
            list_error(Value::Binary(vec![0; 32])),
            "not an array (binary)"
        );
        assert_eq!(
            list_error(Value::Array(vec![
                Value::Binary(id(1).to_vec()),
                Value::from("x"),
            ])),
            "transient id 1 is a string, expected binary"
        );
        assert_eq!(
            list_error(Value::Array(vec![Value::Binary(vec![0; 31])])),
            "transient id 0 is 31 bytes, expected 32"
        );
        assert_eq!(
            list_error(Value::Array(vec![Value::Binary(vec![0; 33])])),
            "transient id 0 is 33 bytes, expected 32"
        );
        assert_eq!(
            parse_listed_ids(Value::Array(vec![])).unwrap(),
            Vec::<TransientId>::new()
        );
    }

    #[test]
    fn listed_ids_beyond_the_cap_are_left_for_the_next_fetch() {
        install_log_collector();
        let mut items: Vec<Value> = (0..MAX_LISTED_IDS + 5)
            .map(|i| {
                let mut id = [0u8; 32];
                id[..8].copy_from_slice(&(i as u64).to_be_bytes());
                Value::Binary(id.to_vec())
            })
            .collect();
        // Past the cap nothing is looked at, so a malformed entry there is not an error.
        items.push(Value::from("junk"));

        let ids = parse_listed_ids(Value::Array(items)).unwrap();

        assert_eq!(ids.len(), MAX_LISTED_IDS);
        assert_eq!(&ids[0][..8], &0u64.to_be_bytes());
        assert_eq!(
            &ids[MAX_LISTED_IDS - 1][..8],
            &((MAX_LISTED_IDS - 1) as u64).to_be_bytes()
        );
        let capped = format!(
            "Propagation node listed {} transient ids; considering the first {MAX_LISTED_IDS}",
            MAX_LISTED_IDS + 6
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &capped),
            "{capped:?}"
        );
    }

    #[test]
    fn bodies_refuse_anything_but_binaries_and_cap_at_the_wants() {
        assert!(matches!(
            parse_bodies(Value::Nil),
            Err(SyncError::MalformedBodies(reason)) if reason == "not an array (nil)"
        ));
        assert!(matches!(
            parse_bodies(Value::Array(vec![Value::Binary(vec![1]), Value::Nil])),
            Err(SyncError::MalformedBodies(reason)) if reason == "body 1 is nil, expected binary"
        ));
        let bodies = parse_bodies(Value::Array(
            (0..MAX_WANTS_PER_FETCH + 3)
                .map(|i| Value::Binary(vec![i as u8; 3]))
                .collect(),
        ))
        .unwrap();
        assert_eq!(bodies.len(), MAX_WANTS_PER_FETCH);
        assert_eq!(bodies[0], vec![0; 3]);
        assert_eq!(
            bodies[MAX_WANTS_PER_FETCH - 1],
            vec![(MAX_WANTS_PER_FETCH - 1) as u8; 3]
        );
    }

    #[test]
    fn bounds_leave_room_under_the_transport_and_response_caps() {
        const {
            assert!(MAX_FETCHED_MESSAGE_BYTES <= 64 * 1024 * 1024 / 64);
            assert!(MAX_FETCHED_MESSAGE_BYTES < MAX_REQUEST_PAYLOAD_BYTES);
            assert!(
                FETCH_TRANSFER_LIMIT_KB as usize * 1000 + 24 + 16 * MAX_WANTS_PER_FETCH
                    <= MAX_REQUEST_PAYLOAD_BYTES
            );
        }
        assert_eq!(MIN_FETCHED_MESSAGE_BYTES, 16 + 16 + 64 + 8 + 8);
        assert_eq!(DEDUP_HORIZON, Duration::from_secs(30 * 24 * 60 * 60 * 6));
    }

    /// Keys for whichever delivery hashes a test registers, with no transport behind them.
    #[derive(Default)]
    struct MapKeys(HashMap<AddressHash, Identity>);

    impl MapKeys {
        fn know(&mut self, identity: &Identity) {
            self.0.insert(lxmf_delivery_hash(identity), *identity);
        }
    }

    #[async_trait]
    impl SourceKeys for MapKeys {
        async fn identity_for(
            &self,
            source: &AddressHash,
        ) -> Result<Option<Identity>, RequestError> {
            Ok(self.0.get(source).copied())
        }
    }

    #[derive(Default)]
    struct CountingSink {
        messages: Mutex<Vec<InboundMessage>>,
    }

    impl CountingSink {
        fn count(&self) -> usize {
            self.messages.lock().len()
        }

        fn only(&self) -> InboundMessage {
            let messages = self.messages.lock();
            assert_eq!(messages.len(), 1, "exactly one delivery");
            messages[0].clone()
        }
    }

    impl InboundSink for CountingSink {
        fn deliver(&self, message: InboundMessage) -> Delivery {
            self.messages.lock().push(message);
            Delivery::Delivered
        }
    }

    fn identity_hex(identity: &Identity) -> String {
        identity.address_hash.to_hex_string()
    }

    fn transport_identity_of(core: &CorePrivateIdentity) -> Identity {
        to_transport_identity(core.as_identity())
    }

    /// An unsigned message to `recipient` naming `claimed_source` as its source, with the
    /// fixed timestamp, title and fields every test body shares.
    fn wire_to(
        claimed_source: &AddressHash,
        recipient: &Identity,
        content: &[u8],
        stamp: Option<Vec<u8>>,
    ) -> WireMessage {
        let mut source = [0u8; 16];
        source.copy_from_slice(claimed_source.as_slice());
        let mut destination = [0u8; 16];
        destination.copy_from_slice(lxmf_delivery_hash(recipient).as_slice());
        WireMessage::new(
            destination,
            source,
            Payload::new(
                1_700_000_000.5,
                Some(content.to_vec()),
                Some(b"hello".to_vec()),
                Some(Value::Map(vec![])),
                stamp,
            ),
        )
    }

    /// `wire` as the node serves it: `destination hash || encrypted message`, the
    /// propagation stamp already stripped, signed by `signer`.
    fn seal(mut wire: WireMessage, signer: &CorePrivateIdentity, recipient: &Identity) -> Vec<u8> {
        wire.sign(signer).unwrap();
        wire.pack_propagation_transient_with_rng(&to_core_identity(recipient), OsRng)
            .unwrap()
            .0
    }

    /// A body signed by `signer` and naming `claimed_source` (normally the signer's own
    /// delivery hash) as its source.
    fn body_from(
        signer: &CorePrivateIdentity,
        claimed_source: &AddressHash,
        recipient: &Identity,
        content: &[u8],
    ) -> Vec<u8> {
        seal(
            wire_to(claimed_source, recipient, content, None),
            signer,
            recipient,
        )
    }

    /// An honest body carrying a delivery stamp mined to `cost`, with the message id the
    /// stamp was mined for and the stamp itself. The message id leaves the stamp out, so
    /// it can be taken from the unstamped message.
    fn stamped_body(
        signer: &CorePrivateIdentity,
        recipient: &Identity,
        content: &[u8],
        cost: u32,
    ) -> (Vec<u8>, [u8; 32], Vec<u8>) {
        let source = lxmf_delivery_hash(&transport_identity_of(signer));
        let message_id = wire_to(&source, recipient, content, None)
            .try_message_id()
            .unwrap();
        let stamp = generate_stamp(&message_id, cost).expect("a tiny cost is mineable");
        let body = seal(
            wire_to(&source, recipient, content, Some(stamp.clone())),
            signer,
            recipient,
        );
        (body, message_id, stamp)
    }

    fn honest_body(signer: &CorePrivateIdentity, recipient: &Identity, content: &[u8]) -> Vec<u8> {
        body_from(
            signer,
            &lxmf_delivery_hash(&transport_identity_of(signer)),
            recipient,
            content,
        )
    }

    /// A knock as the node serves it on a fetch: `knock_message` from `signer`'s instance
    /// named by `origin`, sealed for `recipient`.
    fn knock_body(
        signer: &CorePrivateIdentity,
        recipient: &Identity,
        intro: &str,
        origin: &OriginName,
    ) -> Vec<u8> {
        build_signed_message(
            signer,
            &lxmf_delivery_hash(recipient),
            &knock_message(&KnockIntro::new(intro).unwrap(), origin),
            1_700_000_000.5,
        )
        .unwrap()
        .pack_propagation_transient_with_rng(&to_core_identity(recipient), OsRng)
        .unwrap()
        .0
    }

    /// One recipient, a store and a sink, with whichever trust list and keys a test wants.
    struct Bench {
        recipient: CorePrivateIdentity,
        keys: MapKeys,
        trust: Arc<TrustStore>,
        sink: CountingSink,
        store: FetchStore,
        _tmp: TempDir,
    }

    impl Bench {
        fn new(tag: &str, list: TrustList) -> Self {
            let (trust, tmp) = list.open(tag);
            let store =
                FetchStore::load(tmp.path.join("propagation.json"), SystemTime::now()).unwrap();
            Self {
                recipient: CorePrivateIdentity::new_from_rand(OsRng),
                keys: MapKeys::default(),
                trust,
                sink: CountingSink::default(),
                store,
                _tmp: tmp,
            }
        }

        fn me(&self) -> Identity {
            transport_identity_of(&self.recipient)
        }

        async fn process(&mut self, body: &[u8]) -> BodyOutcome {
            self.process_at(body, SystemTime::now()).await
        }

        async fn process_at(&mut self, body: &[u8], now: SystemTime) -> BodyOutcome {
            let Self {
                recipient,
                keys,
                trust,
                sink,
                store,
                ..
            } = self;
            run_body(recipient, keys, trust, sink, store, body, now).await
        }

        /// `process` into `sink` in place of the bench's own.
        async fn process_into(&mut self, body: &[u8], sink: &dyn InboundSink) -> BodyOutcome {
            let Self {
                recipient,
                keys,
                trust,
                store,
                ..
            } = self;
            run_body(recipient, keys, trust, sink, store, body, SystemTime::now()).await
        }

        /// `process` with `hold` asked before a body that passed the checks is taken.
        async fn process_holding(&mut self, body: &[u8], hold: &dyn HoldPolicy) -> BodyOutcome {
            let pipeline = BodyPipeline {
                recipient: &self.recipient,
                delivery: lxmf_delivery_hash(&self.me()),
                keys: &self.keys,
                trust: &self.trust,
                sink: &self.sink,
                hold,
                node: "fake",
                asked: Mutex::default(),
                cancel: CancellationToken::new(),
            };
            pipeline
                .process(body, &mut self.store, SystemTime::now())
                .await
                .unwrap()
        }
    }

    async fn run_body(
        recipient: &CorePrivateIdentity,
        keys: &MapKeys,
        trust: &TrustStore,
        sink: &dyn InboundSink,
        store: &mut FetchStore,
        body: &[u8],
        now: SystemTime,
    ) -> BodyOutcome {
        let pipeline = BodyPipeline {
            recipient,
            delivery: lxmf_delivery_hash(&transport_identity_of(recipient)),
            keys,
            trust,
            sink,
            hold: &TakeAll,
            node: "fake",
            asked: Mutex::default(),
            cancel: CancellationToken::new(),
        };
        pipeline.process(body, store, now).await.unwrap()
    }

    fn discarded(outcome: BodyOutcome) -> Discard {
        match outcome {
            BodyOutcome::Discarded(discard) => discard,
            BodyOutcome::Delivered => panic!("expected a discard, the body was delivered"),
            BodyOutcome::Presence => panic!("expected a discard, the body was presence"),
            BodyOutcome::Deferred { attempts, .. } => {
                panic!("expected a discard, deferred {attempts}")
            }
            BodyOutcome::LeftForSession => panic!("expected a discard, the body was left"),
        }
    }

    /// Opening a body while keeping its decrypted bytes reads every body as
    /// `WireMessage::unpack_paper` reads it, its error texts included, and hands back the
    /// payload's `fields` exactly as the sender encoded them.
    #[test]
    fn unpacking_while_keeping_the_bytes_reads_as_the_library_does() {
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let recipient = CorePrivateIdentity::new_from_rand(OsRng);
        let me = transport_identity_of(&recipient);
        let origin = OriginName([7; crate::mesh::request::NAME_HASH_LEN]);
        let honest = honest_body(&sender, &me, b"hello");
        let (stamped, _, _) = stamped_body(&sender, &me, b"stamped", 4);
        let knock = knock_body(&sender, &me, "hi", &origin);
        for body in [&honest, &stamped, &knock] {
            let (ours, wire) = unpack_paper_keeping_bytes(body, &recipient).unwrap();
            let library = WireMessage::unpack_paper(body, &recipient).unwrap();
            assert_eq!(ours.destination, library.destination);
            assert_eq!(ours.source, library.source);
            assert_eq!(ours.signature, library.signature);
            assert_eq!(
                ours.payload.to_msgpack().unwrap(),
                library.payload.to_msgpack().unwrap()
            );
            let mut packed = Vec::new();
            if let Some(fields) = &library.payload.fields {
                rmpv::encode::write_value(&mut packed, fields).unwrap();
            }
            assert_eq!(
                payload_fields(&wire),
                library.payload.fields.is_some().then_some(packed),
                "a minimal encoder's fields read back as it wrote them"
            );
        }

        let mut flipped = honest.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x01;
        let stranger = CorePrivateIdentity::new_from_rand(OsRng);
        for (body, who) in [
            (&honest[..48], &recipient),
            (&honest[..80], &recipient),
            (&flipped[..], &recipient),
            (&honest[..], &stranger),
        ] {
            assert_eq!(
                unpack_paper_keeping_bytes(body, who)
                    .map(|(wire, _)| wire.source)
                    .unwrap_err()
                    .to_string(),
                WireMessage::unpack_paper(body, who)
                    .map(|wire| wire.source)
                    .unwrap_err()
                    .to_string(),
                "{} bytes",
                body.len()
            );
        }
    }

    #[tokio::test]
    async fn garbage_bodies_are_discarded_in_bound_order_and_never_reach_the_sink() {
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let mut bench = Bench::new("fetch-garbage", TrustList::default());
        bench.keys.know(&transport_identity_of(&sender));

        assert_eq!(
            discarded(bench.process(&[]).await),
            Discard::Undersize { len: 0 }
        );
        assert_eq!(
            discarded(bench.process(&[1]).await),
            Discard::Undersize { len: 1 }
        );
        assert_eq!(
            discarded(bench.process(&[0; 111]).await),
            Discard::Undersize { len: 111 }
        );
        // The first 16 bytes are the cleartext destination; a body not addressed to us is
        // refused on them alone, before any decryption is attempted.
        let not_ours = Discard::Undecryptable("addressed to another session".to_string());
        assert_eq!(discarded(bench.process(&[0; 112]).await), not_ours);
        let noise: Vec<u8> = (0..500u32).map(|i| (i * 7 + 13) as u8).collect();
        assert_eq!(discarded(bench.process(&noise).await), not_ours);
        let someone_else = transport_identity_of(&CorePrivateIdentity::new_from_rand(OsRng));
        let foreign = honest_body(&sender, &someone_else, b"not for you");
        assert_eq!(discarded(bench.process(&foreign).await), not_ours);
        let mut flipped = honest_body(&sender, &bench.me(), b"flip me");
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x01;
        let flipped_verdict = discarded(bench.process(&flipped).await);
        assert!(matches!(flipped_verdict, Discard::Undecryptable(_)));
        assert_ne!(
            flipped_verdict, not_ours,
            "addressed to us, so the failure is the decryption itself"
        );
        let mut readdressed = honest_body(&sender, &bench.me(), b"readdressed");
        readdressed[0] ^= 0x01;
        assert_eq!(discarded(bench.process(&readdressed).await), not_ours);
        assert_eq!(
            discarded(bench.process(&[0; 112]).await),
            Discard::Duplicate,
            "the transient id is checked before the destination"
        );
        let oversize = vec![0u8; MAX_FETCHED_MESSAGE_BYTES + 1];
        assert_eq!(
            discarded(bench.process(&oversize).await),
            Discard::Oversize {
                len: MAX_FETCHED_MESSAGE_BYTES + 1
            }
        );
        assert_eq!(
            check_bounds(&oversize),
            Err(Discard::Oversize {
                len: oversize.len()
            })
        );
        assert_eq!(check_bounds(&[0; MAX_FETCHED_MESSAGE_BYTES]), Ok(()));

        assert_eq!(bench.sink.count(), 0);
        // Bodies refused on length were never hashed into the store; the rest were, before
        // decryption, so a second sighting is a duplicate whatever it decrypts to.
        assert!(!bench.store.contains(&transient_id_of(&oversize)));
        assert!(!bench.store.contains(&transient_id_of(&[0; 111])));
        assert!(bench.store.contains(&transient_id_of(&[0; 112])));
        assert!(bench.store.contains(&transient_id_of(&noise)));
        assert!(bench.store.contains(&transient_id_of(&foreign)));
        assert!(bench.store.contains(&transient_id_of(&flipped)));
        assert_eq!(discarded(bench.process(&noise).await), Discard::Duplicate);
        assert_eq!(bench.store.len(), 5);
    }

    #[tokio::test]
    async fn a_message_signed_by_a_but_claiming_b_is_discarded_before_trust_is_consulted() {
        let a = CorePrivateIdentity::new_from_rand(OsRng);
        let b = CorePrivateIdentity::new_from_rand(OsRng);
        let (a_id, b_id) = (transport_identity_of(&a), transport_identity_of(&b));
        // B is trusted, A is not: were trust consulted for the claimed source, or before
        // the signature, the forged message would go through.
        let mut bench = Bench::new(
            "fetch-forged-source",
            TrustList::default().identity(&identity_hex(&b_id), true),
        );
        bench.keys.know(&a_id);
        bench.keys.know(&b_id);
        let me = bench.me();

        let forged = body_from(&a, &lxmf_delivery_hash(&b_id), &me, b"from b, honestly");
        assert_eq!(
            discarded(bench.process(&forged).await),
            Discard::BadSignature
        );
        assert_eq!(bench.sink.count(), 0);

        // Controls: the same forgery with B's key unknown stops one step earlier and is
        // deferred rather than discarded; A's own honest message fails on trust, B's goes
        // through.
        bench.keys.0.remove(&lxmf_delivery_hash(&b_id));
        let forged_again = body_from(&a, &lxmf_delivery_hash(&b_id), &me, b"again");
        assert_eq!(
            bench.process(&forged_again).await,
            BodyOutcome::Deferred {
                attempts: 1,
                asked: false
            }
        );
        assert!(!bench.store.contains(&transient_id_of(&forged_again)));
        bench.keys.know(&b_id);
        assert_eq!(
            discarded(bench.process(&honest_body(&a, &me, b"a speaks")).await),
            Discard::UntrustedSource
        );
        assert_eq!(bench.sink.count(), 0);
        assert_eq!(
            bench.process(&honest_body(&b, &me, b"b speaks")).await,
            BodyOutcome::Delivered
        );
        let delivered = bench.sink.only();
        assert_eq!(delivered.source_identity_hash, identity_hex(&b_id));
        assert_eq!(
            delivered.source_delivery_hash,
            lxmf_delivery_hash(&b_id).to_hex_string()
        );
        assert_eq!(delivered.content.as_deref(), Some(&b"b speaks"[..]));
        assert_eq!(delivered.title.as_deref(), Some(&b"hello"[..]));
        assert_eq!(delivered.fields, Some(Value::Map(vec![])));
        assert_eq!(
            delivered.raw_fields,
            Some(vec![0x80]),
            "the fields as the sender encoded them"
        );
        assert_eq!(delivered.timestamp, 1_700_000_000.5);
        assert_eq!(delivered.stamp_value, None);
    }

    #[tokio::test]
    async fn an_unknown_source_is_deferred_for_three_sightings_and_a_heartbeat_then_given_up_on() {
        install_log_collector();
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let sender_id = transport_identity_of(&sender);
        let mut bench = Bench::new(
            "fetch-deferred",
            TrustList::default().identity(&identity_hex(&sender_id), true),
        );
        let me = bench.me();
        let body = honest_body(&sender, &me, b"early");
        let id = transient_id_of(&body);
        let first = SystemTime::now();
        let horizon_secs = UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs();

        assert_eq!(
            bench.process_at(&body, first).await,
            BodyOutcome::Deferred {
                attempts: 1,
                asked: false
            }
        );
        assert!(
            !bench.store.contains(&id),
            "a deferred body is not recorded"
        );
        assert_eq!(bench.store.deferral_of(&id).map(|d| d.attempts), Some(1));
        let deferred_line = format!(
            "Propagation fetch from fake: deferred transient {}: no public key known for the claimed source, sighting 1 (kept for at least {MAX_UNKNOWN_SOURCE_DEFERRALS} sightings and {horizon_secs} s)",
            short(&hex_lower(&id))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &deferred_line),
            "{deferred_line:?}"
        );
        // Sightings come 15 s apart, as the automatic sync's short retry serves them, so
        // the fourth is well inside the heartbeat and is still deferred.
        for attempts in 2..=MAX_UNKNOWN_SOURCE_DEFERRALS + 1 {
            let at = first + Duration::from_secs(15 * u64::from(attempts - 1));
            assert_eq!(
                bench.process_at(&body, at).await,
                BodyOutcome::Deferred {
                    attempts,
                    asked: false
                }
            );
            assert!(!bench.store.contains(&id));
        }
        assert_eq!(
            bench.store.deferral_of(&id).map(|d| d.attempts),
            Some(MAX_UNKNOWN_SOURCE_DEFERRALS + 1)
        );

        let spent = discarded(
            bench
                .process_at(&body, first + UNKNOWN_SOURCE_DEFERRAL_HORIZON)
                .await,
        );
        assert_eq!(spent, Discard::UnknownSourceBudgetSpent);
        assert!(
            spent.to_string().contains(&format!(
                "after 3 or more deferrals over at least {horizon_secs} s"
            )),
            "{spent}"
        );
        assert!(
            bench.store.contains(&id),
            "the sighting that spends the budget is recorded"
        );
        assert_eq!(bench.store.deferral_of(&id), None);
        assert_eq!(bench.sink.count(), 0);
        let gave_up_line = format!(
            "Propagation fetch from fake: giving up on transient {} after {} deferrals over {horizon_secs} s; no key for its claimed source",
            short(&hex_lower(&id)),
            MAX_UNKNOWN_SOURCE_DEFERRALS + 1
        );
        assert_eq!(
            warn_snapshot()
                .iter()
                .filter(|line| *line == &gave_up_line)
                .count(),
            1,
            "only the sighting that spends the budget warns: {gave_up_line:?}"
        );
        // Once recorded, the key arriving no longer helps: the id is a duplicate.
        bench.keys.know(&sender_id);
        assert_eq!(discarded(bench.process(&body).await), Discard::Duplicate);

        // A body deferred once and then resolvable is delivered and leaves the table.
        bench.keys.0.clear();
        let later = honest_body(&sender, &me, b"later");
        let later_id = transient_id_of(&later);
        assert_eq!(
            bench.process(&later).await,
            BodyOutcome::Deferred {
                attempts: 1,
                asked: false
            }
        );
        bench.keys.know(&sender_id);
        assert_eq!(bench.process(&later).await, BodyOutcome::Delivered);
        assert_eq!(bench.sink.only().content, Some(b"later".to_vec()));
        assert!(bench.store.contains(&later_id));
        assert_eq!(
            bench.store.deferral_of(&later_id),
            None,
            "recording the id ends its deferral"
        );
    }

    #[tokio::test]
    async fn a_deferred_body_older_than_a_heartbeat_but_seen_fewer_than_three_times_is_kept() {
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let sender_id = transport_identity_of(&sender);
        let mut bench = Bench::new(
            "fetch-deferred-old",
            TrustList::default().identity(&identity_hex(&sender_id), true),
        );
        let me = bench.me();
        let body = honest_body(&sender, &me, b"patient");
        let id = transient_id_of(&body);
        let first = SystemTime::now();

        assert_eq!(
            bench.process_at(&body, first).await,
            BodyOutcome::Deferred {
                attempts: 1,
                asked: false
            }
        );
        let past_the_horizon = first + UNKNOWN_SOURCE_DEFERRAL_HORIZON + Duration::from_secs(1);
        assert_eq!(
            bench.process_at(&body, past_the_horizon).await,
            BodyOutcome::Deferred {
                attempts: 2,
                asked: false
            },
            "time alone does not spend the budget"
        );
        assert!(!bench.store.contains(&id));
        assert_eq!(bench.store.deferral_of(&id).map(|d| d.attempts), Some(2));
        assert_eq!(bench.sink.count(), 0);
    }

    #[test]
    fn deferrals_evict_the_longest_deferred_past_capacity_and_log_it() {
        install_log_collector();
        let tmp = TempDir::new("fetch-deferred-cap");
        let mut store = store_at(&tmp, t_epoch(1));
        let mut ids = Vec::new();
        for i in 0..MAX_DEFERRED_IDS {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&(i as u64).to_be_bytes());
            assert_eq!(
                store.defer(id, t_epoch(1_000 + i as u64), false),
                Deferral::Retry { attempts: 1 }
            );
            ids.push(id);
        }
        // A repeat keeps its first sighting, so it is still the oldest.
        assert_eq!(
            store.defer(ids[0], t_epoch(9_000), false),
            Deferral::Retry { attempts: 2 }
        );
        assert_eq!(
            store.deferral_of(&ids[0]).map(|d| d.first_seen_at),
            Some(t_epoch(1_000))
        );

        assert_eq!(
            store.defer(id(0xff), t_epoch(9_001), false),
            Deferral::Retry { attempts: 1 }
        );

        assert_eq!(store.deferral_of(&ids[0]), None);
        assert!(store.deferral_of(&ids[1]).is_some());
        assert!(store.deferral_of(&id(0xff)).is_some());
        let evicted = format!(
            "Forgot deferred transient {} to stay within {MAX_DEFERRED_IDS} deferred",
            short(&hex_lower(&ids[0]))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &evicted),
            "{evicted:?}"
        );
        assert_eq!(store.len(), 0, "deferrals are not processed ids");
    }

    #[tokio::test]
    async fn junk_filling_the_transient_set_cannot_make_a_delivered_message_deliverable_again() {
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let sender_id = transport_identity_of(&sender);
        let mut bench = Bench::new(
            "fetch-delivered-set",
            TrustList::default().identity(&identity_hex(&sender_id), true),
        );
        bench.keys.know(&sender_id);
        let body = honest_body(&sender, &bench.me(), b"once");
        assert_eq!(bench.process(&body).await, BodyOutcome::Delivered);
        let message_id = bench.sink.only().message_id;
        assert!(bench.store.was_delivered(&message_id));

        // Every insert is a distinct junk id newer than the delivery, so the whole
        // transient window turns over and the body's own transient id is forgotten.
        for i in 0..DEDUP_CAPACITY as u64 {
            let mut junk = [0xeeu8; 32];
            junk[..8].copy_from_slice(&i.to_be_bytes());
            assert!(
                bench
                    .store
                    .insert(junk, SystemTime::now() + Duration::from_secs(1 + i))
            );
        }
        assert!(!bench.store.contains(&transient_id_of(&body)));

        // The node re-serving the same body, or the sender re-sending the same message under
        // a fresh encryption (a new transient id), is still a duplicate by message id.
        assert_eq!(discarded(bench.process(&body).await), Discard::Duplicate);
        let reencrypted = honest_body(&sender, &bench.me(), b"once");
        assert_ne!(transient_id_of(&reencrypted), transient_id_of(&body));
        assert_eq!(
            discarded(bench.process(&reencrypted).await),
            Discard::Duplicate
        );
        assert_eq!(bench.sink.count(), 1);
    }

    #[tokio::test]
    async fn a_blocked_signer_is_discarded_and_the_stamp_line_is_logged_for_a_trusted_one() {
        install_log_collector();
        let blocked = CorePrivateIdentity::new_from_rand(OsRng);
        let trusted = CorePrivateIdentity::new_from_rand(OsRng);
        let (blocked_id, trusted_id) = (
            transport_identity_of(&blocked),
            transport_identity_of(&trusted),
        );
        let mut bench = Bench::new(
            "fetch-blocked",
            TrustList::default()
                .identity(&identity_hex(&trusted_id), true)
                .block(&identity_hex(&blocked_id)),
        );
        bench.keys.know(&blocked_id);
        bench.keys.know(&trusted_id);
        let me = bench.me();

        assert_eq!(
            discarded(bench.process(&honest_body(&blocked, &me, b"blocked")).await),
            Discard::BlockedSource
        );
        let accepted = honest_body(&trusted, &me, b"trusted");
        assert_eq!(bench.process(&accepted).await, BodyOutcome::Delivered);

        let stamp_line = format!(
            "Propagation fetch from fake: transient {} stamp cost demanded 0 supplied none",
            short(&hex_lower(&transient_id_of(&accepted)))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &stamp_line),
            "{stamp_line:?}"
        );
        assert_eq!(REQUIRED_DELIVERY_STAMP_COST, 0);

        // A stamped body: the supplied value is the stamp's own work value, at least the
        // cost it was mined to, and reaches the sink with the message.
        let (stamped, message_id, stamp) = stamped_body(&trusted, &me, b"stamped", 4);
        assert_eq!(bench.process(&stamped).await, BodyOutcome::Delivered);
        let value = invalid_stamp_value(Some(&stamp), &message_id).unwrap();
        assert!(value >= 4, "mined to 4, worth {value}");
        let stamped_line = format!(
            "Propagation fetch from fake: transient {} stamp cost demanded 0 supplied {value}",
            short(&hex_lower(&transient_id_of(&stamped)))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &stamped_line),
            "{stamped_line:?}"
        );
        let delivered = bench.sink.messages.lock().clone();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[1].message_id, message_id);
        assert_eq!(delivered[1].stamp_value, Some(value));
        assert_eq!(delivered[0].stamp_value, None);
    }

    /// The knock stage alone of the chain `fetch_propagated` builds: a knock from a known
    /// identity stops at the gate, which surfaces and files it under the instance
    /// recomputed from the origin and the signer; a message from the same identity
    /// passes through. The whole chain is driven in
    /// `sealed_bodies_reach_the_stage_of_the_full_chain_the_runtime_builds`.
    #[tokio::test]
    async fn a_fetched_knock_stops_at_the_gate_and_a_message_passes_through() {
        let knocker = CorePrivateIdentity::new_from_rand(OsRng);
        let knocker_id = transport_identity_of(&knocker);
        let mut bench = Bench::new(
            "fetch-knock-routing",
            TrustList::default().identity(&identity_hex(&knocker_id), false),
        );
        bench.keys.know(&knocker_id);
        let me = bench.me();
        let peers = Arc::new(
            PeerTable::load(bench._tmp.path.join("peers.json"), SystemTime::now()).unwrap(),
        );
        let gate = KnockGate::new(
            bench.trust.clone(),
            peers,
            KnockCache::new(&bench._tmp.path, 24),
            MeshHooks::default(),
        );
        let surface = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let inner = CountingSink::default();
        let routing = KnockRouting {
            gate: &gate,
            inner: &inner,
        };
        let origin = OriginName::of(&session_destination_name("knocker"));

        let knock = knock_body(&knocker, &me, "let me in", &origin);
        assert_eq!(
            bench.process_into(&knock, &routing).await,
            BodyOutcome::Delivered
        );

        assert_eq!(surface.texts().len(), 1);
        let cached = gate.cache().list(SystemTime::now()).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].identity_hash, identity_hex(&knocker_id));
        assert_eq!(
            cached[0].destination_hash,
            destination_address(&origin.0, &knocker_id.address_hash).to_hex_string()
        );
        assert_eq!(cached[0].intro.as_deref(), Some("let me in"));
        assert_eq!(inner.count(), 0);

        let message = honest_body(&knocker, &me, b"just a message");
        assert_eq!(
            bench.process_into(&message, &routing).await,
            BodyOutcome::Delivered
        );
        assert_eq!(
            inner.only().content.as_deref(),
            Some(&b"just a message"[..])
        );
        assert_eq!(surface.texts().len(), 1);
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 1);
    }

    /// The full chain `fetch_propagated` builds, fed sealed bodies through the pipeline:
    /// a knock is filed by the gate, an access request by the access surface, a peer
    /// message by the peer surface, and only a plain message reaches the inbox sink.
    /// The same knock body fetched again is a duplicate before any stage sees it.
    #[tokio::test]
    async fn sealed_bodies_reach_the_stage_of_the_full_chain_the_runtime_builds() {
        let knocker = CorePrivateIdentity::new_from_rand(OsRng);
        let knocker_id = transport_identity_of(&knocker);
        let peer = CorePrivateIdentity::new_from_rand(OsRng);
        let peer_id = transport_identity_of(&peer);
        let origin = OriginName::of(&session_destination_name("peer"));
        let knock_origin = OriginName::of(&session_destination_name("knocker"));
        let peer_destination =
            destination_address(&origin.0, &peer_id.address_hash).to_hex_string();
        let mut bench = Bench::new(
            "fetch-full-chain",
            TrustList::default()
                .destination(&peer_destination, &identity_hex(&peer_id))
                .identity(&identity_hex(&knocker_id), false),
        );
        bench.keys.know(&knocker_id);
        bench.keys.know(&peer_id);
        let me = bench.me();
        let trust = bench.trust.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.set_inbound_store_for_tests(Arc::new(InboundStore::new(&bench._tmp.path, "inst")));
        let peers = Arc::new(
            PeerTable::load(bench._tmp.path.join("peers.json"), SystemTime::now()).unwrap(),
        );
        let gate = KnockGate::new(
            trust.clone(),
            peers,
            KnockCache::new(&bench._tmp.path, 24),
            MeshHooks::default(),
        );
        let inbox = CountingSink::default();
        let peer_stage = PeerRouting {
            trust: &trust,
            surface: Some(slot.clone() as Arc<dyn PeerSurface>),
            inner: &inbox,
        };
        let access_stage = AccessRouting {
            trust: &trust,
            surface: Some(slot.clone() as Arc<dyn AccessSurface>),
            inner: &peer_stage,
        };
        let chain = KnockRouting {
            gate: &gate,
            inner: &access_stage,
        };
        let sealed = |signer: &CorePrivateIdentity, message: &OutboundMessage| {
            build_signed_message(signer, &lxmf_delivery_hash(&me), message, 1_700_000_000.5)
                .unwrap()
                .pack_propagation_transient_with_rng(&to_core_identity(&me), OsRng)
                .unwrap()
                .0
        };

        let knock = knock_body(&knocker, &me, "let me in", &knock_origin);
        assert_eq!(
            bench.process_into(&knock, &chain).await,
            BodyOutcome::Delivered
        );
        let request = validate_access("acc-1", vec!["docs/a.md".to_string()], "why").unwrap();
        let access = sealed(&peer, &access_message(&request, &origin));
        assert_eq!(
            bench.process_into(&access, &chain).await,
            BodyOutcome::Delivered
        );
        let stored =
            OutboundPeer::new(PeerKind::Message, "from the node", None, None, None).unwrap();
        let peer_message = sealed(&peer, &peer_lxmf_message(&stored, &origin));
        assert_eq!(
            bench.process_into(&peer_message, &chain).await,
            BodyOutcome::Delivered
        );
        let plain = honest_body(&peer, &me, b"hello");
        assert_eq!(
            bench.process_into(&plain, &chain).await,
            BodyOutcome::Delivered
        );

        let knocks = gate.cache().list(SystemTime::now()).unwrap();
        assert_eq!(knocks.len(), 1, "the gate saw the knock and nothing else");
        assert_eq!(knocks[0].identity_hash, identity_hex(&knocker_id));
        assert_eq!(knocks[0].intro.as_deref(), Some("let me in"));

        let filed = slot
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap();
        assert_eq!(
            filed.len(),
            1,
            "the access surface saw the request and nothing else"
        );
        assert_eq!(filed[0].id, "acc-1");
        assert_eq!(filed[0].kind, InboundKind::Access);
        assert_eq!(filed[0].peer_identity, identity_hex(&peer_id));
        assert_eq!(filed[0].peer_destination, peer_destination);

        let (delivered, dropped) = slot.peer_inbox().drain();
        assert_eq!(
            delivered.len(),
            1,
            "the peer surface saw the message and nothing else"
        );
        match &delivered[0].payload {
            EnvelopePayload::Peer(message) => assert_eq!(message.message_id, stored.id),
            other => panic!("not a peer envelope: {other:?}"),
        }
        assert_eq!(dropped, 0);

        let message = inbox.only();
        assert_eq!(message.content.as_deref(), Some(&b"hello"[..]));
        assert_eq!(message.source_identity_hash, identity_hex(&peer_id));

        assert_eq!(
            discarded(bench.process_into(&knock, &chain).await),
            Discard::Duplicate
        );
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 1);
        assert_eq!(inbox.count(), 1);
    }

    /// Two copies of one farewell from `peer`'s `origin` instance, fetched through the
    /// peer stage the runtime builds, under `trust`. Returns the report, round 3's acks
    /// and the body.
    async fn fetch_farewell_twice(
        tag: &str,
        peer: &CorePrivateIdentity,
        origin: &OriginName,
        trust: TrustList,
    ) -> (FetchReport, Vec<TransientId>, Vec<u8>, Bench) {
        let mut bench = Bench::new(tag, trust);
        bench.keys.know(&transport_identity_of(peer));
        let me = bench.me();
        let farewell = peer_lxmf_message(&farewell_message().unwrap(), origin);
        let body = build_signed_message(peer, &lxmf_delivery_hash(&me), &farewell, unix_now())
            .unwrap()
            .pack_propagation_transient_with_rng(&to_core_identity(&me), OsRng)
            .unwrap()
            .0;
        let trust = bench.trust.clone();
        let slot = Arc::new(MeshSlot::default());
        let peer_stage = PeerRouting {
            trust: &trust,
            surface: Some(slot as Arc<dyn PeerSurface>),
            inner: &bench.sink,
        };
        let pipeline = BodyPipeline {
            recipient: &bench.recipient,
            delivery: lxmf_delivery_hash(&me),
            keys: &bench.keys,
            trust: &bench.trust,
            sink: &peer_stage,
            hold: &TakeAll,
            node: "fake",
            asked: Mutex::default(),
            cancel: CancellationToken::new(),
        };
        let mut report = FetchReport::new("fake".to_string());
        report.received = 2;

        let acks = process_bodies(
            &pipeline,
            &[body.clone(), body.clone()],
            &mut bench.store,
            &Mutex::default(),
            &mut report,
        )
        .await
        .unwrap();
        (report, acks, body, bench)
    }

    /// A farewell fetched from the node is handed over as presence, not mail: the report
    /// counts it under `presence`, round 3 acknowledges it, and its id is recorded, so the
    /// same body served again, in this fetch or the next, is a duplicate.
    #[tokio::test]
    async fn a_fetched_farewell_counts_as_presence_and_is_recorded() {
        let peer = CorePrivateIdentity::new_from_rand(OsRng);
        let peer_id = transport_identity_of(&peer);
        let origin = OriginName::of(&session_destination_name("peer"));
        let peer_destination =
            destination_address(&origin.0, &peer_id.address_hash).to_hex_string();
        let (report, acks, body, mut bench) = fetch_farewell_twice(
            "fetch-farewell-presence",
            &peer,
            &origin,
            TrustList::default().destination(&peer_destination, &identity_hex(&peer_id)),
        )
        .await;

        assert_eq!(
            (report.presence, report.delivered, report.duplicates),
            (1, 0, 1)
        );
        assert_eq!(report.left_received(), 0);
        assert_eq!(acks, vec![transient_id_of(&body)]);
        assert_eq!(bench.sink.count(), 0, "a farewell never reaches the inbox");
        assert_eq!(discarded(bench.process(&body).await), Discard::Duplicate);
    }

    /// A farewell signed by a known identity but naming an instance the trust list does
    /// not allow is dropped by the peer stage, so it is a discard and never presence.
    #[tokio::test]
    async fn a_farewell_from_an_untrusted_instance_is_not_counted_as_presence() {
        let peer = CorePrivateIdentity::new_from_rand(OsRng);
        let peer_id = transport_identity_of(&peer);
        let origin = OriginName::of(&session_destination_name("peer"));
        let (report, acks, body, bench) = fetch_farewell_twice(
            "fetch-farewell-untrusted",
            &peer,
            &origin,
            TrustList::default().identity(&identity_hex(&peer_id), false),
        )
        .await;

        assert_eq!(
            (report.presence, report.delivered, report.discarded),
            (0, 0, 1),
            "{report:?}"
        );
        assert_eq!(acks, vec![transient_id_of(&body)]);
        assert_eq!(bench.sink.count(), 0);
    }

    /// The hold policy is asked only about a message that passed every check. One it
    /// leaves is neither delivered nor recorded, on disk or in memory, as a transient or a
    /// message id: a recorded id would go out as a `have` on the next fetch of any session
    /// sharing the store, and the node would delete the message before its reader had it.
    #[tokio::test]
    async fn a_body_the_hold_policy_leaves_is_neither_delivered_nor_recorded() {
        let sender = CorePrivateIdentity::new_from_rand(OsRng);
        let sender_id = transport_identity_of(&sender);
        let stranger = CorePrivateIdentity::new_from_rand(OsRng);
        let mut bench = Bench::new(
            "fetch-hold-left",
            TrustList::default().identity(&identity_hex(&sender_id), true),
        );
        bench.keys.know(&sender_id);
        bench.keys.know(&transport_identity_of(&stranger));
        let me = bench.me();
        let hold = LeaveContent::new(b"for another session");
        let body = honest_body(&sender, &me, b"for another session");
        let transient = transient_id_of(&body);
        let untrusted = honest_body(&stranger, &me, b"for another session");

        assert_eq!(
            discarded(bench.process_holding(&untrusted, &hold).await),
            Discard::UntrustedSource
        );
        assert_eq!(
            *hold.asked.lock(),
            0,
            "a refused body never reaches the policy"
        );

        assert_eq!(
            bench.process_holding(&body, &hold).await,
            BodyOutcome::LeftForSession
        );
        assert_eq!(*hold.asked.lock(), 1);
        assert_eq!(bench.sink.count(), 0);
        assert!(!bench.store.contains(&transient));
        assert_eq!(bench.store.deferral_of(&transient), None);
        bench.store.persist().unwrap();
        let reloaded = FetchStore::load(bench.store.path.clone(), SystemTime::now()).unwrap();
        assert!(!reloaded.contains(&transient));
        let on_disk = std::fs::read_to_string(&bench.store.path).unwrap();
        assert!(
            !on_disk.contains(&hex_lower(&transient)),
            "the left body's id is not in the store file: {on_disk}"
        );

        // The same body taken by the session it is for is delivered as any other, and its
        // message id was not remembered as delivered by the session that left it.
        assert_eq!(bench.process(&body).await, BodyOutcome::Delivered);
        assert_eq!(bench.sink.count(), 1);
    }

    #[test]
    fn left_ids_are_bounded_and_forget_the_oldest_first() {
        let mut left = LeftIds::default();
        assert!(left.insert(id(0)));
        assert!(!left.insert(id(0)), "an id already held is not held twice");
        for i in 1..=MAX_DEFERRED_IDS {
            let mut next = [0u8; 32];
            next[..8].copy_from_slice(&(i as u64).to_be_bytes());
            assert!(left.insert(next));
        }
        assert_eq!(left.ids.len(), MAX_DEFERRED_IDS);
        assert!(!left.contains(&id(0)), "the oldest is forgotten first");
    }

    fn store_at(tmp: &TempDir, now: SystemTime) -> FetchStore {
        FetchStore::load(tmp.path.join("mesh").join("propagation.json"), now).unwrap()
    }

    #[test]
    fn fetch_lock_refuses_a_second_holder_until_the_first_drops() {
        let tmp = TempDir::new("fetch-lock");
        let store_path = tmp.path.join("mesh").join("propagation.json");
        let lock_path = store_path.with_added_extension("lock");
        let first = FetchLock::acquire(&tmp.path).unwrap();
        assert!(lock_path.is_file());

        let contended = FetchLock::acquire(&tmp.path).err().unwrap();
        let SyncError::HeldByOtherProcess { path, .. } = &contended else {
            panic!("{contended:?}");
        };
        assert_eq!(path, &lock_path);
        let text = contended.to_string();
        assert!(text.contains("another Coyote process"), "{text}");
        assert!(text.contains(&lock_path.display().to_string()), "{text}");
        assert_ne!(text, SyncError::AlreadyRunning.to_string());

        drop(first);
        FetchLock::acquire(&tmp.path).unwrap();
    }

    // LockFileEx is mandatory: on Windows a second handle cannot read the locked region, so
    // the refusal there cannot name the holder.
    #[cfg(unix)]
    #[test]
    fn fetch_lock_refusal_names_the_holder_pid() {
        let tmp = TempDir::new("fetch-lock-pid");
        let store_path = tmp.path.join("mesh").join("propagation.json");
        let _first = FetchLock::acquire(&tmp.path).unwrap();

        let contended = FetchLock::acquire(&tmp.path).err().unwrap();
        assert_eq!(
            contended,
            SyncError::HeldByOtherProcess {
                path: store_path.with_added_extension("lock"),
                pid: Some(std::process::id()),
            }
        );
        let text = contended.to_string();
        assert!(
            text.contains(&format!("(pid {})", std::process::id())),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn fetch_lock_file_and_a_directory_it_creates_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("fetch-lock-mode");
        let store_path = tmp.path.join("mesh").join("propagation.json");
        let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let _lock = FetchLock::acquire(&tmp.path).unwrap();

        assert_eq!(mode_of(&store_path.with_added_extension("lock")), 0o600);
        assert_eq!(mode_of(store_path.parent().unwrap()), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_lock_refuses_a_symlinked_lock_file() {
        let tmp = TempDir::new("fetch-lock-symlink");
        let store_path = tmp.path.join("mesh").join("propagation.json");
        let lock_path = store_path.with_added_extension("lock");
        let target = tmp.path.join("elsewhere.lock");
        fs::write(&target, "").unwrap();
        fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();

        let err = FetchLock::acquire(&tmp.path).err().unwrap();

        assert_eq!(
            err,
            SyncError::Store(format!(
                "{} is a symlink; expected a regular file",
                lock_path.display()
            ))
        );
        assert_eq!(
            err.to_string(),
            format!(
                "The propagation fetch state could not be written: {} is a symlink; expected a regular file",
                lock_path.display()
            )
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
    }

    #[test]
    fn fetch_lock_refuses_without_waiting_for_the_holder() {
        let tmp = TempDir::new("fetch-lock-no-wait");
        let held = FetchLock::acquire(&tmp.path).unwrap();

        let (sent, refusals) = std::sync::mpsc::channel();
        let contender = std::thread::spawn({
            let cache_dir = tmp.path.clone();
            move || sent.send(FetchLock::acquire(&cache_dir).err()).unwrap()
        });
        let refused = refusals.recv_timeout(Duration::from_secs(10));
        drop(held);
        contender.join().unwrap();

        let refused = refused.expect("a held fetch lock is refused while it is still held");
        assert!(
            matches!(refused, Some(SyncError::HeldByOtherProcess { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn fetch_lock_failures_name_the_step_that_failed() {
        let tmp = TempDir::new("fetch-lock-failures");
        let mesh = tmp.path.join("mesh");
        fs::write(&mesh, "").unwrap();
        let err = FetchLock::acquire(&tmp.path).err().unwrap();
        let SyncError::Store(reason) = &err else {
            panic!("{err:?}");
        };
        assert!(
            reason.starts_with(&format!("create directory '{}': ", mesh.display())),
            "{reason}"
        );

        fs::remove_file(&mesh).unwrap();
        let store_path = mesh.join("propagation.json");
        let lock_path = store_path.with_added_extension("lock");
        fs::create_dir_all(&lock_path).unwrap();
        let err = FetchLock::acquire(&tmp.path).err().unwrap();
        let SyncError::Store(reason) = &err else {
            panic!("{err:?}");
        };
        assert!(
            reason.starts_with(&format!("open '{}': ", lock_path.display())),
            "{reason}"
        );
    }

    #[test]
    fn a_store_opened_through_the_fetch_lock_holds_it_until_the_store_drops() {
        let tmp = TempDir::new("fetch-store-open-locked");
        let lock = FetchLock::acquire(&tmp.path).unwrap();

        let store = FetchStore::open_locked(lock, SystemTime::now()).unwrap();

        assert_eq!(store.path, tmp.path.join("mesh").join("propagation.json"));
        assert!(matches!(
            FetchLock::acquire(&tmp.path),
            Err(SyncError::HeldByOtherProcess { .. })
        ));
        drop(store);
        FetchLock::acquire(&tmp.path).unwrap();
    }

    #[test]
    fn production_mesh_code_loads_the_propagation_store_only_under_the_fetch_lock() {
        use crate::source_scan::{crate_relative, production_code, rust_files};
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let mut unlocked_loads = Vec::new();
        for path in rust_files(&[&mesh]) {
            for (index, line) in production_code(&path).iter().enumerate() {
                if line.contains("FetchStore::load(") {
                    unlocked_loads.push(format!("{}:{}", crate_relative(&path), index + 1));
                }
            }
        }
        assert!(
            unlocked_loads.is_empty(),
            "production code loads the propagation store without the fetch lock: {unlocked_loads:?}"
        );

        let code = production_code(&mesh.join("propagation_fetch.rs"));
        let load = code
            .iter()
            .position(|line| line.contains("pub(crate) fn load(path: PathBuf, now: SystemTime)"))
            .expect("the scan reaches the unlocked loader");
        let gate = code[..load]
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty());
        assert_eq!(
            gate.map(|line| line.trim()),
            Some("#[cfg(test)]"),
            "the unlocked loader is test-only, so no production build can call it"
        );
    }

    #[test]
    fn dedup_evicts_the_oldest_past_capacity_and_logs_it() {
        install_log_collector();
        let tmp = TempDir::new("fetch-dedup-cap");
        let mut store = store_at(&tmp, t_epoch(1));
        let mut ids = Vec::new();
        for i in 0..DEDUP_CAPACITY {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&(i as u64).to_be_bytes());
            assert!(store.insert(id, t_epoch(1_000 + i as u64)));
            ids.push(id);
        }
        // A repeat keeps its first `seen_at`, so it is still the oldest.
        assert!(!store.insert(ids[0], t_epoch(9_000)));
        assert_eq!(store.len(), DEDUP_CAPACITY);

        assert!(store.insert(id(0xff), t_epoch(9_001)));

        assert_eq!(store.len(), DEDUP_CAPACITY);
        assert!(!store.contains(&ids[0]));
        assert!(store.contains(&ids[1]));
        assert!(store.contains(&id(0xff)));
        let evicted = format!(
            "Forgot propagated transient {} to stay within {DEDUP_CAPACITY} remembered",
            short(&hex_lower(&ids[0]))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &evicted),
            "{evicted:?}"
        );
    }

    #[test]
    fn dedup_forgets_past_the_horizon_on_insert_and_on_load() {
        let tmp = TempDir::new("fetch-dedup-horizon");
        let mut store = store_at(&tmp, t_epoch(1_000));
        assert!(store.insert(id(1), t_epoch(1_000)));
        assert!(store.insert(
            id(2),
            t_epoch(1_000) + DEDUP_HORIZON - Duration::from_secs(1)
        ));
        assert!(store.contains(&id(1)));

        assert!(store.insert(id(3), t_epoch(1_000) + DEDUP_HORIZON));
        assert!(!store.contains(&id(1)), "exactly at the horizon is expired");
        assert!(store.contains(&id(2)));
        store.persist().unwrap();

        let reloaded = store_at(&tmp, t_epoch(1_000) + DEDUP_HORIZON);
        assert!(reloaded.contains(&id(2)));
        assert!(reloaded.contains(&id(3)));
        let later = store_at(&tmp, t_epoch(1_000) + DEDUP_HORIZON * 2);
        assert!(!later.contains(&id(2)));
        assert!(!later.contains(&id(3)));
        assert_eq!(later.len(), 0);
    }

    #[test]
    fn store_survives_a_reopen_in_the_documented_layout() {
        let tmp = TempDir::new("fetch-store-reopen");
        let path = tmp.path.join("mesh").join("propagation.json");
        let mut store = store_at(&tmp, t_epoch(5_000));
        assert!(store.insert(id(0xab), t_epoch(5_000)));
        assert!(store.record_delivered(id(0xcd), t_epoch(5_000)));
        assert_eq!(
            store.defer(id(0xef), t_epoch(4_999), true),
            Deferral::Retry { attempts: 1 }
        );
        assert_eq!(
            store.defer(id(0xef), t_epoch(5_000), false),
            Deferral::Retry { attempts: 2 }
        );
        store.record_sync("cafe", t_epoch(5_001), 3);
        store.persist().unwrap();
        assert_eq!(
            siblings_of(&path),
            ["propagation.json"],
            "the atomic write leaves no temp file behind"
        );

        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["seen"][0]["transient_id"], hex_lower(&id(0xab)));
        assert_eq!(json["seen"][0]["seen_at"], "1970-01-01T01:23:20Z");
        assert_eq!(json["seen"].as_array().unwrap().len(), 1);
        assert_eq!(json["delivered"][0]["message_id"], hex_lower(&id(0xcd)));
        assert_eq!(json["delivered"][0]["delivered_at"], "1970-01-01T01:23:20Z");
        assert_eq!(json["deferred"][0]["transient_id"], hex_lower(&id(0xef)));
        assert_eq!(json["deferred"][0]["attempts"], 2);
        assert_eq!(json["deferred"][0]["first_seen_at"], "1970-01-01T01:23:19Z");
        assert_eq!(
            json["deferred"][0]["asked"], true,
            "an unasked sighting keeps the earlier ask"
        );
        assert_eq!(json["deferred"].as_array().unwrap().len(), 1);
        assert_eq!(json["cursor"]["node"], "cafe");
        assert_eq!(json["cursor"]["last_synced_at"], "1970-01-01T01:23:21Z");
        assert_eq!(json["cursor"]["last_received"], 3);

        let reloaded = store_at(&tmp, t_epoch(5_002));
        assert!(reloaded.contains(&id(0xab)));
        assert!(!reloaded.contains(&id(0xac)));
        assert!(reloaded.was_delivered(&id(0xcd)));
        assert!(!reloaded.was_delivered(&id(0xab)));
        assert!(!reloaded.contains(&id(0xcd)), "the two sets are distinct");
        assert_eq!(
            reloaded.deferral_of(&id(0xef)),
            Some(Deferred {
                attempts: 2,
                first_seen_at: t_epoch(4_999),
                asked: true,
            })
        );
        assert_eq!(reloaded.len(), 1);
        assert_eq!(
            reloaded.cursor(),
            Some(&SyncCursor {
                node: "cafe".to_string(),
                last_synced_at: t_epoch(5_001),
                last_received: 3,
            })
        );
    }

    fn assert_set_aside(tag: &str, bytes: &[u8], what: &str) {
        install_log_collector();
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("propagation.json");
        let aside = tmp.path.join("propagation.json.corrupt");
        fs::write(&path, bytes).unwrap();

        let store = FetchStore::load(path.clone(), t_epoch(1)).expect("cache never blocks a fetch");

        assert_eq!(store.len(), 0);
        assert_eq!(store.cursor(), None);
        assert!(!path.exists());
        assert_eq!(fs::read(&aside).unwrap(), bytes);
        let path_text = path.display().to_string();
        assert!(
            warn_snapshot().iter().any(|line| line.contains(&path_text)
                && line.contains(what)
                && line.contains(&aside.display().to_string())),
            "no warning names {path_text} with {what:?}"
        );
    }

    #[test]
    fn garbage_and_malformed_stores_are_set_aside() {
        assert_set_aside(
            "fetch-store-bad-message-id",
            br#"{"version": 1, "seen": [], "delivered": [{"message_id": "zz", "delivered_at": "1970-01-01T00:00:01Z"}], "deferred": [], "cursor": null}"#,
            "holds a message id that is not 64 hex digits: 'zz'",
        );
        assert_set_aside(
            "fetch-store-bad-deferral",
            br#"{"version": 1, "seen": [], "delivered": [], "deferred": [{"transient_id": "0000000000000000000000000000000000000000000000000000000000000000", "attempts": 1, "first_seen_at": "soon"}], "cursor": null}"#,
            "holds a first_seen_at that is not RFC 3339: 'soon'",
        );
        // A quoted value is cut short, so a corrupt file cannot flood the log.
        let long = format!(
            r#"{{"version": 1, "seen": [{{"transient_id": "{}", "seen_at": "x"}}], "delivered": [], "deferred": [], "cursor": null}}"#,
            "f".repeat(300)
        );
        assert_set_aside(
            "fetch-store-long-id",
            long.as_bytes(),
            &format!("'{}...'", "f".repeat(80)),
        );
    }

    fn set_aside_text(what: &str) -> String {
        format!(
            "Propagation fetch state '{{path}}' {what}. Starting with an empty store; already fetched messages may be delivered again. The file is kept at '{{aside}}'."
        )
    }

    #[test]
    fn each_set_aside_warning_reads_in_full() {
        install_log_collector();
        let unversioned = "has no readable `version` field, so its shape is unknown; this Coyote writes version 1";
        for (tag, bytes, what) in [
            (
                "fetch-store-full-empty",
                b"".as_slice(),
                format!("{unversioned}: EOF while parsing a value at line 1 column 0"),
            ),
            (
                "fetch-store-full-garbage",
                b"{not json",
                format!("{unversioned}: key must be a string at line 1 column 2"),
            ),
            (
                "fetch-store-full-unversioned",
                br#"{"seen": []}"#,
                format!("{unversioned}: missing field `version` at line 1 column 12"),
            ),
            (
                "fetch-store-full-unknown-field",
                br#"{"version": 1, "seen": [], "delivered": [], "deferred": [], "cursor": null, "later": true}"#,
                "is not a version-1 propagation fetch state: unknown field `later`, expected one of `version`, `seen`, `delivered`, `deferred`, `cursor` at line 1 column 83".to_string(),
            ),
            (
                "fetch-store-full-bad-id",
                br#"{"version": 1, "seen": [{"transient_id": "zz", "seen_at": "1970-01-01T00:00:01Z"}], "delivered": [], "deferred": [], "cursor": null}"#,
                "holds a transient id that is not 64 hex digits: 'zz'".to_string(),
            ),
            (
                "fetch-store-full-bad-cursor-time",
                br#"{"version": 1, "seen": [], "delivered": [], "deferred": [], "cursor": {"node": "n", "last_synced_at": "later", "last_received": 0}}"#,
                "holds a last_synced_at that is not RFC 3339: 'later'".to_string(),
            ),
        ] {
            let tmp = TempDir::new(tag);
            let path = tmp.path.join("propagation.json");
            fs::write(&path, bytes).unwrap();

            let store = FetchStore::load(path.clone(), t_epoch(1)).unwrap();

            assert_eq!(store.len(), 0);
            assert_eq!(store.cursor(), None);
            assert!(!path.exists(), "the unusable file is moved aside");
            assert_eq!(fs::read(path.with_extension("json.corrupt")).unwrap(), bytes);
            assert_eq!(
                warning_naming("Propagation fetch state", &path),
                set_aside_text(&what)
            );
        }
    }

    /// One bad record makes the whole file unusable: the good records beside it are not
    /// kept.
    #[test]
    fn a_bad_record_sets_the_whole_store_aside() {
        install_log_collector();
        let tmp = TempDir::new("fetch-store-one-bad-record");
        let path = tmp.path.join("propagation.json");
        let good = "1".repeat(64);
        fs::write(
            &path,
            format!(
                r#"{{"version": 1, "seen": [{{"transient_id": "{good}", "seen_at": "1970-01-01T00:00:01Z"}}, {{"transient_id": "zz", "seen_at": "1970-01-01T00:00:01Z"}}], "delivered": [], "deferred": [], "cursor": null}}"#
            ),
        )
        .unwrap();

        let store = FetchStore::load(path.clone(), t_epoch(1)).unwrap();

        assert_eq!(store.len(), 0);
        assert!(!store.contains(&[0x11; 32]));
        assert!(!path.exists());
    }

    #[test]
    fn a_store_that_cannot_be_read_is_set_aside_naming_the_error() {
        install_log_collector();
        let tmp = TempDir::new("fetch-store-full-unreadable");
        let path = tmp.path.join("propagation.json");
        fs::create_dir_all(&path).unwrap();
        let cause = fs::read(&path).unwrap_err();

        let store = FetchStore::load(path.clone(), t_epoch(1)).unwrap();

        assert_eq!(store.len(), 0);
        assert!(path.with_extension("json.corrupt").is_dir());
        assert_eq!(
            warning_naming("Propagation fetch state", &path),
            set_aside_text(&format!("could not be read: {cause}"))
        );
    }

    /// A rename that fails leaves the file where it was, warned about, and the fetch
    /// still starts with an empty store.
    #[test]
    fn a_failed_move_aside_warning_reads_in_full() {
        install_log_collector();
        let tmp = TempDir::new("fetch-store-full-stuck");
        let path = tmp.path.join("propagation.json");
        let aside = path.with_extension("json.corrupt");
        fs::create_dir_all(aside.join("occupied")).unwrap();
        let probe = tmp.path.join("probe");
        fs::write(&probe, b"").unwrap();
        let cause = fs::rename(&probe, &aside)
            .expect_err("renaming a file onto a non-empty directory must fail");
        fs::write(&path, b"{not json").unwrap();

        let store = FetchStore::load(path.clone(), t_epoch(1)).unwrap();

        assert_eq!(store.len(), 0);
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        assert_eq!(
            warning_naming("Propagation fetch state", &path),
            set_aside_text(
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 1: key must be a string at line 1 column 2"
            )
        );
        assert_eq!(
            warning_naming("Failed to move the unusable propagation fetch state", &path),
            format!(
                "Failed to move the unusable propagation fetch state '{{path}}' to '{{aside}}': {cause}"
            )
        );
    }

    #[test]
    fn each_version_refusal_reads_in_full() {
        for (found, cause) in [
            (2, "A newer Coyote wrote it: upgrade Coyote to read it."),
            (
                0,
                "It predates this layout and no migration exists for versions before 1.",
            ),
        ] {
            let tmp = TempDir::new("fetch-store-full-version");
            let path = tmp.path.join("propagation.json");
            fs::write(&path, format!(r#"{{"version": {found}}}"#)).unwrap();

            let err = match FetchStore::load(path.clone(), t_epoch(1)) {
                Ok(_) => panic!("a version {found} store must be refused"),
                Err(err) => err,
            };

            assert_eq!(
                err,
                SyncError::StoreVersion {
                    path: path.clone(),
                    found
                }
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "Mesh propagation fetch state '{}' is version {found} but this Coyote writes version 1. {cause} It is cache: move the file aside to start fresh.",
                    path.display()
                )
            );
            assert!(path.exists(), "a refused file is left where it is");
        }
    }

    #[test]
    fn a_version_1_propagation_store_written_before_scope_still_loads() {
        // `PROPAGATION_STORE_VERSION` stays at 1 while trust/peers/knocks sit at 2: a
        // fetch state spelled with a literal `"version": 1` loads in place, is not set
        // aside, and keeps its dedup memory.
        install_log_collector();
        let tmp = TempDir::new("fetch-store-v1-before-scope");
        let path = tmp.path.join("propagation.json");
        let aside = tmp.path.join("propagation.json.corrupt");
        let seen_hex = "1".repeat(64);
        let delivered_hex = "2".repeat(64);
        let bytes = format!(
            concat!(
                r#"{{"version": 1, "seen": [{{"transient_id": "{seen}", "seen_at": "1970-01-01T00:00:01Z"}}],"#,
                r#" "delivered": [{{"message_id": "{delivered}", "delivered_at": "1970-01-01T00:00:01Z"}}],"#,
                r#" "deferred": [], "cursor": null}}"#
            ),
            seen = seen_hex,
            delivered = delivered_hex,
        );
        fs::write(&path, bytes.as_bytes()).unwrap();

        let store = FetchStore::load(path.clone(), t_epoch(10))
            .expect("a version-1 propagation store still loads");

        assert_eq!(store.len(), 1, "the seen id survives the load");
        assert!(store.contains(&[0x11; 32]));
        assert!(store.was_delivered(&[0x22; 32]));
        assert_eq!(store.cursor(), None);
        assert!(path.exists(), "a loadable file is left where it is");
        assert!(!aside.exists(), "a loadable file is not set aside");
        assert!(
            !warn_snapshot()
                .iter()
                .any(|line| line.contains(&path.display().to_string())),
            "no warning names a file that loaded cleanly"
        );
    }

    #[test]
    fn refusal_errors_carry_distinct_remedies() {
        let no_identity = link_error(
            RequestError::Refused(RefusalCode::NoIdentity),
            "node1",
            "id1",
            None,
        );
        let no_access = link_error(
            RequestError::Refused(RefusalCode::NoAccess),
            "node1",
            "id1",
            None,
        );
        assert_eq!(
            no_identity,
            SyncError::NodeSawNoIdentity {
                node: "node1".to_string()
            }
        );
        assert_eq!(
            no_access,
            SyncError::NodeRefusedAccess {
                node: "node1".to_string(),
                identity_hash: "id1".to_string()
            }
        );
        assert_ne!(no_identity.to_string(), no_access.to_string());
        assert!(no_identity.to_string().contains("that proof did not reach"));
        assert!(no_access.to_string().contains("auth_required"));
        assert!(no_access.to_string().contains("id1"));
        assert_eq!(
            link_error(
                RequestError::Refused(RefusalCode::Throttled),
                "n",
                "i",
                None
            ),
            SyncError::NodeRefused(RefusalCode::Throttled)
        );
        assert_eq!(
            link_error(RequestError::LinkClosed, "n", "i", None),
            SyncError::Link(RequestError::LinkClosed)
        );
    }

    #[test]
    fn only_silence_to_the_list_request_reads_as_the_node_not_answering() {
        let silent = round_one_error(
            RequestError::Timeout {
                path: GET_PATH.to_string(),
                after: FETCH_REQUEST_TIMEOUT,
            },
            "9af2fd91",
            "id1",
            None,
        );
        assert_eq!(
            silent,
            SyncError::ListUnanswered {
                node: "9af2fd91".to_string(),
                after: FETCH_REQUEST_TIMEOUT,
            }
        );
        assert_eq!(
            silent.to_string(),
            "Mailbox server 9af2fd91 did not answer the request for its message list within 60 s, so it may be down, busy or out of reach on this path (a mailbox server that does not allow your user ID refuses it rather than staying silent); .mesh messaging sync tries again, and .mesh config show shows when it was last seen"
        );
        assert_eq!(
            round_one_error(RequestError::Refused(RefusalCode::NoAccess), "n", "i", None),
            SyncError::NodeRefusedAccess {
                node: "n".to_string(),
                identity_hash: "i".to_string(),
            },
            "a refusal is the node answering, not its silence"
        );
        let closed = round_one_error(RequestError::LinkClosed, "9af2fd91", "id1", None);
        assert_eq!(
            closed,
            SyncError::ListLinkClosed {
                node: "9af2fd91".to_string(),
            }
        );
        assert_eq!(
            closed.to_string(),
            "The connection to mailbox server 9af2fd91 closed before it answered the request for its message list, so the mailbox server stopped answering or the way to it broke; .mesh messaging sync tries again, and .mesh config show shows when it was last seen"
        );
        for not_silence in [
            RequestError::LocalTimeout {
                path: GET_PATH.to_string(),
                after: FETCH_REQUEST_TIMEOUT,
            },
            RequestError::ResponseIncomplete {
                path: GET_PATH.to_string(),
                after: FETCH_REQUEST_TIMEOUT,
            },
            RequestError::RequestIncomplete {
                path: GET_PATH.to_string(),
                after: FETCH_REQUEST_TIMEOUT,
            },
            RequestError::LinkFailed("the relay hung up".to_string()),
        ] {
            assert_eq!(
                round_one_error(not_silence.clone(), "n", "i", None),
                SyncError::Link(not_silence)
            );
        }
    }

    #[test]
    fn a_local_timeout_in_a_fetch_says_it_was_this_node_not_the_propagation_node() {
        let text = SyncError::Link(RequestError::LocalTimeout {
            path: GET_PATH.to_string(),
            after: FETCH_REQUEST_TIMEOUT,
        })
        .to_string();
        assert_eq!(
            text,
            "This session's own mesh transport did not finish its part of the sync within 60 s, handing a request to the connection or looking up a sender's key, so this says nothing about the mailbox server; .mesh messaging sync tries again"
        );
        assert!(!text.contains("did not answer"), "{text}");
        assert_eq!(seconds(Duration::from_millis(1500)), "1.5 s");
    }

    #[test]
    fn a_link_that_never_came_up_names_the_node_and_when_the_sync_retries() {
        let never_linked = RequestError::LinkActivationTimeout {
            path: GET_PATH.to_string(),
            after: Duration::from_secs(10),
            recently_seen: true,
            retried_to: None,
        };
        let every = Some(Duration::from_secs(300));
        let err = fetch_error(never_linked.clone(), "9af2fd91", "id1", every);
        assert_eq!(
            err,
            SyncError::ListLinkTimeout {
                node: "9af2fd91".to_string(),
                after: Duration::from_secs(10),
                retry_every: every,
            }
        );
        assert_eq!(
            round_one_error(never_linked.clone(), "9af2fd91", "id1", every),
            err,
            "a link that never came up reads the same wherever the fetch was"
        );
        let text = err.to_string();
        assert_eq!(
            text,
            "Mailbox server 9af2fd91 did not open a connection within 10 s; it may be restarting or out of reach. The automatic sync retries every 300 s, or run .mesh messaging sync again; .mesh config show shows when it is seen again"
        );
        assert!(!text.contains("No mesh link to the peer"), "{text}");
        let farewell = left_mesh_hint_when(true).trim().trim_end_matches('.');
        assert!(!farewell.is_empty());
        assert!(!text.contains(farewell), "{text}");

        let manual = fetch_error(never_linked, "9af2fd91", "id1", None).to_string();
        assert_eq!(
            manual,
            "Mailbox server 9af2fd91 did not open a connection within 10 s; it may be restarting or out of reach. Run .mesh messaging sync again; .mesh config show shows when it is seen again"
        );
        assert!(!manual.contains("automatic"), "{manual}");
    }

    #[test]
    fn no_fetch_error_calls_the_propagation_node_a_peer() {
        let after = Duration::from_secs(10);
        let path = GET_PATH.to_string();
        let mut failures = vec![
            RequestError::Timeout {
                path: path.clone(),
                after,
            },
            RequestError::LinkActivationTimeout {
                path: path.clone(),
                after,
                recently_seen: true,
                retried_to: None,
            },
            RequestError::LocalTimeout {
                path: path.clone(),
                after,
            },
            RequestError::IdentifyTimeout {
                path: path.clone(),
                after,
            },
            RequestError::ResponseIncomplete {
                path: path.clone(),
                after,
            },
            RequestError::RequestIncomplete {
                path: path.clone(),
                after,
            },
            RequestError::LinkFailed("request not sent".to_string()),
            RequestError::LinkDropped,
            RequestError::LinkNotOpened("no known path to destination 00".to_string()),
            RequestError::LinkClosed,
            RequestError::Oversize { len: 2, max: 1 },
            RequestError::ResponseOversize { max: 1 },
            RequestError::Decode("short".to_string()),
            RequestError::Send("refused".to_string()),
            RequestError::UnsupportedVersion {
                found: None,
                min: 1,
                max: 1,
            },
            RequestError::NotRunning,
            RequestError::Shutdown,
            RequestError::LateLinkUnanswered {
                path: path.clone(),
                after,
            },
        ];
        failures.extend(
            [
                RefusalCode::NoIdentity,
                RefusalCode::NoAccess,
                RefusalCode::InvalidKey,
                RefusalCode::InvalidData,
                RefusalCode::InvalidStamp,
                RefusalCode::Throttled,
                RefusalCode::NotFound,
                RefusalCode::Timeout,
            ]
            .map(RequestError::Refused),
        );
        let mut covered = std::collections::BTreeSet::new();
        for failure in failures {
            covered.insert(request_error_variant(&failure));
            for err in [
                fetch_error(failure.clone(), "9af2fd91", "id1", None),
                round_one_error(failure.clone(), "9af2fd91", "id1", None),
            ] {
                let text = err.to_string().to_lowercase();
                assert!(!text.contains("peer"), "{failure:?}: {text}");
            }
        }
        assert_eq!(
            covered.len(),
            REQUEST_ERROR_VARIANTS,
            "every RequestError variant is sampled"
        );
    }

    const REQUEST_ERROR_VARIANTS: usize = 19;

    /// No wildcard arm: a new `RequestError` variant fails to compile here until it is
    /// numbered, `REQUEST_ERROR_VARIANTS` raised and a sample of it added to the sweep.
    fn request_error_variant(err: &RequestError) -> usize {
        match err {
            RequestError::Timeout { .. } => 0,
            RequestError::LinkActivationTimeout { .. } => 1,
            RequestError::LocalTimeout { .. } => 2,
            RequestError::IdentifyTimeout { .. } => 3,
            RequestError::ResponseIncomplete { .. } => 4,
            RequestError::RequestIncomplete { .. } => 5,
            RequestError::LinkFailed(_) => 6,
            RequestError::LinkNotOpened(_) => 7,
            RequestError::LinkClosed => 8,
            RequestError::Oversize { .. } => 9,
            RequestError::ResponseOversize { .. } => 10,
            RequestError::Decode(_) => 11,
            RequestError::Send(_) => 12,
            RequestError::Refused(_) => 13,
            RequestError::UnsupportedVersion { .. } => 14,
            RequestError::NotRunning => 15,
            RequestError::Shutdown => 16,
            RequestError::LinkDropped => 17,
            RequestError::LateLinkUnanswered { .. } => 18,
        }
    }

    #[test]
    fn a_sync_that_failed_on_the_link_says_what_happened_why_and_what_to_run() {
        let path = GET_PATH.to_string();
        let after = Duration::from_secs(10);
        let text = |err: RequestError| fetch_error(err, "9af2fd91", "id1", None).to_string();
        assert_eq!(
            text(RequestError::IdentifyTimeout {
                path: path.clone(),
                after
            }),
            "This session's own mesh transport did not send its identity proof to the mailbox server within 10 s, so this says nothing about the mailbox server, which was never asked for its messages; .mesh messaging sync tries again"
        );
        assert_eq!(
            text(RequestError::ResponseIncomplete {
                path: path.clone(),
                after
            }),
            "The mailbox server started to answer, but the answer had not finished arriving within 10 s, so the way to it is slow or was cut; .mesh messaging sync tries again"
        );
        assert_eq!(
            text(RequestError::RequestIncomplete { path, after }),
            "The request to the mailbox server was too large for one packet, and its upload had not finished within 10 s, so the mailbox server never had all of it to answer; .mesh messaging sync tries again"
        );
        assert_eq!(
            text(RequestError::ResponseOversize { max: 1024 }),
            "The mailbox server answered with more than the 1024 bytes this sync allows, so the answer was dropped; run .mesh messaging sync again, and if it fails the same way, tell the mailbox server's operator that it serves more than a sync asks for"
        );
    }

    #[tokio::test]
    async fn transport_keys_skip_peer_records_whose_destination_is_not_a_hash() {
        let tmp = TempDir::new("fetch-keys-guard");
        let peers = PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap();
        let identity = TransportIdentity::new_from_rand(OsRng);
        let transport = Transport::new(transport_config("t", &identity, false));
        // 32 bytes whose first two are one character: upstream's parser slices the string
        // by byte and panics on it, as it does on 32 ASCII non-hex bytes.
        let non_ascii = format!("\u{e9}{}", "0".repeat(30));
        assert_eq!(non_ascii.len(), 32);
        assert_eq!(canonical_hash(&non_ascii), None);
        let unknown_but_valid = identity.as_identity().address_hash.to_hex_string();
        for destination_hash in [non_ascii, "zz".repeat(16), unknown_but_valid.clone()] {
            peers.observe(
                PeerSighting {
                    destination_hash,
                    identity_hash: unknown_but_valid.clone(),
                    name_hash: String::new(),
                    public_key: None,
                    display_name: None,
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
        }
        assert_eq!(peers.snapshot().len(), 3);

        let keys =
            TransportKeys::build(&transport, &peers, Deadline::after(Duration::from_secs(5)))
                .await
                .unwrap();

        assert!(
            keys.by_delivery.is_empty(),
            "two records are not hashes and the third names a destination the transport never heard"
        );
    }

    #[test]
    fn fetch_modules_never_name_anything_that_could_act_on_a_message() {
        // Assembled at runtime so this test's own text does not match the probes.
        let needles = [
            ["crate::", "client"].concat(),
            ["crate::", "agent"].concat(),
            ["en", "voy"].concat(),
            ["En", "voy"].concat(),
            ["mo", "del"].concat(),
        ];
        let mut checked = 0;
        for path in rust_sources() {
            let name = path.file_name().unwrap().to_str().unwrap();
            if name != "propagation_fetch.rs" && name != "propagation_nodes.rs" {
                continue;
            }
            checked += 1;
            let source = read_source(&path);
            let production = source
                .split(&["#[cfg(test)]\n", "mod tests"].concat())
                .next()
                .unwrap();
            assert!(
                production.len() < source.len(),
                "{} has no tests",
                path.display()
            );
            for needle in &needles {
                assert!(
                    !production.contains(needle),
                    "{} must not reference {needle}",
                    path.display()
                );
            }
        }
        assert_eq!(checked, 2);
    }

    mod source_ask_tests {
        use super::*;

        /// Keys a test registers, plus the sources the peer table could name a
        /// destination for, each with the key an answered ask would bring (`None` when the
        /// mesh stays silent). Counts the asks that reached it and the requests that went
        /// out.
        #[derive(Default)]
        struct AskingKeys {
            known: Mutex<HashMap<AddressHash, Identity>>,
            in_table: HashMap<AddressHash, Option<Identity>>,
            asks: Mutex<usize>,
            requests: Mutex<Vec<AddressHash>>,
        }

        impl AskingKeys {
            fn in_table(mut self, identity: &Identity, answers: bool) -> Self {
                self.in_table
                    .insert(lxmf_delivery_hash(identity), answers.then_some(*identity));
                self
            }

            fn asks(&self) -> usize {
                *self.asks.lock()
            }

            fn requests(&self) -> Vec<AddressHash> {
                self.requests.lock().clone()
            }
        }

        #[async_trait]
        impl SourceKeys for AskingKeys {
            async fn identity_for(
                &self,
                source: &AddressHash,
            ) -> Result<Option<Identity>, RequestError> {
                Ok(self.known.lock().get(source).copied())
            }

            async fn ask_for_source(
                &self,
                source: &AddressHash,
            ) -> Result<SourceAsk, RequestError> {
                *self.asks.lock() += 1;
                let Some(answer) = self.in_table.get(source) else {
                    return Ok(SourceAsk::NotInTable);
                };
                self.requests.lock().push(*source);
                if let Some(identity) = answer {
                    self.known.lock().insert(*source, *identity);
                }
                Ok(SourceAsk::Asked(answer.is_some()))
            }
        }

        struct AskBench {
            recipient: CorePrivateIdentity,
            trust: Arc<TrustStore>,
            sink: CountingSink,
            store: FetchStore,
            _tmp: TempDir,
        }

        impl AskBench {
            fn new(tag: &str, trusted: &Identity) -> Self {
                let (trust, tmp) = TrustList::default()
                    .identity(&identity_hex(trusted), true)
                    .open(tag);
                let store =
                    FetchStore::load(tmp.path.join("propagation.json"), SystemTime::now()).unwrap();
                Self {
                    recipient: CorePrivateIdentity::new_from_rand(OsRng),
                    trust,
                    sink: CountingSink::default(),
                    store,
                    _tmp: tmp,
                }
            }

            fn me(&self) -> Identity {
                transport_identity_of(&self.recipient)
            }

            /// One fetch's worth of bodies through one pipeline, so asks are shared the
            /// way they are within a real fetch.
            async fn fetch(&mut self, keys: &AskingKeys, bodies: &[Vec<u8>]) -> FetchReport {
                let pipeline = BodyPipeline {
                    recipient: &self.recipient,
                    delivery: lxmf_delivery_hash(&transport_identity_of(&self.recipient)),
                    keys,
                    trust: &self.trust,
                    sink: &self.sink,
                    hold: &TakeAll,
                    node: "fake",
                    asked: Mutex::default(),
                    cancel: CancellationToken::new(),
                };
                let mut report = FetchReport::new("fake".to_string());
                process_bodies(
                    &pipeline,
                    bodies,
                    &mut self.store,
                    &Mutex::default(),
                    &mut report,
                )
                .await
                .unwrap();
                report
            }
        }

        #[tokio::test]
        async fn a_source_in_the_peer_table_is_asked_for_once_per_fetch_before_deferring() {
            install_log_collector();
            let sender = CorePrivateIdentity::new_from_rand(OsRng);
            let sender_id = transport_identity_of(&sender);
            let mut bench = AskBench::new("fetch-ask-once", &sender_id);
            let keys = AskingKeys::default().in_table(&sender_id, false);
            let me = bench.me();
            let bodies = vec![
                honest_body(&sender, &me, b"first"),
                honest_body(&sender, &me, b"second"),
            ];

            let report = bench.fetch(&keys, &bodies).await;

            assert_eq!(keys.requests(), vec![lxmf_delivery_hash(&sender_id)]);
            assert_eq!(
                keys.asks(),
                1,
                "the second body from the same source does not ask"
            );
            assert_eq!((report.deferred, report.deferred_after_ask), (2, 2));
            assert_eq!(bench.sink.count(), 0);
            let line = debug_snapshot()
                .into_iter()
                .find(|line| {
                    line.contains(short(&hex_lower(&transient_id_of(&bodies[0]))))
                        && line.contains("deferred transient")
                })
                .expect("a deferral line for the first body");
            assert!(
                line.contains(&format!("claimed source; {ASKED_FOR_SOURCE}, sighting 1")),
                "{line}"
            );

            let report = bench.fetch(&keys, &bodies).await;

            assert_eq!(keys.asks(), 1, "a later sighting does not ask again");
            assert_eq!((report.deferred, report.deferred_after_ask), (2, 0));
            for body in &bodies {
                assert_eq!(
                    bench
                        .store
                        .deferral_of(&transient_id_of(body))
                        .map(|d| d.attempts),
                    Some(2)
                );
            }
        }

        #[tokio::test]
        async fn a_source_the_peer_table_does_not_know_is_deferred_with_no_request() {
            install_log_collector();
            let sender = CorePrivateIdentity::new_from_rand(OsRng);
            let sender_id = transport_identity_of(&sender);
            let mut bench = AskBench::new("fetch-ask-none", &sender_id);
            let keys = AskingKeys::default();
            let body = honest_body(&sender, &bench.me(), b"from afar");

            let report = bench.fetch(&keys, std::slice::from_ref(&body)).await;

            assert!(keys.requests().is_empty());
            assert_eq!((report.deferred, report.deferred_after_ask), (1, 0));
            let expected = format!(
                "Propagation fetch from fake: claimed source {} is not in the peer table, so there is no destination to ask the mesh for",
                short(&lxmf_delivery_hash(&sender_id).to_hex_string())
            );
            assert!(
                debug_snapshot().iter().any(|line| line == &expected),
                "no debug line {expected:?}"
            );
        }

        #[tokio::test]
        async fn senders_past_the_ask_cap_stay_unasked_for_a_later_sync() {
            install_log_collector();
            let senders: Vec<_> = (0..=MAX_SOURCE_ASKS_PER_FETCH)
                .map(|_| CorePrivateIdentity::new_from_rand(OsRng))
                .collect();
            let ids: Vec<_> = senders.iter().map(transport_identity_of).collect();
            let mut bench = AskBench::new("fetch-ask-cap", &ids[0]);
            let keys = ids
                .iter()
                .fold(AskingKeys::default(), |keys, id| keys.in_table(id, false));
            let me = bench.me();
            let bodies: Vec<_> = senders
                .iter()
                .map(|sender| honest_body(sender, &me, b"many"))
                .collect();

            let report = bench.fetch(&keys, &bodies).await;

            assert_eq!(keys.requests().len(), MAX_SOURCE_ASKS_PER_FETCH);
            assert_eq!(
                (report.deferred, report.deferred_after_ask),
                (MAX_SOURCE_ASKS_PER_FETCH + 1, MAX_SOURCE_ASKS_PER_FETCH)
            );
            let last = transient_id_of(bodies.last().unwrap());
            assert_eq!(bench.store.deferral_of(&last).map(|d| d.asked), Some(false));
            let expected = format!(
                "Propagation fetch from fake: claimed source {} not asked for yet: this fetch already asked the mesh for {MAX_SOURCE_ASKS_PER_FETCH} senders; a later sync asks",
                short(&lxmf_delivery_hash(ids.last().unwrap()).to_hex_string())
            );
            assert!(
                debug_snapshot().iter().any(|line| line == &expected),
                "no debug line {expected:?}"
            );

            let report = bench.fetch(&keys, &bodies).await;

            assert_eq!(
                keys.requests().len(),
                MAX_SOURCE_ASKS_PER_FETCH + 1,
                "only the sender left unasked is asked for at the next sync"
            );
            assert_eq!(report.deferred_after_ask, 1);
        }

        #[tokio::test]
        async fn an_answered_ask_delivers_the_body_in_the_same_fetch() {
            let sender = CorePrivateIdentity::new_from_rand(OsRng);
            let sender_id = transport_identity_of(&sender);
            let mut bench = AskBench::new("fetch-ask-answered", &sender_id);
            let keys = AskingKeys::default().in_table(&sender_id, true);
            let body = honest_body(&sender, &bench.me(), b"hello again");

            let report = bench.fetch(&keys, std::slice::from_ref(&body)).await;

            assert_eq!(keys.requests().len(), 1);
            assert_eq!((report.delivered, report.deferred), (1, 0));
            assert_eq!(
                bench.sink.only().content.as_deref(),
                Some(&b"hello again"[..])
            );
        }

        /// Knows one sender's key and never answers an ask for any other, so a fetch that
        /// reaches such an ask can only end by being dropped.
        struct StalledAskKeys {
            source: AddressHash,
            identity: Identity,
        }

        #[async_trait]
        impl SourceKeys for StalledAskKeys {
            async fn identity_for(
                &self,
                source: &AddressHash,
            ) -> Result<Option<Identity>, RequestError> {
                Ok((*source == self.source).then_some(self.identity))
            }

            async fn ask_for_source(
                &self,
                _source: &AddressHash,
            ) -> Result<SourceAsk, RequestError> {
                std::future::pending().await
            }
        }

        mod ask_stop_tests {
            use super::*;

            /// A stop while an ask waits on a silent mesh ends that wait at once: the body
            /// defers unasked, as when the lookup time is spent, the loop still finishes,
            /// and the body delivered before the ask stays delivered.
            #[tokio::test]
            async fn a_stop_during_a_stalled_ask_defers_the_body_unasked() {
                install_log_collector();
                let known = CorePrivateIdentity::new_from_rand(OsRng);
                let known_id = transport_identity_of(&known);
                let stranger = CorePrivateIdentity::new_from_rand(OsRng);
                let stranger_id = transport_identity_of(&stranger);
                let mut bench = AskBench::new("fetch-ask-stopped", &known_id);
                let me = bench.me();
                let bodies = vec![
                    honest_body(&known, &me, b"delivered before the stop"),
                    honest_body(&stranger, &me, b"waits on the ask"),
                ];
                let stalled = StalledAskKeys {
                    source: lxmf_delivery_hash(&known_id),
                    identity: known_id,
                };
                let cancel = CancellationToken::new();
                let pipeline = BodyPipeline {
                    recipient: &bench.recipient,
                    delivery: lxmf_delivery_hash(&me),
                    keys: &stalled,
                    trust: &bench.trust,
                    sink: &bench.sink,
                    hold: &TakeAll,
                    node: "fake",
                    asked: Mutex::default(),
                    cancel: cancel.clone(),
                };
                let mut report = FetchReport::new("fake".to_string());
                let stop = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    cancel.cancel();
                });

                let finished = tokio::time::timeout(
                    Duration::from_secs(5),
                    process_bodies(
                        &pipeline,
                        &bodies,
                        &mut bench.store,
                        &Mutex::default(),
                        &mut report,
                    ),
                )
                .await;

                stop.await.unwrap();
                finished
                    .expect("the stop ended the stalled ask")
                    .expect("the loop finished");
                assert_eq!(bench.sink.count(), 1);
                assert_eq!((report.deferred, report.deferred_after_ask), (1, 0));
                assert!(pipeline.asked.lock().is_empty(), "a stop is not kept");
                let stranger_body = transient_id_of(&bodies[1]);
                assert_eq!(
                    bench.store.deferral_of(&stranger_body).map(|d| d.asked),
                    Some(false)
                );
                let expected = format!(
                    "Propagation fetch from fake: claimed source {} not asked for yet: the fetch was stopped; the next sync asks",
                    short(&lxmf_delivery_hash(&stranger_id).to_hex_string())
                );
                assert!(
                    debug_snapshot().iter().any(|line| line == &expected),
                    "no debug line {expected:?}"
                );
            }

            /// Asks that never go out for want of time.
            #[derive(Default)]
            struct NoTimeKeys {
                asks: Mutex<usize>,
            }

            #[async_trait]
            impl SourceKeys for NoTimeKeys {
                async fn identity_for(
                    &self,
                    _source: &AddressHash,
                ) -> Result<Option<Identity>, RequestError> {
                    Ok(None)
                }

                async fn ask_for_source(
                    &self,
                    _source: &AddressHash,
                ) -> Result<SourceAsk, RequestError> {
                    *self.asks.lock() += 1;
                    Ok(SourceAsk::NoTimeLeft)
                }
            }

            /// A skip for want of time says nothing about the sender, so it is not kept:
            /// the sender's next body in the same fetch asks again, and each defers unasked.
            #[tokio::test]
            async fn an_ask_with_no_time_left_defers_unasked_and_is_not_kept() {
                install_log_collector();
                let sender = CorePrivateIdentity::new_from_rand(OsRng);
                let sender_id = transport_identity_of(&sender);
                let mut bench = AskBench::new("fetch-ask-no-time", &sender_id);
                let me = bench.me();
                let bodies = vec![
                    honest_body(&sender, &me, b"first"),
                    honest_body(&sender, &me, b"second"),
                ];
                let keys = NoTimeKeys::default();
                let pipeline = BodyPipeline {
                    recipient: &bench.recipient,
                    delivery: lxmf_delivery_hash(&me),
                    keys: &keys,
                    trust: &bench.trust,
                    sink: &bench.sink,
                    hold: &TakeAll,
                    node: "fake",
                    asked: Mutex::default(),
                    cancel: CancellationToken::new(),
                };
                let mut report = FetchReport::new("fake".to_string());

                process_bodies(
                    &pipeline,
                    &bodies,
                    &mut bench.store,
                    &Mutex::default(),
                    &mut report,
                )
                .await
                .unwrap();

                assert_eq!(*keys.asks.lock(), 2);
                assert_eq!((report.deferred, report.deferred_after_ask), (2, 0));
                assert!(pipeline.asked.lock().is_empty());
                let expected = format!(
                    "Propagation fetch from fake: claimed source {} not asked for yet: this fetch's key-lookup time is nearly spent; the next sync asks",
                    short(&lxmf_delivery_hash(&sender_id).to_hex_string())
                );
                assert!(
                    debug_snapshot().iter().any(|line| line == &expected),
                    "no debug line {expected:?}"
                );
            }

            /// The bodies delivered so far are saved before an ask waits on the network;
            /// when they cannot be, the ask is skipped rather than risk delivering them
            /// twice, and the body defers unasked.
            #[tokio::test]
            async fn a_save_that_fails_before_an_ask_skips_the_ask() {
                install_log_collector();
                let known = CorePrivateIdentity::new_from_rand(OsRng);
                let known_id = transport_identity_of(&known);
                let stranger = CorePrivateIdentity::new_from_rand(OsRng);
                let stranger_id = transport_identity_of(&stranger);
                let mut bench = AskBench::new("fetch-ask-save-failed", &known_id);
                let blocker = bench._tmp.path.join("not-a-directory");
                std::fs::write(&blocker, b"a file").unwrap();
                bench.store.path = blocker.join("propagation.json");
                let keys = AskingKeys::default().in_table(&stranger_id, true);
                keys.known
                    .lock()
                    .insert(lxmf_delivery_hash(&known_id), known_id);
                let me = bench.me();
                let bodies = vec![
                    honest_body(&known, &me, b"delivered first"),
                    honest_body(&stranger, &me, b"would be asked for"),
                ];

                let report = bench.fetch(&keys, &bodies).await;

                assert_eq!(keys.asks(), 0, "no ask went out");
                assert_eq!(bench.sink.count(), 1);
                assert_eq!((report.deferred, report.deferred_after_ask), (1, 0));
                assert!(
                    debug_snapshot().iter().any(|line| line.contains(&format!(
                        "claimed source {} not asked for yet: the messages delivered so far could not be saved first (",
                        short(&lxmf_delivery_hash(&stranger_id).to_hex_string())
                    ))),
                    "no save-failed line"
                );
            }
        }

        #[tokio::test]
        async fn a_fetch_dropped_during_an_ask_does_not_deliver_its_earlier_bodies_again() {
            let known = CorePrivateIdentity::new_from_rand(OsRng);
            let known_id = transport_identity_of(&known);
            let stranger = CorePrivateIdentity::new_from_rand(OsRng);
            let mut bench = AskBench::new("fetch-ask-dropped", &known_id);
            let me = bench.me();
            let bodies = vec![
                honest_body(&known, &me, b"delivered before the ask"),
                honest_body(&stranger, &me, b"waits on the ask"),
            ];
            let stalled = StalledAskKeys {
                source: lxmf_delivery_hash(&known_id),
                identity: known_id,
            };
            let pipeline = BodyPipeline {
                recipient: &bench.recipient,
                delivery: lxmf_delivery_hash(&me),
                keys: &stalled,
                trust: &bench.trust,
                sink: &bench.sink,
                hold: &TakeAll,
                node: "fake",
                asked: Mutex::default(),
                cancel: CancellationToken::new(),
            };
            let mut report = FetchReport::new("fake".to_string());

            let dropped = tokio::time::timeout(
                Duration::from_millis(200),
                process_bodies(
                    &pipeline,
                    &bodies,
                    &mut bench.store,
                    &Mutex::default(),
                    &mut report,
                ),
            )
            .await;

            assert!(dropped.is_err(), "the ask never answers");
            assert_eq!(bench.sink.count(), 1);

            bench.store = FetchStore::load(bench.store.path.clone(), SystemTime::now()).unwrap();
            let keys = AskingKeys::default();
            keys.known
                .lock()
                .insert(lxmf_delivery_hash(&known_id), known_id);

            let report = bench.fetch(&keys, &bodies).await;

            assert_eq!(
                bench.sink.count(),
                1,
                "the first body is not delivered again"
            );
            assert_eq!((report.delivered, report.duplicates), (0, 1));
        }
    }

    #[cfg(unix)]
    mod network {
        use super::*;
        use crate::config::Session;
        use crate::mesh::announce::AnnounceAppData;
        use crate::mesh::identity::load_or_mint_identity;
        use crate::mesh::mesh_cache_dir;
        use crate::mesh::node::{MeshRuntime, MeshSlot};
        use crate::mesh::propagation_nodes::{PROPAGATION_NODE_TABLE_FILE, PropagationNodeTable};
        use crate::mesh::request::{NAME_HASH_LEN, SizeBranch};
        use crate::mesh::test_support::network::{request_sent_as, request_went_as};
        use crate::mesh::test_support::{
            Connector, FakeNode, INTEROP_TIMEOUT, LEGACY_LINK_MTU, POLL, StartedRuntime, TestNode,
            TestNodeAttempt, mesh_paths, started_runtime, started_runtime_on, wait_until,
        };

        use rns_transport::destination::{DestinationDesc, DestinationName};
        use rns_transport::identity::PrivateIdentity as TransportIdentity;
        use rns_transport::identity_bridge::to_transport_private_identity;
        use rns_transport::iface::InterfaceSharedConfig;
        use rns_transport::iface::tcp_server::TcpServer;
        use rns_transport::resource::ResourceEventKind;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::time::{Instant, sleep, timeout};

        /// Ceiling on one whole fetch against the fake node: a link, an identify and up to
        /// three rounds over loopback.
        const FETCH_DEADLINE: Duration = Duration::from_secs(30);

        /// Files `destination` in the propagation node table under `cache_dir`, as an
        /// earlier run that heard it announce would have left it.
        fn persist_propagation_node(cache_dir: &Path, destination: DestinationDesc) {
            let persisted = PropagationNodeTable::load(
                mesh_cache_dir(cache_dir).join(PROPAGATION_NODE_TABLE_FILE),
                SystemTime::now(),
            )
            .unwrap();
            persisted.observe(
                PropagationNode {
                    destination,
                    stamp_cost: 0,
                    per_transfer_limit_kb: FETCH_TRANSFER_LIMIT_KB,
                    propagation_enabled: true,
                },
                1,
                SystemTime::now(),
            );
            persisted.persist_if_dirty().unwrap();
        }

        /// Our side: a `Connector` joined to the fake, the fake as the `PropagationNode` its
        /// announce described, and a peer table, trust list, store path and sink of its own.
        struct Fetcher {
            connector: Connector,
            node: PropagationNode,
            peers: PeerTable,
            trust: Arc<TrustStore>,
            store_path: PathBuf,
            sink: CountingSink,
            /// What `fetch` asks before taking a message, and the ids it left, which live
            /// as long as this `Fetcher` does, as a runtime's do.
            hold: Box<dyn HoldPolicy>,
            left: Mutex<LeftIds>,
            _cache: TempDir,
            _trust_dir: TempDir,
        }

        impl Fetcher {
            async fn join(fake: &FakeNode, tag: &str, list: TrustList) -> Self {
                let mut connector = Connector::connect(fake.listener.port, LEGACY_LINK_MTU).await;
                fake.announce().await;
                let (desc, app_data) = connector.learn(&fake.listener.desc.address_hash).await;
                let node = PropagationNode::from_announce(&desc, &app_data).unwrap();
                let cache = TempDir::new(tag);
                let peers =
                    PeerTable::load(cache.path.join("peers.json"), SystemTime::now()).unwrap();
                let (trust, trust_dir) = list.open(tag);
                Self {
                    connector,
                    node,
                    peers,
                    trust,
                    store_path: cache.path.join("propagation.json"),
                    sink: CountingSink::default(),
                    hold: Box::new(TakeAll),
                    left: Mutex::default(),
                    _cache: cache,
                    _trust_dir: trust_dir,
                }
            }

            fn identity(&self) -> Identity {
                *self.connector.identity.as_identity()
            }

            /// Swaps the trust list, as an operator editing `trust.yaml` between fetches does;
            /// the store and peer table stay.
            fn trust_as(&mut self, tag: &str, list: TrustList) {
                let (trust, trust_dir) = list.open(tag);
                self.trust = trust;
                self._trust_dir = trust_dir;
            }

            /// Hears `identity`'s `lxmf.delivery` announce from the fake, as a reference
            /// peer's reaches us.
            async fn learn_delivery(&mut self, fake: &FakeNode, identity: TransportIdentity) {
                self.learn_announce(fake, identity, DestinationName::new("lxmf", "delivery"))
                    .await;
            }

            /// Our interface is new to its transport, whose announce ingress control holds a
            /// second announce arriving within a second of the node's for a minute.
            async fn admit_every_announce(&self) {
                self.connector
                    .transport
                    .iface_manager()
                    .lock()
                    .await
                    .set_shared_config(
                        self.connector.iface,
                        InterfaceSharedConfig {
                            ingress_control: Some(false),
                            ..InterfaceSharedConfig::default()
                        },
                    );
            }

            /// Hears `identity`'s `name` announce from the fake and waits until our transport
            /// can resolve the announced hash to the key behind it.
            async fn learn_announce(
                &mut self,
                fake: &FakeNode,
                identity: TransportIdentity,
                name: DestinationName,
            ) -> AddressHash {
                self.admit_every_announce().await;
                let announced = fake.announce_as(identity, name).await;
                self.connector.learn(&announced).await;
                let deadline = Instant::now() + INTEROP_TIMEOUT;
                while self
                    .connector
                    .transport
                    .destination_identity(&announced)
                    .await
                    .is_none()
                {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for the announce to be cached"
                    );
                    sleep(POLL).await;
                }
                announced
            }

            /// One fetch on a store reopened from disk, as `fetch_propagated` does each time.
            async fn fetch(&self) -> Result<FetchReport, SyncError> {
                self.fetch_within(INTEROP_TIMEOUT).await
            }

            /// `fetch` with `request_timeout` bounding each request and the key lookups.
            async fn fetch_within(
                &self,
                request_timeout: Duration,
            ) -> Result<FetchReport, SyncError> {
                let mut store = self.store();
                let options = FetchOptions {
                    link_timeout: DEFAULT_LINK_TIMEOUT,
                    request_timeout,
                    path_requested: false,
                    retry_every: None,
                };
                timeout(
                    FETCH_DEADLINE,
                    fetch(
                        &self.connector.transport,
                        &self.connector.identity,
                        &self.node,
                        &self.peers,
                        &self.trust,
                        &mut store,
                        &self.sink,
                        self.hold.as_ref(),
                        &self.left,
                        &options,
                        CancellationToken::new(),
                    ),
                )
                .await
                .expect("the fetch must finish within FETCH_DEADLINE")
            }

            fn store(&self) -> FetchStore {
                FetchStore::load(self.store_path.clone(), SystemTime::now()).unwrap()
            }

            async fn stop(self) {
                self.connector.stop().await;
            }
        }

        fn bodies(bodies: &[Vec<u8>]) -> Value {
            Value::Array(
                bodies
                    .iter()
                    .map(|body| Value::Binary(body.clone()))
                    .collect(),
            )
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn three_rounds_identify_first_and_put_the_reference_bytes_on_the_wire() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-rounds", TrustList::default()).await;
            let ids = [id(1), id(2)];
            // Garbage past the size floor: discarded once received, which is all this test
            // needs of them. The second alone is over the 431-byte link MDU, so the reply
            // carrying it is the one that crosses the link as a resource.
            let small = vec![0x5a; 200];
            let large = vec![0xa5; 600];
            fake.script.reply_with([
                ids_value(&ids),
                bodies(&[small.clone(), large.clone()]),
                Value::Array(vec![]),
            ]);

            // `request_went_as` drains its receiver, so the inbound count reads a second
            // subscription to the same channel.
            let mut resources = fetcher.connector.transport.resource_events();
            let mut inbound = fetcher.connector.transport.resource_events();
            let report = fetcher.fetch().await.unwrap();

            assert_eq!(
                report,
                FetchReport {
                    node: fake.hex(),
                    listed: 2,
                    wanted: 2,
                    received: 2,
                    delivered: 0,
                    presence: 0,
                    duplicates: 0,
                    discarded: 2,
                    deferred: 0,
                    deferred_after_ask: 0,
                    acknowledged: 2,
                    left_for_session: 0,
                }
            );
            let seen = fake.script.seen();
            assert_eq!(seen.len(), 3);
            let ours = fetcher.identity().address_hash;
            for round in &seen {
                assert_eq!(round.identity, Some(ours), "identified before every round");
            }
            assert_eq!(packed(&seen[0].data), vec![0x92, 0xc0, 0xc0]);
            let round2 = packed(&seen[1].data);
            assert_eq!(round2, expected_get(&ids, &[]));
            assert_eq!(&round2[..4], &[0x93, 0x92, 0xc4, 0x20]);
            assert_eq!(&round2[round2.len() - 3..], &[0x90, 0xcc, 0xf0]);
            let round3 = packed(&seen[2].data);
            assert_eq!(
                round3,
                expected_ack(&[transient_id_of(&small), transient_id_of(&large)])
            );
            assert_eq!(&round3[..5], &[0x92, 0xc0, 0x92, 0xc4, 0x20]);
            // Every round's request fits one packet at the legacy MTU, however large the
            // reply to it is: the library raised no sender-side resource event across the
            // three rounds, and every round's log line says so too.
            assert_eq!(
                request_went_as(&mut resources),
                SizeBranch::Packet,
                "no round of the fetch went out as a resource"
            );
            for round in &seen {
                assert!(request_sent_as(
                    round.request_id,
                    GET_PATH,
                    SizeBranch::Packet
                ));
            }
            let mut replies_as_resource = 0;
            while let Ok(event) = inbound.try_recv() {
                if let ResourceEventKind::Complete(complete) = event.kind
                    && complete.is_response
                {
                    replies_as_resource += 1;
                }
            }
            assert_eq!(
                replies_as_resource, 1,
                "exactly one reply crossed the link as a resource"
            );

            // Every round transition is logged with its counts, under the node's short hash.
            let prefix = format!("Propagation fetch from {}: ", short(&fake.hex()));
            let transitions = [
                format!(
                    "identified as {}, round 1 list requested",
                    short(&identity_hex(&fetcher.identity()))
                ),
                "listed 2, wanting 2, have 0".to_string(),
                format!("round 2 requested 2 bodies within {FETCH_TRANSFER_LIMIT_KB} kB"),
                "received 2 bodies (800 bytes)".to_string(),
                "round 3 acknowledging 2 bodies, leaving 0 deferred on the node".to_string(),
                "round 3 acknowledged 2; delivered 0, presence 0, duplicates 0, discarded 2, deferred 0"
                    .to_string(),
            ];
            let log = debug_snapshot();
            for transition in &transitions {
                let line = format!("{prefix}{transition}");
                assert!(log.iter().any(|entry| entry == &line), "{line:?}");
            }

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_untrusted_sender_is_discarded_and_a_trusted_one_delivered() {
            let fake = FakeNode::listen().await;
            let mut fetcher =
                Fetcher::join(&fake, "fetch-net-untrusted", TrustList::default()).await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let sender_hex = identity_hex(sender.as_identity());
            let sender_delivery = lxmf_delivery_hash(sender.as_identity()).to_hex_string();
            fetcher.learn_delivery(&fake, sender).await;

            let unwanted = honest_body(&sender_core, &fetcher.identity(), b"unwanted");
            let unwanted_id = transient_id_of(&unwanted);
            fake.script.reply_with([
                ids_value(&[unwanted_id]),
                bodies(&[unwanted]),
                Value::Array(vec![]),
            ]);
            let report = fetcher.fetch().await.unwrap();
            assert_eq!(fetcher.sink.count(), 0);
            assert_eq!(
                (report.received, report.discarded, report.delivered),
                (1, 1, 0)
            );
            assert!(fetcher.store().contains(&unwanted_id));
            assert_eq!(
                packed(&fake.script.seen()[2].data),
                expected_ack(&[unwanted_id])
            );

            fetcher.trust_as(
                "fetch-net-trusted",
                TrustList::default().identity(&sender_hex, true),
            );
            let wanted = honest_body(&sender_core, &fetcher.identity(), b"wanted");
            let wanted_id = transient_id_of(&wanted);
            fake.script.reply_with([
                ids_value(&[wanted_id]),
                bodies(&[wanted]),
                Value::Array(vec![]),
            ]);
            let report = fetcher.fetch().await.unwrap();
            assert_eq!(
                (report.received, report.discarded, report.delivered),
                (1, 0, 1)
            );
            let delivered = fetcher.sink.only();
            assert_eq!(delivered.transient_id, wanted_id);
            assert_eq!(delivered.source_identity_hash, sender_hex);
            assert_eq!(delivered.source_delivery_hash, sender_delivery);
            assert_eq!(delivered.title, Some(b"hello".to_vec()));
            assert_eq!(delivered.content, Some(b"wanted".to_vec()));
            let store = fetcher.store();
            assert!(store.contains(&wanted_id));
            assert!(
                store.contains(&unwanted_id),
                "the first fetch's id is still remembered"
            );
            assert_eq!(fake.script.seen().len(), 6);

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_reference_refusal_codes_become_their_own_errors() {
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-refused", TrustList::default()).await;
            let node = short(&fake.hex()).to_string();
            let ours = identity_hex(&fetcher.identity());

            fake.script.reply_with([Value::from(0xf0u8)]);
            let no_identity = fetcher.fetch().await.unwrap_err();
            assert_eq!(
                no_identity,
                SyncError::NodeSawNoIdentity { node: node.clone() }
            );

            fake.script.reply_with([Value::from(0xf1u8)]);
            let no_access = fetcher.fetch().await.unwrap_err();
            assert_eq!(
                no_access,
                SyncError::NodeRefusedAccess {
                    node,
                    identity_hash: ours.clone(),
                }
            );
            assert!(no_access.to_string().contains(&ours));
            assert_ne!(no_identity.to_string(), no_access.to_string());
            assert_eq!(
                fake.script.seen().len(),
                2,
                "a refusal ends the fetch at round 1"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_node_silent_to_the_list_request_is_reported_and_the_cursor_stays() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-silent", TrustList::default()).await;
            let node = short(&fake.hex()).to_string();
            fake.script.reply_with([Value::Array(vec![])]);
            fetcher.fetch().await.unwrap();
            let before = fetcher
                .store()
                .cursor()
                .cloned()
                .expect("the empty list was a completed sync");

            // Nothing scripted: the fake hears round 1 and never answers it.
            let after = Duration::from_secs(2);
            let err = fetcher.fetch_within(after).await.unwrap_err();

            assert_eq!(
                err,
                SyncError::ListUnanswered {
                    node: node.clone(),
                    after,
                }
            );
            let text = err.to_string();
            assert!(
                text.starts_with(&format!(
                    "Mailbox server {node} did not answer the request for its message list within 2 s"
                )),
                "{text}"
            );
            assert!(
                text.ends_with(
                    ".mesh messaging sync tries again, and .mesh config show shows when it was last seen"
                ),
                "{text}"
            );
            assert_eq!(
                fake.script.seen().len(),
                2,
                "each fetch asked for the list once"
            );
            assert_eq!(
                fetcher.store().cursor(),
                Some(&before),
                "a fetch that got no list is not a sync"
            );
            assert!(
                debug_snapshot().iter().any(|line| line.contains(&format!(
                    "Propagation fetch from {node}: round 1 ended without a list: Mailbox server {node} did not answer"
                ))),
                "the silence is logged where the fetch's own lines are"
            );
            assert!(
                !debug_snapshot().iter().any(|line| line
                    .starts_with(&format!("Propagation fetch from {node}: ended on an error"))),
                "round 1 logs its failure once, through its own classifier"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        /// A node that refuses this identity, then lets it in, as an operator adding it to
        /// the allowed list does: the refusal records no sync, and the next fetch is one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_fetch_is_followed_by_a_sync_once_the_node_allows_the_identity() {
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(
                &fake,
                "fetch-net-refused-then-allowed",
                TrustList::default(),
            )
            .await;
            let node = short(&fake.hex()).to_string();

            fake.script.reply_with([Value::from(0xf1u8)]);
            assert_eq!(
                fetcher.fetch().await.unwrap_err(),
                SyncError::NodeRefusedAccess {
                    node,
                    identity_hash: identity_hex(&fetcher.identity()),
                }
            );
            assert_eq!(fetcher.store().cursor(), None, "a refusal is not a sync");

            fake.script.reply_with([Value::Array(vec![])]);
            let report = fetcher.fetch().await.unwrap();
            assert_eq!(report.listed, 0);
            let cursor = fetcher
                .store()
                .cursor()
                .cloned()
                .expect("the allowed fetch is a sync");
            assert_eq!(cursor.node, fake.hex());

            fetcher.stop().await;
            fake.stop().await;
        }

        /// Only round 1 reads as the node not answering: a node that lists a message and
        /// then never serves it times out as a plain request timeout.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_node_silent_to_the_get_request_is_a_request_timeout_not_a_silent_list() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-silent-get", TrustList::default()).await;
            let node = short(&fake.hex()).to_string();
            fake.script.reply_with([ids_value(&[id(1)])]);

            let err = fetcher
                .fetch_within(Duration::from_secs(2))
                .await
                .unwrap_err();

            assert!(
                matches!(err, SyncError::Link(RequestError::Timeout { .. })),
                "{err:?}"
            );
            assert_eq!(fake.script.seen().len(), 2, "the list and the get went out");
            assert_eq!(fetcher.store().cursor(), None);
            let ended = format!(
                "Propagation fetch from {node}: ended on an error: {}",
                redact_hashes(&err.to_string())
            );
            assert!(
                debug_snapshot().iter().any(|line| line == &ended),
                "the silent get is logged where the fetch's own lines are: {ended}"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn remembered_ids_are_purged_as_haves_after_a_restart() {
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-restart", TrustList::default()).await;
            let a = vec![0x11; 150];
            let b = vec![0x22; 150];
            let ids = [transient_id_of(&a), transient_id_of(&b)];
            fake.script
                .reply_with([ids_value(&ids), bodies(&[a, b]), Value::Array(vec![])]);
            let first = fetcher.fetch().await.unwrap();
            assert_eq!((first.received, first.acknowledged), (2, 2));

            // The next fetch reopens the store from disk; the node still lists both.
            fake.script
                .reply_with([ids_value(&ids), Value::Array(vec![])]);
            let second = fetcher.fetch().await.unwrap();
            assert_eq!(second.listed, 2);
            assert_eq!(second.wanted, 0);
            assert_eq!(second.received, 0);
            assert_eq!(second.duplicates, 0);
            assert_eq!(second.acknowledged, 0);
            let seen = fake.script.seen();
            assert_eq!(seen.len(), 5, "no round 3 when round 2 brought nothing");
            assert_eq!(packed(&seen[4].data), expected_get(&[], &ids));

            fetcher.stop().await;
            fake.stop().await;
        }

        /// A body the hold policy leaves is not acknowledged, never reaches the store file
        /// and so is never a `have`, and is not asked for again by a later fetch of the
        /// same process; the counter says so on both fetches. A new process asks for it
        /// once more and leaves it again.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_body_left_for_another_session_stays_on_the_node_and_is_not_wanted_again() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let mut fetcher = Fetcher::join(
                &fake,
                "fetch-net-left",
                TrustList::default().identity(&identity_hex(sender.as_identity()), true),
            )
            .await;
            fetcher.learn_delivery(&fake, sender).await;
            fetcher.hold = Box::new(LeaveContent::new(b"for another session"));
            let me = fetcher.identity();
            let left = honest_body(&sender_core, &me, b"for another session");
            let taken = honest_body(&sender_core, &me, b"for this session");
            let (left_id, taken_id) = (transient_id_of(&left), transient_id_of(&taken));
            fake.script.reply_with([
                ids_value(&[left_id, taken_id]),
                bodies(&[left.clone(), taken]),
                Value::Array(vec![]),
            ]);

            let first = fetcher.fetch().await.unwrap();

            assert_eq!(
                (
                    first.received,
                    first.delivered,
                    first.left_for_session,
                    first.acknowledged
                ),
                (2, 1, 1, 1)
            );
            assert_eq!(
                fetcher.sink.only().content,
                Some(b"for this session".to_vec())
            );
            assert_eq!(
                packed(&fake.script.seen()[2].data),
                expected_ack(&[taken_id]),
                "round 3 never names the left body"
            );
            let store = fetcher.store();
            assert!(store.contains(&taken_id));
            assert!(!store.contains(&left_id));
            assert_eq!(store.deferral_of(&left_id), None);
            let on_disk = std::fs::read_to_string(&fetcher.store_path).unwrap();
            assert!(!on_disk.contains(&hex_lower(&left_id)), "{on_disk}");
            let left_line = format!(
                "Propagation fetch from {}: left transient {} on the node for the other one",
                short(&fake.hex()),
                short(&hex_lower(&left_id))
            );
            assert!(
                debug_snapshot().iter().any(|line| line == &left_line),
                "{left_line:?}"
            );

            fake.script
                .reply_with([ids_value(&[left_id, taken_id]), Value::Array(vec![])]);
            let second = fetcher.fetch().await.unwrap();

            assert_eq!(
                (second.listed, second.wanted, second.left_for_session),
                (2, 0, 1)
            );
            assert_eq!(
                (first.left_received(), second.left_received()),
                (1, 0),
                "only the fetch that read the body counts it as received and left"
            );
            let seen = fake.script.seen();
            assert_eq!(seen.len(), 5);
            assert_eq!(
                packed(&seen[4].data),
                expected_get(&[], &[taken_id]),
                "the left body is neither wanted nor a have"
            );

            // A restarted process holds no left ids, so it downloads the body once more.
            fetcher.left = Mutex::default();
            fake.script.reply_with([
                ids_value(&[left_id, taken_id]),
                bodies(&[left]),
                Value::Array(vec![]),
            ]);
            let third = fetcher.fetch().await.unwrap();

            assert_eq!(
                (third.wanted, third.left_for_session, third.acknowledged),
                (1, 1, 0)
            );
            let seen = fake.script.seen();
            assert_eq!(packed(&seen[6].data), expected_get(&[left_id], &[taken_id]));
            assert_eq!(packed(&seen[7].data), expected_ack(&[]));
            assert!(!fetcher.store().contains(&left_id));
            assert_eq!(fetcher.sink.count(), 1);

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unknown_source_is_left_on_the_node_while_a_forgery_is_acknowledged() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let mut fetcher =
                Fetcher::join(&fake, "fetch-net-deferred", TrustList::default()).await;
            let known = TransportIdentity::new_from_rand(OsRng);
            let known_delivery = lxmf_delivery_hash(known.as_identity());
            let stranger = to_core_private_identity(&TransportIdentity::new_from_rand(OsRng));
            fetcher.learn_delivery(&fake, known).await;
            let me = fetcher.identity();

            // The forgery names a source whose key this side holds, so it is proven bad
            // and deleted from the node; the orphan's source has never announced, so the
            // node keeps it.
            let forged = body_from(&stranger, &known_delivery, &me, b"forged");
            let orphan = honest_body(&stranger, &me, b"orphan");
            let (forged_id, orphan_id) = (transient_id_of(&forged), transient_id_of(&orphan));
            fake.script.reply_with([
                ids_value(&[forged_id, orphan_id]),
                bodies(&[forged, orphan.clone()]),
                Value::Array(vec![]),
            ]);
            let report = fetcher.fetch().await.unwrap();

            assert_eq!(
                (
                    report.received,
                    report.discarded,
                    report.deferred,
                    report.delivered,
                    report.acknowledged
                ),
                (2, 1, 1, 0, 1)
            );
            assert_eq!(
                packed(&fake.script.seen()[2].data),
                expected_ack(&[forged_id]),
                "round 3 names the forgery alone"
            );
            let store = fetcher.store();
            assert!(store.contains(&forged_id));
            assert!(!store.contains(&orphan_id));
            assert_eq!(store.deferral_of(&orphan_id).map(|d| d.attempts), Some(1));
            let deferred_line = format!(
                "Propagation fetch from {}: deferred transient {}: no public key known for the claimed source, sighting 1 (kept for at least {MAX_UNKNOWN_SOURCE_DEFERRALS} sightings and {} s)",
                short(&fake.hex()),
                short(&hex_lower(&orphan_id)),
                UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs()
            );
            assert!(
                debug_snapshot().iter().any(|line| line == &deferred_line),
                "{deferred_line:?}"
            );
            assert_eq!(fetcher.sink.count(), 0);

            // The node still lists both: the forgery is purged as a have, the orphan wanted,
            // served and deferred once more.
            fake.script.reply_with([
                ids_value(&[forged_id, orphan_id]),
                bodies(&[orphan]),
                Value::Array(vec![]),
            ]);
            let again = fetcher.fetch().await.unwrap();
            assert_eq!(
                (
                    again.wanted,
                    again.received,
                    again.deferred,
                    again.acknowledged
                ),
                (1, 1, 1, 0)
            );
            let seen = fake.script.seen();
            assert_eq!(
                packed(&seen[4].data),
                expected_get(&[orphan_id], &[forged_id])
            );
            assert_eq!(packed(&seen[5].data), expected_ack(&[]));
            assert_eq!(
                fetcher.store().deferral_of(&orphan_id).map(|d| d.attempts),
                Some(2)
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_coyote_peer_is_resolved_through_the_peer_table() {
            install_log_collector();
            let fake = FakeNode::listen().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let sender_identity = *sender.as_identity();
            let mut fetcher = Fetcher::join(
                &fake,
                "fetch-net-coyote-peer",
                TrustList::default().identity(&identity_hex(&sender_identity), true),
            )
            .await;
            // A Coyote peer announces its own destination, never `lxmf.delivery`.
            let name = session_destination_name("test");
            let coyote_hash = fetcher.learn_announce(&fake, sender, name).await;
            let me = fetcher.identity();
            let body = honest_body(&sender_core, &me, b"from a coyote");
            let body_id = transient_id_of(&body);

            // Control: the announce is cached, but nothing yet maps the delivery hash the
            // body names to that identity.
            fake.script.reply_with([
                ids_value(&[body_id]),
                bodies(std::slice::from_ref(&body)),
                Value::Array(vec![]),
            ]);
            let without = fetcher.fetch().await.unwrap();
            assert_eq!((without.delivered, without.deferred), (0, 1));
            let deferred = format!("deferred transient {}", short(&hex_lower(&body_id)));
            assert!(
                debug_snapshot().iter().any(|line| line.contains(&deferred)
                    && line.contains("no public key known for the claimed source")),
                "{deferred:?}"
            );

            fetcher.peers.observe(
                PeerSighting {
                    destination_hash: coyote_hash.to_hex_string(),
                    identity_hash: identity_hex(&sender_identity),
                    name_hash: hex_lower(&name.hash.as_slice()[..NAME_HASH_LEN]),
                    public_key: None,
                    display_name: Some("Sender".to_string()),
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            fake.script
                .reply_with([ids_value(&[body_id]), bodies(&[body]), Value::Array(vec![])]);
            let with = fetcher.fetch().await.unwrap();

            assert_eq!(
                (with.delivered, with.deferred, with.acknowledged),
                (1, 0, 1)
            );
            let delivered = fetcher.sink.only();
            assert_eq!(delivered.transient_id, body_id);
            assert_eq!(
                delivered.source_identity_hash,
                identity_hex(&sender_identity)
            );
            assert_eq!(
                delivered.source_delivery_hash,
                lxmf_delivery_hash(&sender_identity).to_hex_string()
            );
            let store = fetcher.store();
            assert!(store.contains(&body_id));
            assert_eq!(store.deferral_of(&body_id), None);

            fetcher.stop().await;
            fake.stop().await;
        }

        /// Seats `sender` on the fake under a session destination and records it in the
        /// fetcher's peer table, leaving the fetcher's transport unaware of it, as after a
        /// restart. Returns the session destination's hash.
        async fn seat_unheard_peer(
            fake: &FakeNode,
            fetcher: &Fetcher,
            sender: TransportIdentity,
        ) -> AddressHash {
            let sender_identity = *sender.as_identity();
            fetcher.admit_every_announce().await;
            let name = session_destination_name("test");
            let scope_hash = fake
                .listener
                .transport
                .add_destination(sender, name)
                .await
                .lock()
                .await
                .desc
                .address_hash;
            fetcher.peers.observe(
                PeerSighting {
                    destination_hash: scope_hash.to_hex_string(),
                    identity_hash: identity_hex(&sender_identity),
                    name_hash: hex_lower(&name.hash.as_slice()[..NAME_HASH_LEN]),
                    public_key: None,
                    display_name: Some("Sender".to_string()),
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            assert!(
                fetcher
                    .connector
                    .transport
                    .destination_identity(&scope_hash)
                    .await
                    .is_none(),
                "the transport has not heard the sender"
            );
            scope_hash
        }

        /// The sender is in the peer table but has not announced to this transport. The
        /// fetch's path request for the sender's destination draws the announce, and the
        /// body is delivered in the same fetch rather than deferred.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_peer_table_sender_unknown_to_the_transport_is_asked_for_and_delivered() {
            let fake = FakeNode::listen().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let sender_identity = *sender.as_identity();
            let fetcher = Fetcher::join(
                &fake,
                "fetch-net-ask-for-source",
                TrustList::default().identity(&identity_hex(&sender_identity), true),
            )
            .await;
            let scope_hash = seat_unheard_peer(&fake, &fetcher, sender).await;
            let body = honest_body(&sender_core, &fetcher.identity(), b"asked for");
            let body_id = transient_id_of(&body);
            fake.script
                .reply_with([ids_value(&[body_id]), bodies(&[body]), Value::Array(vec![])]);

            let report = fetcher.fetch().await.unwrap();

            assert_eq!(
                (report.delivered, report.deferred, report.deferred_after_ask),
                (1, 0, 0)
            );
            assert_eq!(fetcher.sink.only().transient_id, body_id);
            assert!(
                fetcher
                    .connector
                    .transport
                    .destination_identity(&scope_hash)
                    .await
                    .is_some(),
                "the answer to the path request filled the transport"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        /// A fetch whose key-lookup deadline cannot cover a path request with headroom
        /// sends none: the body defers unasked and the fetch still succeeds. The next sync,
        /// with time to spare, asks and delivers.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_fetch_short_of_time_defers_unasked_and_the_next_sync_asks() {
            let fake = FakeNode::listen().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let sender_identity = *sender.as_identity();
            let fetcher = Fetcher::join(
                &fake,
                "fetch-net-ask-no-time",
                TrustList::default().identity(&identity_hex(&sender_identity), true),
            )
            .await;
            let scope_hash = seat_unheard_peer(&fake, &fetcher, sender).await;
            let body = honest_body(&sender_core, &fetcher.identity(), b"later");
            let body_id = transient_id_of(&body);
            let served = [
                ids_value(&[body_id]),
                bodies(std::slice::from_ref(&body)),
                Value::Array(vec![]),
            ];
            fake.script.reply_with(served.clone());

            let report = fetcher
                .fetch_within(PATH_REQUEST_TIMEOUT + SOURCE_ASK_HEADROOM)
                .await
                .expect("a fetch short of time defers rather than timing out");

            assert_eq!(
                (report.delivered, report.deferred, report.deferred_after_ask),
                (0, 1, 0)
            );
            assert!(
                fetcher
                    .connector
                    .transport
                    .destination_identity(&scope_hash)
                    .await
                    .is_none(),
                "no path request went out, since an ask waits for its answer"
            );
            assert_eq!(
                fetcher.store().deferral_of(&body_id).map(|d| d.asked),
                Some(false)
            );

            fake.script.reply_with(served);
            let report = fetcher.fetch().await.unwrap();

            assert_eq!((report.delivered, report.deferred), (1, 0));
            assert_eq!(fetcher.sink.only().transient_id, body_id);

            fetcher.stop().await;
            fake.stop().await;
        }

        /// Knows `known` for the first lookup and times out on every later one, as a
        /// transport wedging between two bodies would.
        struct KeysThatWedge {
            known: Identity,
            lookups: AtomicUsize,
        }

        #[async_trait]
        impl SourceKeys for KeysThatWedge {
            async fn identity_for(
                &self,
                _source: &AddressHash,
            ) -> Result<Option<Identity>, RequestError> {
                match self.lookups.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(Some(self.known)),
                    _ => Err(RequestError::LocalTimeout {
                        path: GET_PATH.to_string(),
                        after: Duration::from_secs(1),
                    }),
                }
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn what_the_loop_recorded_is_persisted_when_a_key_lookup_fails() {
            let fake = FakeNode::listen().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_core = to_core_private_identity(&sender);
            let fetcher = Fetcher::join(
                &fake,
                "fetch-net-persist-on-error",
                TrustList::default().identity(&identity_hex(sender.as_identity()), true),
            )
            .await;
            let me = fetcher.identity();
            let first = honest_body(&sender_core, &me, b"first");
            let second = honest_body(&sender_core, &me, b"second");
            let (first_id, second_id) = (transient_id_of(&first), transient_id_of(&second));

            let recipient = to_core_private_identity(&fetcher.connector.identity);
            let keys = KeysThatWedge {
                known: *sender.as_identity(),
                lookups: AtomicUsize::new(0),
            };
            let pipeline = BodyPipeline {
                recipient: &recipient,
                delivery: lxmf_delivery_hash(&me),
                keys: &keys,
                trust: &fetcher.trust,
                sink: &fetcher.sink,
                hold: &TakeAll,
                node: "fake",
                asked: Mutex::default(),
                cancel: CancellationToken::new(),
            };
            let mut store = fetcher.store();
            let mut report = FetchReport::new(fake.hex());
            let err = process_and_persist(
                &pipeline,
                &[first, second.clone()],
                &mut store,
                &Mutex::default(),
                &mut report,
                &fake.hex(),
                SyncError::Link,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, SyncError::Link(RequestError::LocalTimeout { .. })),
                "{err:?}"
            );
            assert_eq!((report.delivered, report.deferred), (1, 0));
            assert_eq!(fetcher.sink.count(), 1);
            drop(store);

            let reopened = fetcher.store();
            assert!(reopened.contains(&first_id), "delivered before the failure");
            assert!(!reopened.contains(&second_id), "never reached a verdict");
            assert_eq!(reopened.cursor(), None, "an interrupted loop is not a sync");

            // The next fetch purges the first as a have; the second's source is unknown to
            // the transport, so it is deferred rather than delivered.
            fake.script.reply_with([
                ids_value(&[first_id, second_id]),
                bodies(&[second]),
                Value::Array(vec![]),
            ]);
            let report = fetcher.fetch().await.unwrap();
            assert_eq!(
                (
                    report.wanted,
                    report.delivered,
                    report.deferred,
                    report.acknowledged
                ),
                (1, 0, 1, 0)
            );
            assert_eq!(
                packed(&fake.script.seen()[1].data),
                expected_get(&[second_id], &[first_id])
            );
            assert_eq!(
                fetcher.sink.count(),
                1,
                "the first body is not delivered twice"
            );
            assert!(fetcher.store().cursor().is_some());

            fetcher.stop().await;
            fake.stop().await;
        }

        /// The key lookups' deadline bounds the real transport wait: a lookup stuck behind
        /// this node's own lock on the announced destination fails as a local timeout,
        /// which says nothing about the propagation node.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_key_lookup_stuck_on_the_transport_past_its_deadline_is_a_local_timeout() {
            let fake = FakeNode::listen().await;
            let mut fetcher =
                Fetcher::join(&fake, "fetch-net-keys-stuck", TrustList::default()).await;
            let mut announces = fetcher.connector.transport.recv_announces().await;
            let sender = TransportIdentity::new_from_rand(OsRng);
            let sender_hash = sender.as_identity().address_hash;
            let source = fetcher
                .learn_announce(&fake, sender, DestinationName::new("lxmf", "delivery"))
                .await;
            let filed = loop {
                let event = timeout(INTEROP_TIMEOUT, announces.recv())
                    .await
                    .expect("the transport must file the sender's announce")
                    .unwrap();
                if event.destination.lock().await.desc.address_hash == source {
                    break event.destination;
                }
            };
            let transport = &fetcher.connector.transport;

            let keys = TransportKeys::build(
                transport,
                &fetcher.peers,
                Deadline::after(Duration::from_millis(200)),
            )
            .await
            .unwrap();
            let held = filed.lock().await;
            let looked_up = keys.identity_for(&source).await;
            drop(held);
            let Err(err) = looked_up else {
                panic!("a lookup stuck past its deadline must fail");
            };

            assert!(
                matches!(&err, RequestError::LocalTimeout { path, .. } if path == GET_PATH),
                "{err:?}"
            );
            let text = SyncError::Link(err).to_string();
            assert!(!text.contains("did not answer"), "{text}");

            let keys =
                TransportKeys::build(transport, &fetcher.peers, Deadline::after(INTEROP_TIMEOUT))
                    .await
                    .unwrap();
            assert_eq!(
                keys.identity_for(&source)
                    .await
                    .unwrap()
                    .map(|identity| identity.address_hash),
                Some(sender_hash),
                "the same lookup resolves once the lock is released"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_long_list_is_wanted_in_slices_and_a_body_served_twice_is_one_duplicate() {
            let fake = FakeNode::listen().await;
            let fetcher = Fetcher::join(&fake, "fetch-net-slices", TrustList::default()).await;
            let ids: Vec<TransientId> = (0..MAX_WANTS_PER_FETCH + 5)
                .map(|i| {
                    let mut id = [0u8; 32];
                    id[..8].copy_from_slice(&(i as u64).to_be_bytes());
                    id
                })
                .collect();
            let junk = vec![0x3c; 150];
            fake.script.reply_with([
                ids_value(&ids),
                bodies(&[junk.clone(), junk.clone()]),
                Value::Array(vec![]),
            ]);

            let report = fetcher.fetch().await.unwrap();

            assert_eq!(report.listed, MAX_WANTS_PER_FETCH + 5);
            assert_eq!(report.wanted, MAX_WANTS_PER_FETCH);
            assert_eq!(
                (
                    report.received,
                    report.discarded,
                    report.duplicates,
                    report.acknowledged
                ),
                (2, 1, 1, 1)
            );
            let seen = fake.script.seen();
            let Value::Array(round2) = &seen[1].data else {
                panic!("round 2 is an array");
            };
            assert_eq!(round2[0], ids_value(&ids[..MAX_WANTS_PER_FETCH]));
            assert_eq!(round2[1], Value::Array(vec![]));
            assert_eq!(
                packed(&seen[2].data),
                expected_ack(&[transient_id_of(&junk)]),
                "one id however often it was served"
            );
            let store = fetcher.store();
            assert!(store.contains(&transient_id_of(&junk)));
            assert!(
                ids.iter().all(|id| !store.contains(id)),
                "listed but unserved ids are left for the next fetch"
            );

            fetcher.stop().await;
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_runtime_that_heard_no_node_says_so() {
            let started = started_runtime("fetch-net-no-node").await;
            let sink = CountingSink::default();
            let err = timeout(FETCH_DEADLINE, started.runtime.fetch_propagated(&sink))
                .await
                .expect("a fetch with no node must return at once")
                .unwrap_err();
            assert_eq!(
                err,
                SyncError::NoPropagationNode(NodeSelectionError::NoPropagationNode)
            );
            assert!(
                err.to_string()
                    .starts_with("No mailbox server has been seen on the mesh yet"),
                "{err}"
            );
            assert_eq!(
                err.to_string(),
                "No mailbox server has been seen on the mesh yet, so there is nothing to fetch from. Wait until one is seen, or check that the mesh service on this machine reaches one"
            );
            assert_eq!(sink.count(), 0);

            let slot = Arc::new(MeshSlot::default());
            slot.install(started.runtime.clone()).unwrap();
            assert!(slot.stop().await.unwrap());
            started.relay_handle.abort();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_runtime_fetches_from_the_node_it_heard_and_stopping_it_cancels_a_fetch() {
            // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the fake matches it.
            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let TestNodeAttempt {
                tmp,
                session: _session,
                result,
            } = TestNode::new("fetch-net-runtime")
                .rnsd_port(fake.listener.port)
                .try_start()
                .await;
            let runtime = result.unwrap();
            fake.announce().await;
            wait_until("the runtime to file the propagation node", || {
                runtime.propagation_nodes().select().is_ok()
            })
            .await;
            assert_eq!(
                runtime
                    .propagation_nodes()
                    .select()
                    .unwrap()
                    .destination
                    .address_hash
                    .to_hex_string(),
                fake.hex()
            );
            assert!(
                runtime.peers().snapshot().is_empty(),
                "a propagation node is not filed as a Coyote peer"
            );

            let sink = Arc::new(CountingSink::default());
            fake.script.reply_with([Value::Array(vec![])]);
            let report = timeout(FETCH_DEADLINE, runtime.fetch_propagated(&*sink))
                .await
                .expect("the fetch must finish within FETCH_DEADLINE")
                .unwrap();
            assert_eq!(report.node, fake.hex());
            assert_eq!(report.listed, 0);
            let store_path = mesh_cache_dir(&tmp.path.join("cache")).join("propagation.json");
            assert!(store_path.exists(), "{}", store_path.display());
            let cursor = FetchStore::load(store_path, SystemTime::now())
                .unwrap()
                .cursor()
                .cloned()
                .expect("an empty list is still a completed sync");
            assert_eq!(cursor.node, fake.hex());
            assert_eq!(cursor.last_received, 0);

            // With nothing scripted the fake stays silent, so the next fetch blocks in
            // round 1; a second caller is refused, and stopping the node ends the first.
            let blocked = tokio::spawn({
                let runtime = runtime.clone();
                let sink = sink.clone();
                async move { runtime.fetch_propagated(&*sink).await }
            });
            wait_until("the blocked fetch to reach round 1", || {
                fake.script.seen().len() == 2
            })
            .await;
            assert_eq!(
                runtime.fetch_propagated(&*sink).await.unwrap_err(),
                SyncError::AlreadyRunning
            );
            let slot = Arc::new(MeshSlot::default());
            slot.install(runtime.clone()).unwrap();
            assert!(slot.stop().await.unwrap());
            let outcome = timeout(FETCH_DEADLINE, blocked)
                .await
                .expect("stopping the node must end the fetch")
                .unwrap();
            assert_eq!(outcome, Err(SyncError::Cancelled));
            assert_eq!(sink.count(), 0);

            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_fresh_runtime_fetches_from_the_persisted_node_without_hearing_it_announce() {
            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let destination = fake.listener.desc;
            let TestNodeAttempt {
                tmp: _tmp,
                session: _session,
                result,
            } = TestNode::new("fetch-net-persisted-node")
                .rnsd_port(fake.listener.port)
                .prepare(move |paths| persist_propagation_node(&paths.cache_dir, destination))
                .try_start()
                .await;
            let runtime = result.unwrap();
            let selected = runtime.propagation_nodes().select().unwrap();
            assert_eq!(
                selected.destination.address_hash.to_hex_string(),
                fake.hex()
            );

            let sink = CountingSink::default();
            fake.script.reply_with([Value::Array(vec![])]);
            let report = timeout(FETCH_DEADLINE, runtime.fetch_propagated(&sink))
                .await
                .expect("the fetch must finish within FETCH_DEADLINE")
                .unwrap();
            assert_eq!(report.node, fake.hex());
            assert_eq!(report.listed, 0);

            let slot = Arc::new(MeshSlot::default());
            slot.install(runtime.clone()).unwrap();
            assert!(slot.stop().await.unwrap());
            fake.stop().await;
        }

        /// B hears A's announce, then both stop. A's message waits on the node, and B,
        /// restarted with a transport that has never heard A, delivers it on its first
        /// fetch with the key its peer table kept. The body is built from A's identity
        /// key rather than captured off a post, since the fake node serves fetches only.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_restarted_runtime_delivers_a_peer_message_with_the_key_it_persisted() {
            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let a = started_runtime_on("fetch-net-restart-a", fake.listener.port).await;
            let a_core = load_or_mint_identity(&mesh_paths(&a.tmp).identity_path).unwrap();
            let a_identity = transport_identity_of(&a_core);
            let a_destination = a.runtime.destination_hash().await;

            let trusted = TrustList::default().identity(&identity_hex(&a_identity), true);
            let destination = fake.listener.desc;
            let TestNodeAttempt {
                tmp,
                session,
                result,
            } = TestNode::new("fetch-net-restart-b")
                .rnsd_port(fake.listener.port)
                .prepare(move |paths| {
                    trusted.write(&paths.config_dir);
                    persist_propagation_node(&paths.cache_dir, destination);
                })
                .try_start()
                .await;
            let mut b = StartedRuntime {
                runtime: result.unwrap(),
                session,
                relay_handle: tokio::spawn(std::future::ready(())),
                tmp,
            };
            let b_core = load_or_mint_identity(&mesh_paths(&b.tmp).identity_path).unwrap();

            // The fake relays nothing between its clients, so it announces A's destination
            // with A's key itself, as a transport between the two would.
            let a_name = session_destination_name(&a.runtime.instance_id().await);
            let app_data = AnnounceAppData {
                version: 1,
                display_name: Some("Ana".to_string()),
            }
            .encode()
            .unwrap();
            let announced = fake
                .listener
                .transport
                .add_destination(to_transport_private_identity(&a_core), a_name)
                .await;
            let packet = announced
                .lock()
                .await
                .announce(OsRng, Some(&app_data))
                .unwrap();
            fake.listener.transport.send_packet(packet).await;
            let peers = b.runtime.peers();
            wait_until("B to file A with its public key", || {
                peers
                    .snapshot()
                    .iter()
                    .any(|peer| peer.destination_hash == a_destination && peer.public_key.is_some())
            })
            .await;

            let b_slot = Arc::new(MeshSlot::default());
            b_slot.install(b.runtime.clone()).unwrap();
            assert!(b_slot.stop().await.unwrap());
            let a_slot = Arc::new(MeshSlot::default());
            a_slot.install(a.runtime.clone()).unwrap();
            assert!(a_slot.stop().await.unwrap());

            let body = honest_body(
                &a_core,
                &transport_identity_of(&b_core),
                b"while you were away",
            );
            let body_id = transient_id_of(&body);
            fake.script
                .reply_with([ids_value(&[body_id]), bodies(&[body]), Value::Array(vec![])]);
            b.restart_on(fake.listener.port).await;
            assert!(!b.knows_identity_of(&a_destination).await);

            let sink = CountingSink::default();
            let report = timeout(FETCH_DEADLINE, b.runtime.fetch_propagated(&sink))
                .await
                .expect("the fetch must finish within FETCH_DEADLINE")
                .unwrap();

            assert_eq!((report.delivered, report.deferred), (1, 0));
            assert_eq!(sink.only().transient_id, body_id);
            assert_eq!(sink.only().source_identity_hash, identity_hex(&a_identity));
            assert!(
                !b.knows_identity_of(&a_destination).await,
                "the key came from the peer table, not from asking the mesh"
            );

            let slot = Arc::new(MeshSlot::default());
            slot.install(b.runtime.clone()).unwrap();
            assert!(slot.stop().await.unwrap());
            fake.stop().await;
        }

        /// The peer messages in `slot`'s inbox, by id.
        fn inbox_ids(slot: &MeshSlot) -> Vec<String> {
            slot.peer_inbox()
                .drain()
                .0
                .into_iter()
                .map(|envelope| match envelope.payload {
                    EnvelopePayload::Peer(message) => message.message_id,
                    other => panic!("not a peer envelope: {other:?}"),
                })
                .collect()
        }

        /// Two sessions, A and C, of one identity share its mailbox on the node. Peer B's
        /// reply to the question A asked, and its reply in a thread A sent whose question
        /// record is gone, wait there with an ordinary message from B. C syncs first: it
        /// takes the message and leaves both replies, which it neither acknowledges nor
        /// records in the store the sessions share, and its next sync asks for neither
        /// again. A's sync then takes them, the first answering A's open question.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_held_reply_is_left_for_the_session_that_asked_and_answers_it_there() {
            use crate::mesh::Rfc3339;
            use crate::mesh::pending::{
                CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy,
            };

            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let tmp = TempDir::new("fetch-net-two-sessions");
            let b = CorePrivateIdentity::new_from_rand(OsRng);
            let b_id = transport_identity_of(&b);
            TrustList::default()
                .identity(&identity_hex(&b_id), true)
                .write(&mesh_paths(&tmp).config_dir);
            persist_propagation_node(&mesh_paths(&tmp).cache_dir, fake.listener.desc);
            let start = || async {
                let runtime = TestNode::untagged()
                    .rnsd_port(fake.listener.port)
                    .start_in(&tmp, &mut Session::default())
                    .await
                    .unwrap();
                let slot = Arc::new(MeshSlot::default());
                slot.install(runtime.clone()).unwrap();
                (runtime, slot)
            };
            let (a, slot_a) = start().await;
            let (c, slot_c) = start().await;
            assert_ne!(a.current_instance_id(), c.current_instance_id());
            let me = transport_identity_of(
                &load_or_mint_identity(&mesh_paths(&tmp).identity_path).unwrap(),
            );

            // The fake relays nothing between its clients, so it announces B itself.
            let origin = OriginName::of(&session_destination_name("b-session"));
            let b_destination = destination_address(&origin.0, &b_id.address_hash).to_hex_string();
            let app_data = AnnounceAppData {
                version: 1,
                display_name: Some("Bea".to_string()),
            }
            .encode()
            .unwrap();
            let announced = fake
                .listener
                .transport
                .add_destination(
                    to_transport_private_identity(&b),
                    session_destination_name("b-session"),
                )
                .await;
            let packet = announced
                .lock()
                .await
                .announce(OsRng, Some(&app_data))
                .unwrap();
            fake.listener.transport.send_packet(packet).await;
            for runtime in [&a, &c] {
                let peers = runtime.peers();
                wait_until("both sessions to file B with its public key", || {
                    peers.snapshot().iter().any(|peer| {
                        peer.destination_hash == b_destination && peer.public_key.is_some()
                    })
                })
                .await;
            }

            let now = SystemTime::now();
            slot_a
                .correlations()
                .open(PendingRecord {
                    version: PENDING_RECORD_VERSION,
                    id: "q-a".to_string(),
                    peer_destination: b_destination.clone(),
                    peer_identity: identity_hex(&b_id),
                    thread: "t-a".to_string(),
                    question: "what time is it".to_string(),
                    sent_at: Rfc3339::at(now),
                    timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
                    state: PendingState::Open,
                    reply: None,
                    kind: CorrelationKind::Ask,
                    profile: None,
                    sent_by: SentBy::Human,
                })
                .unwrap();
            a.sent_threads().record_sent("t-a").unwrap();
            a.sent_threads().record_sent("t-old").unwrap();

            let sealed = |out: &OutboundPeer| {
                build_signed_message(
                    &b,
                    &lxmf_delivery_hash(&me),
                    &peer_lxmf_message(out, &origin),
                    1_700_000_000.5,
                )
                .unwrap()
                .pack_propagation_transient_with_rng(&to_core_identity(&me), OsRng)
                .unwrap()
                .0
            };
            let answer = OutboundPeer::new(PeerKind::Reply, "noon", None, Some("q-a"), None)
                .unwrap()
                .with_thread(Some("t-a".to_string()))
                .unwrap();
            let late = OutboundPeer::new(PeerKind::Reply, "still noon", None, Some("q-gone"), None)
                .unwrap()
                .with_thread(Some("t-old".to_string()))
                .unwrap();
            let note = OutboundPeer::new(PeerKind::Message, "hello all", None, None, None).unwrap();
            let bodies_held = [sealed(&answer), sealed(&late), sealed(&note)];
            let ids: Vec<TransientId> = bodies_held
                .iter()
                .map(|body| transient_id_of(body))
                .collect();
            let (answer_id, late_id, note_id) = (ids[0], ids[1], ids[2]);
            let fetch = |runtime: &Arc<MeshRuntime>| {
                let runtime = runtime.clone();
                async move {
                    timeout(
                        FETCH_DEADLINE,
                        runtime.fetch_propagated(&CountingSink::default()),
                    )
                    .await
                    .expect("the fetch must finish within FETCH_DEADLINE")
                    .unwrap()
                }
            };
            let store_path = mesh_cache_dir(&tmp.path.join("cache")).join("propagation.json");

            // C syncs first.
            fake.script
                .reply_with([ids_value(&ids), bodies(&bodies_held), Value::Array(vec![])]);
            let report = fetch(&c).await;
            assert_eq!(
                (
                    report.received,
                    report.delivered,
                    report.left_for_session,
                    report.acknowledged
                ),
                (3, 1, 2, 1),
                "{report:?}"
            );
            assert_eq!(
                packed(&fake.script.seen()[2].data),
                expected_ack(&[note_id])
            );
            assert_eq!(inbox_ids(&slot_c), vec![note.id.clone()]);
            assert!(slot_a.correlations().is_open("q-a"));
            let store = FetchStore::load(store_path.clone(), SystemTime::now()).unwrap();
            assert!(store.contains(&note_id));
            for left in [&answer_id, &late_id] {
                assert!(
                    !store.contains(left),
                    "a left reply is never in the shared store"
                );
            }

            // C again: neither reply is asked for, and neither is a have.
            fake.script
                .reply_with([ids_value(&[answer_id, late_id]), Value::Array(vec![])]);
            let report = fetch(&c).await;
            assert_eq!(
                (report.wanted, report.left_for_session),
                (0, 2),
                "{report:?}"
            );
            assert_eq!(packed(&fake.script.seen()[4].data), expected_get(&[], &[]));

            // A takes both; the first answers A's question.
            fake.script.reply_with([
                ids_value(&[answer_id, late_id, note_id]),
                bodies(&bodies_held[..2]),
                Value::Array(vec![]),
            ]);
            let report = fetch(&a).await;
            assert_eq!(
                (
                    report.wanted,
                    report.delivered,
                    report.left_for_session,
                    report.acknowledged
                ),
                (2, 2, 0, 2),
                "{report:?}"
            );
            let seen = fake.script.seen();
            assert_eq!(
                packed(&seen[6].data),
                expected_get(&[answer_id, late_id], &[note_id]),
                "A purges what C took and asks for what C left"
            );
            assert_eq!(packed(&seen[7].data), expected_ack(&[answer_id, late_id]));
            assert!(!slot_a.correlations().is_open("q-a"));
            assert_eq!(
                slot_a
                    .correlations()
                    .take_answer("q-a")
                    .map(|reply| reply.message_id),
                Some(answer.id.clone())
            );
            let in_a = inbox_ids(&slot_a);
            assert!(in_a.contains(&late.id), "{in_a:?}");
            assert!(!in_a.contains(&note.id), "{in_a:?}");
            assert!(inbox_ids(&slot_c).is_empty());

            assert!(slot_a.stop().await.unwrap());
            assert!(slot_c.stop().await.unwrap());
            fake.stop().await;
        }

        /// Two sessions, A and C, of one identity share its mailbox on the node. A sent
        /// worker B a task; B's progress notice on it and B's failed reply closing it wait
        /// there with an ordinary message from B. C syncs first and takes only the message.
        /// A's sync then takes both, the reply closing A's task with B's failure.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_held_task_reply_and_progress_notice_are_left_for_the_session_that_sent_the_task()
        {
            use crate::mesh::Rfc3339;
            use crate::mesh::message::Disposition;
            use crate::mesh::pending::{
                CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState,
            };
            use crate::mesh::work::fields::{FailureReason, ProgressFields};

            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let tmp = TempDir::new("fetch-net-two-sessions-task");
            let b = CorePrivateIdentity::new_from_rand(OsRng);
            let b_id = transport_identity_of(&b);
            TrustList::default()
                .identity(&identity_hex(&b_id), true)
                .write(&mesh_paths(&tmp).config_dir);
            persist_propagation_node(&mesh_paths(&tmp).cache_dir, fake.listener.desc);
            let start = || async {
                let runtime = TestNode::untagged()
                    .rnsd_port(fake.listener.port)
                    .start_in(&tmp, &mut Session::default())
                    .await
                    .unwrap();
                let slot = Arc::new(MeshSlot::default());
                slot.install(runtime.clone()).unwrap();
                (runtime, slot)
            };
            let (a, slot_a) = start().await;
            let (c, slot_c) = start().await;
            assert_ne!(a.current_instance_id(), c.current_instance_id());
            let me = transport_identity_of(
                &load_or_mint_identity(&mesh_paths(&tmp).identity_path).unwrap(),
            );

            // The fake relays nothing between its clients, so it announces B itself.
            let origin = OriginName::of(&session_destination_name("b-session"));
            let b_destination = destination_address(&origin.0, &b_id.address_hash).to_hex_string();
            let app_data = AnnounceAppData {
                version: 1,
                display_name: Some("Bea".to_string()),
            }
            .encode()
            .unwrap();
            let announced = fake
                .listener
                .transport
                .add_destination(
                    to_transport_private_identity(&b),
                    session_destination_name("b-session"),
                )
                .await;
            let packet = announced
                .lock()
                .await
                .announce(OsRng, Some(&app_data))
                .unwrap();
            fake.listener.transport.send_packet(packet).await;
            for runtime in [&a, &c] {
                let peers = runtime.peers();
                wait_until("both sessions to file B with its public key", || {
                    peers.snapshot().iter().any(|peer| {
                        peer.destination_hash == b_destination && peer.public_key.is_some()
                    })
                })
                .await;
            }

            let now = SystemTime::now();
            slot_a
                .correlations()
                .open(PendingRecord {
                    version: PENDING_RECORD_VERSION,
                    id: "task-a".to_string(),
                    peer_destination: b_destination.clone(),
                    peer_identity: identity_hex(&b_id),
                    thread: "t-task-a".to_string(),
                    question: "summarise the logs".to_string(),
                    sent_at: Rfc3339::at(now),
                    timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
                    state: PendingState::Accepted,
                    reply: None,
                    kind: CorrelationKind::Task,
                    profile: None,
                    sent_by: crate::mesh::pending::SentBy::Human,
                })
                .unwrap();

            let sealed = |out: &OutboundPeer| {
                build_signed_message(
                    &b,
                    &lxmf_delivery_hash(&me),
                    &peer_lxmf_message(out, &origin),
                    1_700_000_000.5,
                )
                .unwrap()
                .pack_propagation_transient_with_rng(&to_core_identity(&me), OsRng)
                .unwrap()
                .0
            };
            let progress = OutboundPeer::new(
                PeerKind::Message,
                "started",
                None,
                Some("task-a"),
                Some(ProgressFields::default().to_fields()),
            )
            .unwrap()
            .with_thread(Some("t-task-a".to_string()))
            .unwrap();
            let failed = OutboundPeer::new(
                PeerKind::Reply,
                "ran out of time",
                None,
                Some("task-a"),
                Some(FailureReason::RunTimeout.to_fields()),
            )
            .unwrap()
            .with_thread(Some("t-task-a".to_string()))
            .unwrap()
            .with_disposition(Disposition::Failed, None);
            let note = OutboundPeer::new(PeerKind::Message, "hello all", None, None, None).unwrap();
            let bodies_held = [sealed(&progress), sealed(&failed), sealed(&note)];
            let ids: Vec<TransientId> = bodies_held
                .iter()
                .map(|body| transient_id_of(body))
                .collect();
            let (progress_id, failed_id, note_id) = (ids[0], ids[1], ids[2]);
            let fetch = |runtime: &Arc<MeshRuntime>| {
                let runtime = runtime.clone();
                async move {
                    timeout(
                        FETCH_DEADLINE,
                        runtime.fetch_propagated(&CountingSink::default()),
                    )
                    .await
                    .expect("the fetch must finish within FETCH_DEADLINE")
                    .unwrap()
                }
            };

            fake.script
                .reply_with([ids_value(&ids), bodies(&bodies_held), Value::Array(vec![])]);
            let report = fetch(&c).await;
            assert_eq!(
                (
                    report.received,
                    report.delivered,
                    report.left_for_session,
                    report.acknowledged
                ),
                (3, 1, 2, 1),
                "{report:?}"
            );
            assert_eq!(
                packed(&fake.script.seen()[2].data),
                expected_ack(&[note_id])
            );
            assert_eq!(inbox_ids(&slot_c), vec![note.id.clone()]);
            assert!(slot_a.correlations().is_open("task-a"));

            fake.script.reply_with([
                ids_value(&[progress_id, failed_id, note_id]),
                bodies(&bodies_held[..2]),
                Value::Array(vec![]),
            ]);
            let report = fetch(&a).await;
            assert_eq!(
                (
                    report.wanted,
                    report.delivered,
                    report.left_for_session,
                    report.acknowledged
                ),
                (2, 2, 0, 2),
                "{report:?}"
            );
            assert_eq!(
                packed(&fake.script.seen()[5].data),
                expected_ack(&[progress_id, failed_id])
            );
            assert!(!slot_a.correlations().is_open("task-a"));
            let result = slot_a.correlations().take_answer("task-a").unwrap();
            assert_eq!(
                (result.disposition(), result.message_id),
                (Disposition::Failed, failed.id.clone())
            );
            assert!(inbox_ids(&slot_c).is_empty());

            assert!(slot_a.stop().await.unwrap());
            assert!(slot_c.stop().await.unwrap());
            fake.stop().await;
        }
    }
}
