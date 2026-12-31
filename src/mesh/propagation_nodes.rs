//! The LXMF propagation nodes this node has heard announce, and which of them a fetch
//! should ask. Mirrored to `<cache_dir>/mesh/propagation-nodes.json` so a sync right
//! after a restart finds the node it used before, rather than waiting out the node's
//! announce interval. Each record keeps the node's public key, and its destination is
//! rebuilt from that key on load, so a record whose key does not derive its stored hash is
//! dropped rather than trusted.

use crate::mesh::peers::PeerChange;
use crate::mesh::propagation::{
    MAX_ACCEPTED_STAMP_COST, PropagationNode, PropagationNodeError, propagation_node_destination,
};
use crate::mesh::request::{redact_hashes, short};
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::write_atomically;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rns_transport::destination::DestinationDesc;
use rns_transport::hash::AddressHash;
use rns_transport::identity::Identity;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Upper bound on remembered propagation nodes; the least recently heard is evicted first.
/// A mesh runs a handful of nodes, not hundreds: every one stores every message for every
/// recipient it serves, so operators deploy few of them, and a fetch only ever asks one.
pub(crate) const PROPAGATION_NODE_TABLE_MAX_ENTRIES: usize = 32;

/// A node not heard announcing for this long is never picked, and is dropped when the table
/// loads. lxmd announces a propagation node every `announce_interval` minutes, 360 in the
/// config it writes by default, so this is four of those: a node that missed three announces
/// in a row reads as gone, and a dead nearby node stops costing every sync a path wait.
pub(crate) const PROPAGATION_NODE_TTL: Duration = Duration::from_secs(4 * 360 * 60);

pub(crate) const PROPAGATION_NODE_TABLE_VERSION: u64 = 1;

const PROPAGATION_NODE_TABLE_STORE: Store = Store {
    store: "mailbox server table",
    record: "mailbox server table",
    version: PROPAGATION_NODE_TABLE_VERSION,
    remedy: Remedy::Cache,
};

pub(crate) const PROPAGATION_NODE_TABLE_FILE: &str = "propagation-nodes.json";
/// The shortest gap between two rounds of path requests for the configured propagation
/// nodes, and how often a round runs while one is not filed: six path-request waits, so a
/// listed node that never answers costs one request per 30 s, not one per post.
pub(crate) const CONFIGURED_NODE_ASK_GAP: Duration =
    Duration::from_secs(crate::mesh::announce::PATH_REQUEST_TIMEOUT.as_secs() * 6);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PropagationNodeFile {
    pub version: u64,
    pub nodes: Vec<StoredNode>,
}

/// One remembered node. A field may be added inside a version only with a default, so an
/// older file still loads. A field this build does not know makes the file unreadable, so
/// it is set aside as corrupt; only a file of another version is refused and left in place.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredNode {
    pub destination_hash: String,
    /// Lower hex as `Identity::to_hex_string` writes it.
    pub public_key: String,
    pub hops: u8,
    pub last_heard: SystemTime,
    pub stamp_cost: u32,
    pub per_transfer_limit_kb: u64,
    pub propagation_enabled: bool,
}

impl StoredNode {
    fn of(record: &PropagationNodeRecord) -> Self {
        Self {
            destination_hash: record.node.destination.address_hash.to_hex_string(),
            public_key: record.node.destination.identity.to_hex_string(),
            hops: record.hops,
            last_heard: record.last_seen,
            stamp_cost: record.node.stamp_cost,
            per_transfer_limit_kb: record.node.per_transfer_limit_kb,
            propagation_enabled: record.node.propagation_enabled,
        }
    }

    /// The record with its destination rebuilt from the key; `None` when the key is not
    /// one or does not derive the stored hash.
    fn into_record(self) -> Option<PropagationNodeRecord> {
        let Ok(identity) = Identity::new_from_hex_string(&self.public_key) else {
            debug!(
                "Dropped stored propagation node {}: its public key is not a key",
                short(&self.destination_hash)
            );
            return None;
        };
        let destination = propagation_node_destination(identity);
        if destination.address_hash.to_hex_string() != self.destination_hash {
            debug!(
                "Dropped stored propagation node {}: its public key derives {}",
                short(&self.destination_hash),
                short(&destination.address_hash.to_hex_string())
            );
            return None;
        }
        Some(PropagationNodeRecord {
            node: PropagationNode {
                destination,
                stamp_cost: self.stamp_cost,
                per_transfer_limit_kb: self.per_transfer_limit_kb,
                propagation_enabled: self.propagation_enabled,
            },
            hops: self.hops,
            last_seen: self.last_heard,
        })
    }
}

enum NodeFileParse {
    Version(u64),
    Corrupt(String),
}

#[derive(Clone)]
pub(crate) struct PropagationNodeRecord {
    pub node: PropagationNode,
    pub hops: u8,
    pub last_seen: SystemTime,
}

impl PropagationNodeRecord {
    /// Not heard announcing for `PROPAGATION_NODE_TTL` at `now`, so never picked.
    pub(crate) fn is_expired(&self, now: SystemTime) -> bool {
        // A `last_seen` in the future (clock stepped back) reads as just heard, not as expired.
        now.duration_since(self.last_seen).unwrap_or_default() >= PROPAGATION_NODE_TTL
    }
}

/// When a save is attempted, which decides what a failed one costs.
#[derive(Clone, Copy)]
pub(crate) enum PersistTrigger {
    Timer,
    Stop,
}

/// Returned by both pickers, `select` and `select_for_posting`. The sentence is worded for
/// the fetch path, so posting callers map it to their own error rather than showing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeSelectionError {
    NoPropagationNode,
}

impl fmt::Display for NodeSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPropagationNode => write!(
                f,
                "No mailbox server has been seen on the mesh yet, so there is nothing to fetch from. Wait until one is seen, or check that the mesh service on this machine reaches one"
            ),
        }
    }
}

impl std::error::Error for NodeSelectionError {}

/// Keyed by destination hash and mirrored to `path` as JSON. Writes and `load` take the time
/// so ordering is testable without a clock; the pickers read the clock, so no caller can
/// pick a node that has aged out.
pub(crate) struct PropagationNodeTable {
    path: PathBuf,
    /// Nodes list and save in key order; the derived byte order of a hash is the order of
    /// its lower-case hex, the `destination_hash` the file holds.
    inner: Mutex<BTreeMap<AddressHash, PropagationNodeRecord>>,
    /// Set by every change since the last write, so a burst of announces costs one write.
    dirty: AtomicBool,
    /// The owner's configured nodes, in config order (`pin`).
    pinned: Mutex<Vec<AddressHash>>,
    /// Which pinned node the next fetch asks, modulo how many are filed.
    fetch_turn: AtomicUsize,
    /// Runs as each write of a changed table begins.
    #[cfg(test)]
    persist_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl PropagationNodeTable {
    /// An empty table with nowhere it is ever written.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::empty(PathBuf::new())
    }

    fn empty(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(BTreeMap::new()),
            dirty: AtomicBool::new(false),
            pinned: Mutex::new(Vec::new()),
            fetch_turn: AtomicUsize::new(0),
            #[cfg(test)]
            persist_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_persist_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.persist_hook.lock() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn load(path: PathBuf, now: SystemTime) -> Result<Self> {
        Self::load_pinned(path, now, &[])
    }

    /// Loads the table at `path`, dropping nodes not heard for `PROPAGATION_NODE_TTL` at
    /// `now` and keeping, of the rest, every node in `pinned` and the
    /// `PROPAGATION_NODE_TABLE_MAX_ENTRIES` most recently heard others besides; the table
    /// is marked with `pinned` as `pin` does. A missing file is an empty table. A file
    /// whose version is readable but not `PROPAGATION_NODE_TABLE_VERSION` is refused and
    /// left in place, since the
    /// remedy depends on which Coyote wrote it; one that cannot be read or parsed is moved
    /// aside to `<path>.corrupt` with a warning and the table starts empty, since nodes
    /// announce again and must never keep the mesh from starting.
    pub(crate) fn load_pinned(
        path: PathBuf,
        now: SystemTime,
        pinned: &[AddressHash],
    ) -> Result<Self> {
        let stored = match fs::read(&path) {
            Ok(bytes) => match parse_node_file(&bytes) {
                Ok(stored) => stored,
                Err(NodeFileParse::Version(found)) => {
                    bail!(PROPAGATION_NODE_TABLE_STORE.version_refusal(&path, None, found))
                }
                Err(NodeFileParse::Corrupt(what)) => set_aside_corrupt(&path, what),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => set_aside_corrupt(&path, format!("could not be read: {err}")),
        };
        let mut records: Vec<PropagationNodeRecord> = stored
            .into_iter()
            .filter_map(StoredNode::into_record)
            .filter(|record| {
                let expired = record.is_expired(now);
                if expired {
                    debug!(
                        "Dropped stored propagation node {}: not heard announcing for {} hours",
                        short(&record.node.destination.address_hash.to_hex_string()),
                        PROPAGATION_NODE_TTL.as_secs() / 3600
                    );
                }
                !expired
            })
            .collect();
        records.sort_by_key(|record| Reverse(record.last_seen));
        let is_pinned =
            |record: &PropagationNodeRecord| pinned.contains(&record.node.destination.address_hash);
        let (kept, rest): (Vec<_>, Vec<_>) =
            records.into_iter().partition(|record| is_pinned(record));
        let records = kept
            .into_iter()
            .chain(rest.into_iter().take(PROPAGATION_NODE_TABLE_MAX_ENTRIES));
        let table = Self::empty(path);
        table.pin(pinned);
        table
            .inner
            .lock()
            .extend(records.map(|record| (record.node.destination.address_hash, record)));
        Ok(table)
    }

    /// Writes the table only if it changed since the last write; the flag is cleared before
    /// the snapshot is taken so a change mid-write is not lost, and restored on failure.
    pub(crate) fn persist_if_dirty(&self) -> Result<()> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(hook) = &*self.persist_hook.lock() {
            hook();
        }
        self.persist()
            .inspect_err(|_| self.dirty.store(true, Ordering::Release))
    }

    /// `persist_if_dirty`, warning instead of failing: the table is cache, so a failed
    /// save costs only the nodes heard since the last one, and the timer retries it because
    /// the dirty flag stays set.
    pub(crate) fn persist_if_dirty_or_warn(&self, trigger: PersistTrigger) {
        let Err(err) = self.persist_if_dirty() else {
            return;
        };
        let cost = match trigger {
            PersistTrigger::Timer => {
                "The next periodic save tries again; until one succeeds, a restart forgets the mailbox servers seen since the last save"
            }
            PersistTrigger::Stop => {
                "The next start will not know the mailbox servers seen since the last save until they are seen again"
            }
        };
        warn!(
            "Could not save the mesh mailbox server table to '{}': {}. {cost}. Check that '{}' is writable and has space.",
            self.path.display(),
            redact_hashes(&format!("{err:#}")),
            self.path.parent().unwrap_or(self.path.as_path()).display()
        );
    }

    fn persist(&self) -> Result<()> {
        let file = PropagationNodeFile {
            version: PROPAGATION_NODE_TABLE_VERSION,
            nodes: self.snapshot().iter().map(StoredNode::of).collect(),
        };
        let json = serde_json::to_vec_pretty(&file)
            .context("Failed to serialize the mesh mailbox server table")?;
        write_atomically(&self.path, &json)
    }

    /// Files one received announce when it is a propagation node's. Returns `false` for
    /// every announce that is not an `lxmf.propagation` one, so the caller can go on to
    /// read it as something else; a propagation announce that does not parse is dropped
    /// with a debug line and still counts as handled.
    /// A path response (an announce answering this node's path request, or a shared
    /// instance replaying what it knows) says where a node is, not that it is there: for a
    /// node already in the table it refreshes the record and the hops but not `last_seen`,
    /// so a node heard only that way ages out after `PROPAGATION_NODE_TTL` like one gone
    /// quiet. An unknown node files as heard.
    pub(crate) fn observe_announce(
        &self,
        destination: &DestinationDesc,
        app_data: &[u8],
        hops: u8,
        is_path_response: bool,
        now: SystemTime,
    ) -> bool {
        let destination_hex = destination.address_hash.to_hex_string();
        match PropagationNode::from_announce(destination, app_data) {
            Ok(node) => {
                let change = if is_path_response {
                    self.refresh_route(node, hops, now)
                } else {
                    self.observe(node, hops, now)
                };
                debug!(
                    "{} propagation node {} ({hops} hops)",
                    match change {
                        PeerChange::Added => "Added",
                        PeerChange::Refreshed => "Refreshed",
                    },
                    short(&destination_hex)
                );
                true
            }
            Err(PropagationNodeError::NotAPropagationNode) => false,
            Err(err) => {
                debug!(
                    "Ignored propagation node announce from {} ({hops} hops): {}",
                    short(&destination_hex),
                    redact_hashes(&err.to_string())
                );
                true
            }
        }
    }

    /// Files the announce that answered this node's own path request for a configured
    /// propagation node, by the path-response rules: a relay may answer from a copy it
    /// stored, so a node not on file is filed as first heard at `now` and ages out as
    /// any other, and one on file only has its route refreshed, its `last_seen` kept, so
    /// an aged-out record is never revived by it. Whether the node is filed and current
    /// afterwards; why it was not filed otherwise.
    pub(crate) fn file_configured(
        &self,
        destination: &DestinationDesc,
        app_data: &[u8],
        hops: u8,
        now: SystemTime,
    ) -> Result<bool, PropagationNodeError> {
        let node = PropagationNode::from_announce(destination, app_data)?;
        let hash = node.destination.address_hash;
        self.refresh_route(node, hops, now);
        Ok(self.holds(&hash, now))
    }

    /// Files a path response: a known node keeps its `last_seen`, anything else is
    /// observed as a first sighting.
    fn refresh_route(&self, node: PropagationNode, hops: u8, now: SystemTime) -> PeerChange {
        let key = node.destination.address_hash;
        {
            let mut nodes = self.inner.lock();
            if let Some(record) = nodes.get_mut(&key) {
                record.node = node;
                record.hops = hops;
                self.dirty.store(true, Ordering::Release);
                return PeerChange::Refreshed;
            }
        }
        self.observe(node, hops, now)
    }

    pub(crate) fn observe(&self, node: PropagationNode, hops: u8, now: SystemTime) -> PeerChange {
        let key = node.destination.address_hash;
        let pinned = self.pinned.lock().clone();
        let mut nodes = self.inner.lock();
        let change = if nodes.contains_key(&key) {
            PeerChange::Refreshed
        } else {
            PeerChange::Added
        };
        nodes.insert(
            key,
            PropagationNodeRecord {
                node,
                hops,
                last_seen: now,
            },
        );
        // The cap counts the nodes heard, not the owner's pinned ones: those are never
        // evicted and never take a heard node's place.
        let mut heard: Vec<(SystemTime, AddressHash)> = nodes
            .iter()
            .filter(|(key, _)| !pinned.contains(*key))
            .map(|(key, record)| (record.last_seen, *key))
            .collect();
        let excess = heard
            .len()
            .saturating_sub(PROPAGATION_NODE_TABLE_MAX_ENTRIES);
        heard.sort();
        for (_, oldest) in heard.into_iter().take(excess) {
            nodes.remove(&oldest);
            debug!(
                "Evicted propagation node {}",
                short(&oldest.to_hex_string())
            );
        }
        self.dirty.store(true, Ordering::Release);
        change
    }

    /// Marks `hashes` as the owner's pinned nodes: never evicted, and while
    /// one is filed the only nodes posted to and fetched from.
    pub(crate) fn pin(&self, hashes: &[AddressHash]) {
        *self.pinned.lock() = hashes.to_vec();
    }

    /// The pinned nodes on file and not aged out at `now`, in the order the owner lists
    /// them.
    fn filed_pinned(&self, now: SystemTime) -> Vec<PropagationNodeRecord> {
        let pinned = self.pinned.lock().clone();
        let nodes = self.inner.lock();
        pinned
            .iter()
            .filter_map(|hash| nodes.get(hash))
            .filter(|record| !record.is_expired(now))
            .cloned()
            .collect()
    }

    /// How many nodes a full round of fetches asks: every pinned node on file, else one.
    pub(crate) fn fetch_rotation(&self) -> usize {
        self.filed_pinned(SystemTime::now()).len().max(1)
    }

    /// The pinned nodes on file and current, in the order the owner lists them.
    pub(crate) fn pinned_nodes(&self) -> Vec<PropagationNode> {
        self.filed_pinned(SystemTime::now())
            .into_iter()
            .map(|record| record.node)
            .collect()
    }

    pub(crate) fn advance_fetch_turn(&self) {
        self.fetch_turn.fetch_add(1, Ordering::AcqRel);
    }

    /// The node a fetch should ask. While any pinned node is filed, the pinned node whose
    /// turn it is, so fetches rotate over every one of them (`advance_fetch_turn` moves the
    /// turn on); another filed node is never asked then. Otherwise the nearest by hops,
    /// the most recently heard breaking a tie, among nodes heard within
    /// `PROPAGATION_NODE_TTL`. Neither the enabled flag nor the announced cost is
    /// consulted: slot `[2]` is `propagation_node and not from_static_only`
    /// (`LXMRouter.py:389`), which gates posting only, since `message_get_request` never
    /// reads it (`LXMRouter.py:1704-1706`), and a fetch mines no stamp. Both stay on the
    /// record for the posting picker.
    pub(crate) fn select(&self) -> Result<PropagationNode, NodeSelectionError> {
        let now = SystemTime::now();
        let pinned = self.filed_pinned(now);
        if !pinned.is_empty() {
            let turn = self.fetch_turn.load(Ordering::Acquire) % pinned.len();
            return Ok(pinned[turn].node.clone());
        }
        self.inner
            .lock()
            .values()
            .filter(|record| !record.is_expired(now))
            .min_by_key(|record| (record.hops, Reverse(record.last_seen)))
            .map(|record| record.node.clone())
            .ok_or(NodeSelectionError::NoPropagationNode)
    }

    /// The node a post should go to: nearest by hops and most recently heard, as `select`,
    /// but only among nodes that take posted messages at a cost this node will mine.
    /// `propagate` refuses a node over the ceiling anyway; choosing around it means a
    /// dear node nearby does not hide an affordable one further off. While any pinned
    /// node is filed only pinned nodes are considered, so held mail never goes to a
    /// stranger's node that the owner's other machines do not fetch from.
    pub(crate) fn select_for_posting(&self) -> Result<PropagationNode, NodeSelectionError> {
        let now = SystemTime::now();
        let pinned = self.filed_pinned(now);
        let candidates = if pinned.is_empty() {
            self.inner.lock().values().cloned().collect()
        } else {
            pinned
        };
        candidates
            .iter()
            .filter(|record| {
                !record.is_expired(now)
                    && record.node.propagation_enabled
                    && record.node.stamp_cost <= MAX_ACCEPTED_STAMP_COST
            })
            .min_by_key(|record| (record.hops, Reverse(record.last_seen)))
            .map(|record| record.node.clone())
            .ok_or(NodeSelectionError::NoPropagationNode)
    }

    pub(crate) fn snapshot(&self) -> Vec<PropagationNodeRecord> {
        self.inner.lock().values().cloned().collect()
    }

    /// Whether the node at `destination` is on file and not aged out at `now`.
    pub(crate) fn holds(&self, destination: &AddressHash, now: SystemTime) -> bool {
        self.inner
            .lock()
            .get(destination)
            .is_some_and(|record| !record.is_expired(now))
    }

    /// Every node on file and not aged out at `now`, read under one lock.
    pub(crate) fn current(&self, now: SystemTime) -> Vec<AddressHash> {
        self.inner
            .lock()
            .iter()
            .filter(|(_, record)| !record.is_expired(now))
            .map(|(hash, _)| *hash)
            .collect()
    }
}

/// What a propagation node is picked for: posting takes only one that takes posts at a
/// cost this node will mine, fetching any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodePurpose {
    Posting,
    Fetching,
}

/// The propagation nodes the owner lists in `mesh.propagation_nodes`, which the node asks
/// the mesh for by path request whenever the table does not hold them.
#[derive(Default)]
pub(crate) struct ConfiguredPropagationNodes {
    hashes: Vec<AddressHash>,
    /// Set while a round of path requests is out, so a post or a sync that finds the
    /// table empty meanwhile does not send a second one.
    resolving: AtomicBool,
    /// When the latest round began, so a sync retrying every few seconds with no node
    /// filed asks at most once per `CONFIGURED_NODE_ASK_GAP`.
    last_round: Mutex<Option<Instant>>,
    /// The hashes already logged as unresolved in this run.
    told: Mutex<HashSet<String>>,
}

/// One round of path requests for the configured nodes; the next may start once it is
/// dropped.
pub(crate) struct ResolvingRound<'a>(&'a AtomicBool);

impl Drop for ResolvingRound<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ConfiguredPropagationNodes {
    /// `hashes` as `MeshConfig::propagation_node_addresses` reads them.
    pub(crate) fn new(hashes: Vec<AddressHash>) -> Self {
        Self {
            hashes,
            ..Self::default()
        }
    }

    pub(crate) fn hashes(&self) -> &[AddressHash] {
        &self.hashes
    }

    /// The configured hashes `table` does not hold at `now`.
    pub(crate) fn missing(
        &self,
        table: &PropagationNodeTable,
        now: SystemTime,
    ) -> Vec<AddressHash> {
        self.missing_from(&table.current(now))
    }

    /// The configured hashes not among `current`, as `PropagationNodeTable::current` reads.
    pub(crate) fn missing_from(&self, current: &[AddressHash]) -> Vec<AddressHash> {
        self.hashes
            .iter()
            .filter(|hash| !current.contains(hash))
            .copied()
            .collect()
    }

    /// The round of path requests beginning at `now`, `None` while another is out or
    /// when one began within `CONFIGURED_NODE_ASK_GAP`.
    pub(crate) fn begin_round(&self, now: Instant) -> Option<ResolvingRound<'_>> {
        let mut last_round = self.last_round.lock();
        if last_round
            .is_some_and(|last| now.saturating_duration_since(last) < CONFIGURED_NODE_ASK_GAP)
            || self.resolving.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        *last_round = Some(now);
        Some(ResolvingRound(&self.resolving))
    }

    /// How long from `now` until a round may begin, as far as the gap goes: `None` when
    /// none has begun, zero once the gap since the latest one has passed.
    pub(crate) fn until_next_round(&self, now: Instant) -> Option<Duration> {
        self.last_round
            .lock()
            .map(|last| (last + CONFIGURED_NODE_ASK_GAP).saturating_duration_since(now))
    }

    /// Whether a round of path requests is out now.
    #[cfg(all(test, unix))]
    pub(crate) fn is_resolving(&self) -> bool {
        self.resolving.load(Ordering::Acquire)
    }

    /// Forgets when the latest round began, as `CONFIGURED_NODE_ASK_GAP` passing does.
    #[cfg(all(test, unix))]
    pub(crate) fn forget_last_round(&self) {
        *self.last_round.lock() = None;
    }

    /// Whether `hash` is unresolved for the first time in this run, so it is logged once.
    pub(crate) fn first_telling(&self, hash: &str) -> bool {
        self.told.lock().insert(hash.to_string())
    }
}

/// `Version` for a table the caller refuses; `Corrupt` for one it sets aside.
fn parse_node_file(bytes: &[u8]) -> Result<Vec<StoredNode>, NodeFileParse> {
    let file: PropagationNodeFile = PROPAGATION_NODE_TABLE_STORE
        .decode_versioned(bytes, Format::Json)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                NodeFileParse::Corrupt(PROPAGATION_NODE_TABLE_STORE.unversioned_cause_with(&err))
            }
            Undecoded::Version(found) => NodeFileParse::Version(found),
            Undecoded::Malformed(err) => {
                NodeFileParse::Corrupt(PROPAGATION_NODE_TABLE_STORE.not_this_version(&err))
            }
        })?;
    Ok(file.nodes)
}

/// Renames a table that cannot be used to `<path>.corrupt` (replacing any earlier one),
/// warns with the outcome and returns the empty list the node starts with. A failed rename
/// is only warned about; the file is cache and nothing downstream depends on the move.
fn set_aside_corrupt(path: &Path, what_happened: String) -> Vec<StoredNode> {
    let aside = path.with_extension("json.corrupt");
    match fs::rename(path, &aside) {
        Ok(()) => warn!(
            "Mesh mailbox server table '{}' {}, so it was moved to '{}' and the mesh starts with no mailbox servers; they re-appear as they are seen. Nothing needs doing; keep '{}' for a bug report or delete it.",
            path.display(),
            redact_hashes(&what_happened),
            aside.display(),
            aside.display()
        ),
        Err(err) => warn!(
            "Mesh mailbox server table '{}' {}, and moving it to '{}' failed: {}. The mesh starts with no mailbox servers and the next save overwrites the file. Move '{}' aside by hand to keep it for a bug report, or remove it.",
            path.display(),
            redact_hashes(&what_happened),
            aside.display(),
            redact_hashes(&err.to_string()),
            path.display()
        ),
    }
    Vec::new()
}

#[cfg(test)]
mod persisted_table_tests {
    use super::super::test_support::{TempDir, hex, node, t_recent, warning_naming};
    use super::tests::seeded_node;
    use super::*;
    use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};

    fn path_in(tmp: &TempDir) -> PathBuf {
        tmp.path.join("mesh").join(PROPAGATION_NODE_TABLE_FILE)
    }

    fn load_now(tmp: &TempDir) -> Result<PropagationNodeTable> {
        PropagationNodeTable::load(path_in(tmp), SystemTime::now())
    }

    #[test]
    fn a_heard_node_round_trips_and_is_selected_after_a_reload() {
        let tmp = TempDir::new("pn-table-round-trip");
        let table = load_now(&tmp).unwrap();
        let near = node(true);
        let mut far = node(false);
        far.stamp_cost = 3;
        table.observe(near.clone(), 1, t_recent(100));
        table.observe(far.clone(), 4, t_recent(200));
        table.persist_if_dirty().unwrap();

        let reloaded = load_now(&tmp).unwrap();

        assert_eq!(hex(&reloaded.select().unwrap()), hex(&near));
        let far_record = reloaded
            .snapshot()
            .into_iter()
            .find(|record| hex(&record.node) == hex(&far))
            .unwrap();
        assert_eq!(
            (far_record.hops, far_record.last_seen),
            (4, t_recent(200)),
            "hops and when it was last heard survive"
        );
        assert_eq!(far_record.node.stamp_cost, 3);
        assert_eq!(far_record.node.per_transfer_limit_kb, 256);
        assert!(!far_record.node.propagation_enabled);
        assert_eq!(
            far_record.node.destination.identity.to_hex_string(),
            far.destination.identity.to_hex_string()
        );
    }

    #[test]
    fn a_node_loaded_from_disk_is_picked_for_fetch_and_post_as_the_heard_one_is() {
        let tmp = TempDir::new("pn-table-loaded-picks");
        let heard = load_now(&tmp).unwrap();
        let near = node(false);
        let far = node(true);
        heard.observe(near.clone(), 1, t_recent(100));
        heard.observe(far.clone(), 3, t_recent(200));
        heard.persist_if_dirty().unwrap();

        let loaded = load_now(&tmp).unwrap();

        let now = SystemTime::now();
        for (label, table) in [("heard", &heard), ("loaded", &loaded)] {
            assert_eq!(hex(&table.select().unwrap()), hex(&near), "{label}");
            assert_eq!(
                hex(&table.select_for_posting().unwrap()),
                hex(&far),
                "{label}"
            );
            assert!(table.holds(&far.destination.address_hash, now), "{label}");
            assert!(
                !table.holds(&node(true).destination.address_hash, now),
                "{label}"
            );
            assert!(
                !table.holds(
                    &far.destination.address_hash,
                    t_recent(200) + PROPAGATION_NODE_TTL
                ),
                "{label}"
            );
        }
    }

    #[test]
    fn a_clean_table_is_not_written_and_a_missing_file_creates_nothing() {
        let tmp = TempDir::new("pn-table-dirty");
        let table = load_now(&tmp).unwrap();
        assert!(table.snapshot().is_empty());
        table.persist_if_dirty().unwrap();
        assert!(!tmp.path.join("mesh").exists());

        table.observe(node(true), 1, t_recent(1));
        table.persist_if_dirty().unwrap();
        assert!(path_in(&tmp).exists());
        fs::remove_file(path_in(&tmp)).unwrap();
        table.persist_if_dirty().unwrap();
        assert!(
            !path_in(&tmp).exists(),
            "a clean table is not written again"
        );
    }

    #[test]
    fn a_loaded_table_saves_the_same_bytes() {
        let tmp = TempDir::new("pn-table-same-bytes");
        let heard = load_now(&tmp).unwrap();
        for (seed, hops, secs) in [(2, 1, 10), (4, 4, 20), (1, 2, 30), (7, 3, 40)] {
            heard.observe(seeded_node(seed), hops, t_recent(secs));
        }
        heard.persist_if_dirty().unwrap();
        let first = fs::read(path_in(&tmp)).unwrap();

        load_now(&tmp).unwrap().persist().unwrap();

        let resaved = fs::read(path_in(&tmp)).unwrap();
        assert_eq!(
            String::from_utf8(resaved.clone()).unwrap(),
            String::from_utf8(first).unwrap()
        );
        let saved: serde_json::Value = serde_json::from_slice(&resaved).unwrap();
        let hashes: Vec<&str> = saved["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stored| stored["destination_hash"].as_str().unwrap())
            .collect();
        assert_eq!(
            hashes,
            [
                "0099b20613cbe95acbc8c4897f0044af",
                "5f5e26aec2dcfd85b9a9998c22881e14",
                "ae9e71eb4e592bc5a9ea6ad40a293108",
                "d334527fda2d23e50caa9e639cdeda96",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("pn-table-mode");
        let table = load_now(&tmp).unwrap();
        table.observe(node(true), 1, t_recent(1));
        table.persist_if_dirty().unwrap();

        let mode = fs::metadata(path_in(&tmp)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// The rest of the file still loads.
    #[test]
    fn a_record_whose_key_does_not_derive_its_hash_is_dropped() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-tampered");
        let table = load_now(&tmp).unwrap();
        let kept = node(true);
        let tampered = node(true);
        table.observe(kept.clone(), 1, t_recent(1));
        table.observe(tampered.clone(), 1, t_recent(2));
        table.persist_if_dirty().unwrap();
        let mut file: serde_json::Value =
            serde_json::from_slice(&fs::read(path_in(&tmp)).unwrap()).unwrap();
        for stored in file["nodes"].as_array_mut().unwrap() {
            if stored["destination_hash"] == serde_json::json!(hex(&tampered)) {
                stored["public_key"] = serde_json::json!(kept.destination.identity.to_hex_string());
            }
        }
        fs::write(path_in(&tmp), serde_json::to_vec(&file).unwrap()).unwrap();

        let reloaded = load_now(&tmp).unwrap();

        let hashes: Vec<String> = reloaded.snapshot().iter().map(|r| hex(&r.node)).collect();
        assert_eq!(hashes, vec![hex(&kept)]);
        let dropped = format!(
            "Dropped stored propagation node {}: its public key derives {}",
            short(&hex(&tampered)),
            short(&hex(&kept))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &dropped),
            "no debug line {dropped:?}"
        );
    }

    #[test]
    fn a_file_over_the_cap_keeps_the_most_recently_heard() {
        let tmp = TempDir::new("pn-table-cap");
        let nodes: Vec<PropagationNode> = (0..=PROPAGATION_NODE_TABLE_MAX_ENTRIES)
            .map(|_| node(true))
            .collect();
        let records: Vec<StoredNode> = nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                StoredNode::of(&PropagationNodeRecord {
                    node: node.clone(),
                    hops: 1,
                    last_seen: t_recent(1_000 + i as u64),
                })
            })
            .collect();
        fs::create_dir_all(tmp.path.join("mesh")).unwrap();
        let file = PropagationNodeFile {
            version: PROPAGATION_NODE_TABLE_VERSION,
            nodes: records,
        };
        fs::write(path_in(&tmp), serde_json::to_vec(&file).unwrap()).unwrap();

        let table = load_now(&tmp).unwrap();

        let kept: Vec<String> = table.snapshot().iter().map(|r| hex(&r.node)).collect();
        assert_eq!(kept.len(), PROPAGATION_NODE_TABLE_MAX_ENTRIES);
        assert!(
            !kept.contains(&hex(&nodes[0])),
            "the oldest is the one left out"
        );
    }

    fn moved_aside_text(what: &str) -> String {
        format!(
            "Mesh mailbox server table '{{path}}' {what}, so it was moved to '{{aside}}' and the mesh starts with no mailbox servers; they re-appear as they are seen. Nothing needs doing; keep '{{aside}}' for a bug report or delete it."
        )
    }

    #[test]
    fn each_set_aside_warning_reads_in_full() {
        install_log_collector();
        let unversioned = "has no readable `version` field, so its shape is unknown; this Coyote writes version 1";
        for (tag, bytes, what) in [
            (
                "pn-table-full-empty",
                b"".as_slice(),
                format!("{unversioned}: EOF while parsing a value at line 1 column 0"),
            ),
            (
                "pn-table-full-garbage",
                b"{not json",
                format!("{unversioned}: key must be a string at line 1 column 2"),
            ),
            (
                "pn-table-full-unknown-field",
                b"{\"version\": 1, \"nodes\": [], \"later\": true}",
                "is not a version-1 mailbox server table: unknown field `later`, expected `version` or `nodes` at line 1 column 35".to_string(),
            ),
        ] {
            let tmp = TempDir::new(tag);
            fs::create_dir_all(tmp.path.join("mesh")).unwrap();
            fs::write(path_in(&tmp), bytes).unwrap();
            let aside = path_in(&tmp).with_extension("json.corrupt");
            fs::write(&aside, "older corrupt copy").unwrap();

            let table = load_now(&tmp).unwrap();

            assert!(table.snapshot().is_empty());
            assert!(!path_in(&tmp).exists(), "the unusable file is moved aside");
            assert_eq!(fs::read(&aside).unwrap(), bytes);
            assert_eq!(
                warning_naming("Mesh mailbox server table", &path_in(&tmp)),
                moved_aside_text(&what)
            );
        }
    }

    #[test]
    fn a_table_that_cannot_be_read_is_set_aside_naming_the_error() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-full-unreadable");
        fs::create_dir_all(path_in(&tmp)).unwrap();
        let cause = fs::read(path_in(&tmp)).unwrap_err();

        let table = load_now(&tmp).unwrap();

        assert!(table.snapshot().is_empty());
        assert!(path_in(&tmp).with_extension("json.corrupt").is_dir());
        assert_eq!(
            warning_naming("Mesh mailbox server table", &path_in(&tmp)),
            moved_aside_text(&format!("could not be read: {cause}"))
        );
    }

    #[test]
    fn a_failed_move_aside_warning_reads_in_full() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-full-stuck");
        let aside = path_in(&tmp).with_extension("json.corrupt");
        fs::create_dir_all(aside.join("occupied")).unwrap();
        let probe = tmp.path.join("probe");
        fs::write(&probe, b"").unwrap();
        let cause = fs::rename(&probe, &aside)
            .expect_err("renaming a file onto a non-empty directory must fail");
        fs::write(path_in(&tmp), b"{not json").unwrap();

        let table = load_now(&tmp).unwrap();

        assert!(table.snapshot().is_empty());
        assert_eq!(
            warning_naming("Mesh mailbox server table", &path_in(&tmp)),
            format!(
                "Mesh mailbox server table '{{path}}' has no readable `version` field, so its shape is unknown; this Coyote writes version 1: key must be a string at line 1 column 2, and moving it to '{{aside}}' failed: {cause}. The mesh starts with no mailbox servers and the next save overwrites the file. Move '{{path}}' aside by hand to keep it for a bug report, or remove it."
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
            let tmp = TempDir::new("pn-table-full-version");
            fs::create_dir_all(tmp.path.join("mesh")).unwrap();
            let bytes = format!("{{\"version\": {found}, \"nodes\": []}}");
            fs::write(path_in(&tmp), &bytes).unwrap();

            let err = match load_now(&tmp) {
                Ok(_) => panic!("a version {found} table must be refused"),
                Err(err) => err.to_string(),
            };

            assert_eq!(
                err,
                format!(
                    "Mesh mailbox server table '{}' is version {found} but this Coyote writes version 1. {cause} It is cache: move the file aside to start fresh.",
                    path_in(&tmp).display()
                )
            );
            assert_eq!(fs::read_to_string(path_in(&tmp)).unwrap(), bytes);
        }
    }

    /// The version is read before the shape, so a table from a later layout is refused by
    /// its version, not set aside for the field that layout added.
    #[test]
    fn a_foreign_shaped_newer_table_is_refused_by_its_version() {
        let tmp = TempDir::new("pn-table-full-foreign-shape");
        fs::create_dir_all(tmp.path.join("mesh")).unwrap();
        let bytes = r#"{"version": 2, "later": true}"#;
        fs::write(path_in(&tmp), bytes).unwrap();

        let err = match load_now(&tmp) {
            Ok(_) => panic!("a version 2 table must be refused"),
            Err(err) => err.to_string(),
        };

        assert_eq!(
            err,
            format!(
                "Mesh mailbox server table '{}' is version 2 but this Coyote writes version 1. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.",
                path_in(&tmp).display()
            )
        );
        assert_eq!(fs::read_to_string(path_in(&tmp)).unwrap(), bytes);
    }

    /// The rest of the file still loads.
    #[test]
    fn a_record_whose_key_is_not_a_key_is_dropped() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-not-a-key");
        let table = load_now(&tmp).unwrap();
        let kept = node(true);
        let broken = node(true);
        table.observe(kept.clone(), 1, t_recent(1));
        table.observe(broken.clone(), 1, t_recent(2));
        table.persist_if_dirty().unwrap();
        let mut file: serde_json::Value =
            serde_json::from_slice(&fs::read(path_in(&tmp)).unwrap()).unwrap();
        for stored in file["nodes"].as_array_mut().unwrap() {
            if stored["destination_hash"] == serde_json::json!(hex(&broken)) {
                stored["public_key"] = serde_json::json!("not hex");
            }
        }
        fs::write(path_in(&tmp), serde_json::to_vec(&file).unwrap()).unwrap();

        let reloaded = load_now(&tmp).unwrap();

        let hashes: Vec<String> = reloaded.snapshot().iter().map(|r| hex(&r.node)).collect();
        assert_eq!(hashes, vec![hex(&kept)]);
        assert!(path_in(&tmp).exists(), "the file is not set aside");
        let dropped = format!(
            "Dropped stored propagation node {}: its public key is not a key",
            short(&hex(&broken))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &dropped),
            "no debug line {dropped:?}"
        );
    }

    #[test]
    fn a_stale_nearer_node_loses_to_a_fresh_farther_one() {
        let table = PropagationNodeTable::new();
        let stale = node(true);
        let fresh = node(true);
        table.observe(stale.clone(), 1, SystemTime::now() - PROPAGATION_NODE_TTL);
        table.observe(fresh.clone(), 2, SystemTime::now());

        assert_eq!(hex(&table.select().unwrap()), hex(&fresh));
        assert_eq!(hex(&table.select_for_posting().unwrap()), hex(&fresh));
    }

    #[test]
    fn a_stale_record_is_dropped_on_load() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-stale");
        let now = SystemTime::now();
        let table = PropagationNodeTable::load(path_in(&tmp), now).unwrap();
        let stale = node(true);
        let fresh = node(true);
        table.observe(stale.clone(), 1, now - PROPAGATION_NODE_TTL);
        table.observe(
            fresh.clone(),
            1,
            now - PROPAGATION_NODE_TTL + Duration::from_secs(1),
        );
        table.persist_if_dirty().unwrap();

        let reloaded = PropagationNodeTable::load(path_in(&tmp), now).unwrap();

        let kept: Vec<String> = reloaded.snapshot().iter().map(|r| hex(&r.node)).collect();
        assert_eq!(kept, vec![hex(&fresh)]);
        let dropped = format!(
            "Dropped stored propagation node {}: not heard announcing for 24 hours",
            short(&hex(&stale))
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &dropped),
            "no debug line {dropped:?}"
        );
    }

    #[test]
    fn a_failed_save_warns_with_the_path_the_cost_and_what_to_check() {
        install_log_collector();
        let tmp = TempDir::new("pn-table-unwritable");
        // A regular file where the mesh directory goes makes every save fail.
        fs::write(tmp.path.join("mesh"), b"").unwrap();
        let table = PropagationNodeTable::empty(path_in(&tmp));
        table.observe(node(true), 1, t_recent(1));

        table.persist_if_dirty_or_warn(PersistTrigger::Timer);
        table.persist_if_dirty_or_warn(PersistTrigger::Stop);

        let start = format!(
            "Could not save the mesh mailbox server table to '{}': ",
            path_in(&tmp).display()
        );
        let check = format!(
            ". Check that '{}' is writable and has space.",
            tmp.path.join("mesh").display()
        );
        let warns = warn_snapshot();
        for cost in [
            ". The next periodic save tries again; until one succeeds, a restart forgets the mailbox servers seen since the last save",
            ". The next start will not know the mailbox servers seen since the last save until they are seen again",
        ] {
            assert!(
                warns
                    .iter()
                    .any(|line| line.starts_with(&start)
                        && line.ends_with(&format!("{cost}{check}"))),
                "no warning {start:?}...{cost:?}{check:?} in {warns:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::propagation::pn_announce_app_data;
    use crate::mesh::session_destination_name;
    use crate::mesh::test_support::{hex, node, t_recent};
    use crate::testing::{debug_snapshot, install_log_collector};

    use rns_transport::destination::{DestinationName, SingleOutputDestination};
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    use rns_transport::rand_core::OsRng;

    fn desc(aspect: &str) -> DestinationDesc {
        SingleOutputDestination::new(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
            DestinationName::new("lxmf", aspect),
        )
        .desc
    }

    fn select_error(table: &PropagationNodeTable) -> NodeSelectionError {
        match table.select() {
            Ok(node) => panic!("expected no node, got {}", hex(&node)),
            Err(err) => err,
        }
    }

    pub(super) fn seeded_node(seed: u8) -> PropagationNode {
        PropagationNode {
            destination: propagation_node_destination(
                *TransportIdentity::from_private_key_bytes(&[seed; 64])
                    .unwrap()
                    .as_identity(),
            ),
            stamp_cost: 8,
            per_transfer_limit_kb: 256,
            propagation_enabled: true,
        }
    }

    fn hexes(nodes: &[PropagationNode]) -> Vec<String> {
        nodes.iter().map(hex).collect()
    }

    fn address(hex: &str) -> AddressHash {
        AddressHash::new_from_hex_string(hex).unwrap()
    }

    #[test]
    fn hashes_sort_as_their_lower_case_hex_does() {
        let hexes = [
            "d334527fda2d23e50caa9e639cdeda96",
            "ffffffffffffffffffffffffffffffff",
            "a0000000000000000000000000000000",
            "5f5e26aec2dcfd85b9a9998c22881e14",
            "9f000000000000000000000000000000",
            "0099b20613cbe95acbc8c4897f0044af",
            "0a000000000000000000000000000000",
            "ae9e71eb4e592bc5a9ea6ad40a293108",
            "00000000000000000000000000000000",
        ];
        let mut by_hash: Vec<AddressHash> = hexes.iter().map(|hex| address(hex)).collect();
        by_hash.sort();
        let mut by_hex = hexes.to_vec();
        by_hex.sort();
        assert_eq!(
            by_hash
                .iter()
                .map(AddressHash::to_hex_string)
                .collect::<Vec<_>>(),
            by_hex
        );
    }

    #[test]
    fn snapshot_lists_nodes_in_lower_case_hash_order() {
        let table = PropagationNodeTable::new();
        for (seed, hops, secs) in [(2, 1, 10), (4, 4, 20), (1, 2, 30), (7, 3, 40)] {
            table.observe(seeded_node(seed), hops, t_recent(secs));
        }
        let held: Vec<String> = table
            .snapshot()
            .iter()
            .map(|record| hex(&record.node))
            .collect();
        assert_eq!(
            held,
            [
                "0099b20613cbe95acbc8c4897f0044af",
                "5f5e26aec2dcfd85b9a9998c22881e14",
                "ae9e71eb4e592bc5a9ea6ad40a293108",
                "d334527fda2d23e50caa9e639cdeda96",
            ],
            "by hash, not by when heard or by hops"
        );
    }

    #[test]
    fn pinned_nodes_follow_config_order_not_table_order() {
        let table = PropagationNodeTable::new();
        table.pin(&[
            address("d334527fda2d23e50caa9e639cdeda96"),
            address("ae9e71eb4e592bc5a9ea6ad40a293108"),
            address("5f5e26aec2dcfd85b9a9998c22881e14"),
        ]);
        for (seed, secs) in [(7, 1), (4, 2), (1, 3), (2, 4)] {
            table.observe(seeded_node(seed), 1, t_recent(secs));
        }
        assert_eq!(
            hexes(&table.pinned_nodes()),
            [
                "d334527fda2d23e50caa9e639cdeda96",
                "ae9e71eb4e592bc5a9ea6ad40a293108",
                "5f5e26aec2dcfd85b9a9998c22881e14",
            ]
        );
        let mut asked = Vec::new();
        for _ in 0..4 {
            asked.push(hex(&table.select().unwrap()));
            table.advance_fetch_turn();
        }
        assert_eq!(
            asked,
            [
                "d334527fda2d23e50caa9e639cdeda96",
                "ae9e71eb4e592bc5a9ea6ad40a293108",
                "5f5e26aec2dcfd85b9a9998c22881e14",
                "d334527fda2d23e50caa9e639cdeda96",
            ],
            "fetches rotate in pin order"
        );
    }

    #[test]
    fn a_mixed_case_configured_hash_is_filed_and_pinned() {
        let config = crate::config::MeshConfig {
            propagation_nodes: vec![
                "AE9E71EB4e592bc5a9ea6ad40a293108".to_string(),
                "D334527fda2d23e50caa9e639cdeda96".to_string(),
            ],
            ..Default::default()
        };
        let table = PropagationNodeTable::new();
        table.pin(&config.propagation_node_addresses());
        let configured = ConfiguredPropagationNodes::new(config.propagation_node_addresses());
        let now = SystemTime::now();
        assert_eq!(
            configured.missing(&table, now),
            [
                address("ae9e71eb4e592bc5a9ea6ad40a293108"),
                address("d334527fda2d23e50caa9e639cdeda96"),
            ]
        );

        let filed = seeded_node(1);
        assert_eq!(
            table.file_configured(
                &filed.destination,
                &pn_announce_app_data(true, 8, 256),
                2,
                now
            ),
            Ok(true)
        );

        assert!(table.holds(&address("ae9e71eb4e592bc5a9ea6ad40a293108"), now));
        assert_eq!(
            hexes(&table.pinned_nodes()),
            ["ae9e71eb4e592bc5a9ea6ad40a293108"]
        );
        assert_eq!(
            configured.missing(&table, now),
            [address("d334527fda2d23e50caa9e639cdeda96")]
        );
    }

    #[test]
    fn empty_table_selects_nothing_with_the_teaching_error() {
        let table = PropagationNodeTable::new();
        let err = select_error(&table);
        assert_eq!(err, NodeSelectionError::NoPropagationNode);
        let text = err.to_string();
        assert!(text.contains("No mailbox server has been seen"), "{text}");
        assert!(text.contains("mesh service on this machine"), "{text}");
        assert_eq!(
            text,
            "No mailbox server has been seen on the mesh yet, so there is nothing to fetch from. Wait until one is seen, or check that the mesh service on this machine reaches one"
        );
    }

    #[test]
    fn select_prefers_fewest_hops_and_a_disabled_nearer_node_is_still_fetched() {
        let table = PropagationNodeTable::new();
        let far = node(true);
        let near = node(true);
        let nearest_but_disabled = node(false);
        table.observe(far.clone(), 3, t_recent(10));
        table.observe(near.clone(), 2, t_recent(5));
        assert_eq!(hex(&table.select().unwrap()), hex(&near));

        table.observe(nearest_but_disabled.clone(), 1, t_recent(20));
        let selected = table.select().unwrap();
        assert_eq!(hex(&selected), hex(&nearest_but_disabled));
        assert!(!selected.propagation_enabled);
        let record = table
            .snapshot()
            .into_iter()
            .find(|record| hex(&record.node) == hex(&nearest_but_disabled))
            .unwrap();
        assert!(!record.node.propagation_enabled);
    }

    #[test]
    fn select_breaks_a_hop_tie_by_most_recent_announce() {
        let table = PropagationNodeTable::new();
        let stale = node(true);
        let fresh = node(true);
        table.observe(stale.clone(), 2, t_recent(100));
        table.observe(fresh.clone(), 2, t_recent(200));
        assert_eq!(hex(&table.select().unwrap()), hex(&fresh));

        table.observe(stale.clone(), 2, t_recent(300));
        assert_eq!(hex(&table.select().unwrap()), hex(&stale));
    }

    #[test]
    fn select_for_posting_skips_disabled_and_expensive_nodes() {
        let table = PropagationNodeTable::new();
        assert!(matches!(
            table.select_for_posting(),
            Err(NodeSelectionError::NoPropagationNode)
        ));
        let disabled_near = node(false);
        let mut dear_near = node(true);
        dear_near.stamp_cost = MAX_ACCEPTED_STAMP_COST + 1;
        let mut affordable_far = node(true);
        affordable_far.stamp_cost = MAX_ACCEPTED_STAMP_COST;
        table.observe(disabled_near.clone(), 1, t_recent(30));
        table.observe(dear_near.clone(), 1, t_recent(20));
        table.observe(affordable_far.clone(), 4, t_recent(10));

        assert_eq!(
            hex(&table.select_for_posting().unwrap()),
            hex(&affordable_far)
        );
        assert_eq!(
            hex(&table.select().unwrap()),
            hex(&disabled_near),
            "the fetch picker is unchanged"
        );

        let affordable_near = node(true);
        table.observe(affordable_near.clone(), 1, t_recent(5));
        assert_eq!(
            hex(&table.select_for_posting().unwrap()),
            hex(&affordable_near)
        );
    }

    #[test]
    fn observe_refreshes_in_place_and_reports_the_change() {
        let table = PropagationNodeTable::new();
        let first = node(true);
        assert_eq!(
            table.observe(first.clone(), 4, t_recent(1)),
            PeerChange::Added
        );
        let mut updated = first.clone();
        updated.stamp_cost = 12;
        assert_eq!(
            table.observe(updated, 1, t_recent(2)),
            PeerChange::Refreshed
        );

        let records = table.snapshot();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].hops, 1);
        assert_eq!(records[0].last_seen, t_recent(2));
        assert_eq!(records[0].node.stamp_cost, 12);
    }

    #[test]
    fn cap_evicts_the_least_recently_heard_and_logs_it() {
        install_log_collector();
        let table = PropagationNodeTable::new();
        let mut nodes = Vec::new();
        for i in 0..PROPAGATION_NODE_TABLE_MAX_ENTRIES {
            let candidate = node(true);
            table.observe(candidate.clone(), 1, t_recent(1_000 + i as u64));
            nodes.push(candidate);
        }
        // The oldest is refreshed so eviction has to follow last_seen, not insertion order.
        table.observe(nodes[0].clone(), 1, t_recent(5_000));

        let newcomer = node(true);
        table.observe(newcomer.clone(), 1, t_recent(5_001));

        let kept: Vec<String> = table.snapshot().iter().map(|r| hex(&r.node)).collect();
        assert_eq!(kept.len(), PROPAGATION_NODE_TABLE_MAX_ENTRIES);
        assert!(kept.contains(&hex(&nodes[0])));
        assert!(kept.contains(&hex(&newcomer)));
        assert!(!kept.contains(&hex(&nodes[1])));
        let evicted = format!("Evicted propagation node {}", short(&hex(&nodes[1])));
        assert!(
            debug_snapshot().iter().any(|line| line == &evicted),
            "no debug line {evicted:?}"
        );
    }

    #[test]
    fn the_current_nodes_leave_out_the_aged_and_the_configured_ones_missing_from_them() {
        let table = PropagationNodeTable::new();
        let old = desc("propagation");
        let fresh = desc("propagation");
        let aged = t_recent(1) + PROPAGATION_NODE_TTL + Duration::from_secs(1);
        for (pn, at) in [(&old, t_recent(1)), (&fresh, aged)] {
            assert!(table.observe_announce(pn, &pn_announce_app_data(true, 8, 256), 2, false, at));
        }

        let current = table.current(aged);
        assert_eq!(current, [fresh.address_hash]);
        let configured =
            ConfiguredPropagationNodes::new(vec![old.address_hash, fresh.address_hash]);
        assert_eq!(configured.missing_from(&current), [old.address_hash]);
        assert_eq!(configured.missing(&table, aged), [old.address_hash]);
    }

    /// The answer to a configured node's own path request follows the path-response
    /// rules: it files a node not on file, but never revives an aged-out record, as a
    /// relay may answer from a copy it stored; an announce that is no propagation node's
    /// is refused.
    #[test]
    fn a_configured_nodes_own_path_response_never_revives_an_aged_out_record() {
        let table = PropagationNodeTable::new();
        let pn = desc("propagation");
        let key = pn.address_hash;
        assert!(table.observe_announce(
            &pn,
            &pn_announce_app_data(true, 8, 256),
            2,
            false,
            t_recent(1)
        ));
        let aged = t_recent(1) + PROPAGATION_NODE_TTL + Duration::from_secs(1);
        assert!(!table.holds(&key, aged));

        assert_eq!(
            table.file_configured(&pn, &pn_announce_app_data(true, 8, 256), 3, aged),
            Ok(false)
        );
        assert!(!table.holds(&key, aged), "a stored copy does not revive it");
        assert_eq!(table.snapshot().pop().unwrap().hops, 3);

        let fresh = desc("propagation");
        assert_eq!(
            table.file_configured(&fresh, &pn_announce_app_data(true, 8, 256), 1, aged),
            Ok(true),
            "a node not on file is filed from its first path response"
        );
        let later = aged + PROPAGATION_NODE_TTL;
        assert_eq!(
            table.file_configured(&fresh, &pn_announce_app_data(true, 8, 256), 1, later),
            Ok(false),
            "and ages out as any other"
        );

        let coyote = desc("delivery");
        assert_eq!(
            table.file_configured(&coyote, b"not a pn", 1, aged),
            Err(PropagationNodeError::NotAPropagationNode)
        );
        assert!(!table.holds(&coyote.address_hash, aged));
    }

    #[test]
    fn a_cached_path_for_a_dead_pinned_node_does_not_block_a_live_stranger() {
        let table = PropagationNodeTable::new();
        let pinned = desc("propagation");
        table.pin(&[pinned.address_hash]);
        let old = SystemTime::now() - PROPAGATION_NODE_TTL - Duration::from_secs(60);
        table
            .file_configured(&pinned, &pn_announce_app_data(true, 8, 256), 1, old)
            .unwrap();
        let stranger = node(true);
        table.observe(stranger.clone(), 4, SystemTime::now());
        let cached = table.file_configured(
            &pinned,
            &pn_announce_app_data(true, 8, 256),
            1,
            SystemTime::now(),
        );
        assert_eq!(cached, Ok(false));
        assert_eq!(hex(&table.select_for_posting().unwrap()), hex(&stranger));
        assert_eq!(hex(&table.select().unwrap()), hex(&stranger));
    }

    /// An unknown node a path response names is filed as heard.
    #[test]
    fn a_path_response_refreshes_a_known_node_without_moving_last_seen() {
        let table = PropagationNodeTable::new();
        let pn = desc("propagation");
        assert!(table.observe_announce(
            &pn,
            &pn_announce_app_data(true, 8, 256),
            2,
            false,
            t_recent(1)
        ));

        assert!(table.observe_announce(
            &pn,
            &pn_announce_app_data(true, 12, 256),
            4,
            true,
            t_recent(9)
        ));
        let record = table.snapshot().pop().unwrap();
        assert_eq!(
            record.last_seen,
            t_recent(1),
            "a path response is not a sighting"
        );
        assert_eq!(record.hops, 4, "the route it names is kept");
        assert_eq!(record.node.stamp_cost, 12, "the record it carries is kept");

        assert!(table.observe_announce(
            &pn,
            &pn_announce_app_data(true, 12, 256),
            4,
            false,
            t_recent(10)
        ));
        assert_eq!(
            table.snapshot().pop().unwrap().last_seen,
            t_recent(10),
            "an announce is"
        );

        let fresh = desc("propagation");
        assert!(table.observe_announce(
            &fresh,
            &pn_announce_app_data(true, 8, 256),
            1,
            true,
            t_recent(11)
        ));
        let filed = table
            .snapshot()
            .into_iter()
            .find(|record| hex(&record.node) == fresh.address_hash.to_hex_string())
            .expect("an unknown node named by a path response is filed");
        assert_eq!(filed.last_seen, t_recent(11));
    }

    #[test]
    fn observe_announce_files_a_propagation_announce_and_passes_others_through() {
        install_log_collector();
        let table = PropagationNodeTable::new();
        let pn = desc("propagation");
        let coyote = SingleOutputDestination::new(
            *TransportIdentity::new_from_rand(OsRng).as_identity(),
            session_destination_name("abc"),
        )
        .desc;

        assert!(table.observe_announce(
            &pn,
            &pn_announce_app_data(true, 8, 256),
            2,
            false,
            t_recent(1)
        ));
        assert!(!table.observe_announce(&coyote, b"not a pn", 1, false, t_recent(1)));
        assert_eq!(table.snapshot().len(), 1);
        assert_eq!(table.select().unwrap().stamp_cost, 8);

        // A cost this node would never mine is still filed: it bounds posting, not fetching.
        let dear = desc("propagation");
        assert!(table.observe_announce(
            &dear,
            &pn_announce_app_data(true, 30, 256),
            3,
            false,
            t_recent(1)
        ));
        let filed = table
            .snapshot()
            .into_iter()
            .find(|record| hex(&record.node) == dear.address_hash.to_hex_string())
            .unwrap();
        assert_eq!(filed.node.stamp_cost, 30);
        assert_eq!(table.snapshot().len(), 2);

        // A propagation announce that does not parse is handled (dropped), not passed on.
        let broken = desc("propagation");
        assert!(table.observe_announce(&broken, b"\x90", 1, false, t_recent(2)));
        assert_eq!(table.snapshot().len(), 2);
        let ignored = format!(
            "Ignored propagation node announce from {} (1 hops)",
            short(&broken.address_hash.to_hex_string())
        );
        assert!(
            debug_snapshot()
                .iter()
                .any(|line| line.starts_with(&ignored)),
            "no debug line starting {ignored:?}"
        );
    }

    /// The owner's node is heard first, then 33 strangers' nodes, nearer by hops: the
    /// table evicts strangers only, so the pinned node stays, and while it is filed it is
    /// the only node posted to and fetched from. With it gone, strangers' nodes are used.
    #[test]
    fn a_pinned_node_outlives_33_strangers_and_is_the_only_post_and_fetch_target() {
        let table = PropagationNodeTable::new();
        let pinned = node(true);
        table.pin(&[pinned.destination.address_hash]);
        table.observe(pinned.clone(), 9, t_recent(1));
        let strangers: Vec<PropagationNode> = (0..33).map(|_| node(true)).collect();
        for (index, stranger) in strangers.iter().enumerate() {
            table.observe(stranger.clone(), 1, t_recent(2 + index as u64));
        }

        let held: Vec<String> = table
            .snapshot()
            .iter()
            .map(|record| hex(&record.node))
            .collect();
        assert_eq!(
            held.len(),
            PROPAGATION_NODE_TABLE_MAX_ENTRIES + 1,
            "32 others + pinned"
        );
        assert!(
            held.contains(&hex(&pinned)),
            "the pinned node is never evicted"
        );
        assert!(
            !held.contains(&hex(&strangers[0])) && held.contains(&hex(&strangers[1])),
            "only the oldest stranger made room: the pinned node takes no heard node's place"
        );
        assert_eq!(hex(&table.select_for_posting().unwrap()), hex(&pinned));
        assert_eq!(hex(&table.select().unwrap()), hex(&pinned));
        assert_eq!(table.fetch_rotation(), 1);

        table.pin(&[]);
        assert_ne!(
            hex(&table.select_for_posting().unwrap()),
            hex(&pinned),
            "with no pinned node filed the nearest stranger is used"
        );
    }

    #[test]
    fn with_no_pinned_node_filed_a_strangers_node_is_used() {
        let table = PropagationNodeTable::new();
        let (pinned, aged, stranger) = (node(true), node(true), node(true));
        table.pin(&[
            pinned.destination.address_hash,
            aged.destination.address_hash,
        ]);
        table.observe(stranger.clone(), 3, t_recent(1));
        table.observe(aged, 1, SystemTime::now() - PROPAGATION_NODE_TTL * 2);
        assert_eq!(hex(&table.select().unwrap()), hex(&stranger));
        assert_eq!(hex(&table.select_for_posting().unwrap()), hex(&stranger));
        assert_eq!(table.fetch_rotation(), 1);
    }

    #[test]
    fn a_filed_pinned_node_that_takes_no_posts_leaves_no_stranger_to_post_to() {
        let table = PropagationNodeTable::new();
        let pinned = node(false);
        table.pin(&[pinned.destination.address_hash]);
        table.observe(pinned.clone(), 3, t_recent(1));
        table.observe(node(true), 1, t_recent(2));
        assert!(table.select_for_posting().is_err());
        assert_eq!(hex(&table.select().unwrap()), hex(&pinned));
    }

    /// With two pinned nodes filed, the fetches rotate over both, a stranger's node never
    /// among them, and a table loaded with them pinned keeps them over the cap.
    #[test]
    fn fetches_rotate_over_every_pinned_node_and_a_load_keeps_them() {
        let tmp = crate::mesh::test_support::TempDir::new("pn-table-pinned-rotation");
        let path = tmp.path.join(PROPAGATION_NODE_TABLE_FILE);
        let table = PropagationNodeTable::load(path.clone(), SystemTime::now()).unwrap();
        let (first, second) = (node(true), node(true));
        let pinned = [
            first.destination.address_hash,
            second.destination.address_hash,
        ];
        table.pin(&pinned);
        table.observe(first.clone(), 4, t_recent(1));
        table.observe(second.clone(), 5, t_recent(2));
        for index in 0..40 {
            table.observe(node(true), 1, t_recent(3 + index));
        }
        assert_eq!(table.fetch_rotation(), 2);
        let mut asked = Vec::new();
        for _ in 0..4 {
            asked.push(hex(&table.select().unwrap()));
            table.advance_fetch_turn();
        }
        assert_eq!(
            asked,
            [hex(&first), hex(&second), hex(&first), hex(&second)]
        );
        table.persist_if_dirty().unwrap();

        let reloaded = PropagationNodeTable::load_pinned(path, SystemTime::now(), &pinned).unwrap();
        let held: Vec<String> = reloaded
            .snapshot()
            .iter()
            .map(|record| hex(&record.node))
            .collect();
        assert_eq!(
            held.len(),
            PROPAGATION_NODE_TABLE_MAX_ENTRIES + 2,
            "32 others + pinned"
        );
        assert!(held.contains(&hex(&first)) && held.contains(&hex(&second)));
        assert_eq!(reloaded.fetch_rotation(), 2);
    }

    /// The configured hashes the table does not hold are the ones asked for; one round
    /// of asking runs at a time, at most one per `CONFIGURED_NODE_ASK_GAP`, and each
    /// unresolved hash is told once.
    #[test]
    fn configured_nodes_the_table_lacks_are_asked_for_one_round_at_a_time_and_told_once() {
        let table = PropagationNodeTable::new();
        let filed = node(true);
        table.observe(filed.clone(), 1, SystemTime::now());
        let unresolved = "ab".repeat(16);
        let configured = ConfiguredPropagationNodes::new(vec![
            filed.destination.address_hash,
            address(&unresolved),
        ]);
        assert_eq!(
            configured.hashes(),
            [filed.destination.address_hash, address(&unresolved)]
        );
        assert_eq!(
            configured.missing(&table, SystemTime::now()),
            [address(&unresolved)]
        );
        assert!(
            ConfiguredPropagationNodes::default()
                .missing(&table, SystemTime::now())
                .is_empty()
        );

        let t0 = Instant::now();
        let round = configured.begin_round(t0).expect("no round is out");
        let later = t0 + CONFIGURED_NODE_ASK_GAP;
        assert!(
            configured.begin_round(later).is_none(),
            "one round at a time"
        );
        drop(round);
        assert!(
            configured
                .begin_round(later - Duration::from_secs(1))
                .is_none(),
            "not within the gap"
        );
        assert!(configured.begin_round(later).is_some(), "the gap is up");

        assert!(configured.first_telling(&unresolved));
        assert!(!configured.first_telling(&unresolved));
    }

    /// An announce for a configured hash files it whenever it arrives, outside any round
    /// of path requests: a plain announce, or a path response for a node not on file (a
    /// sibling session's request answered through the same rnsd). A path response never
    /// revives the configured node's aged-out record.
    #[test]
    fn an_announce_for_a_configured_node_files_it_outside_a_request() {
        let table = PropagationNodeTable::new();
        let pn = desc("propagation");
        let key = pn.address_hash;
        table.pin(std::slice::from_ref(&key));
        let now = SystemTime::now();
        assert!(table.observe_announce(&pn, &pn_announce_app_data(true, 8, 256), 2, true, now));
        assert!(
            table.holds(&key, now),
            "a path response for a node not on file"
        );

        let aged = now + PROPAGATION_NODE_TTL + Duration::from_secs(1);
        assert!(table.observe_announce(&pn, &pn_announce_app_data(true, 8, 256), 2, true, aged));
        assert!(!table.holds(&key, aged), "a path response never revives it");
        assert!(table.observe_announce(&pn, &pn_announce_app_data(true, 8, 256), 2, false, aged));
        assert!(table.holds(&key, aged), "its own announce does");
    }

    #[test]
    fn a_configured_node_is_asked_for_again_every_thirty_seconds() {
        assert_eq!(CONFIGURED_NODE_ASK_GAP, Duration::from_secs(30));
        let table = PropagationNodeTable::new();
        table.observe(node(true), 1, SystemTime::now());
        let configured = ConfiguredPropagationNodes::new(vec![address(&"ab".repeat(16))]);
        assert_eq!(
            configured.missing(&table, SystemTime::now()).len(),
            1,
            "strangers filed"
        );
        let t0 = Instant::now();
        drop(configured.begin_round(t0).expect("the first round"));
        assert!(
            configured
                .begin_round(t0 + Duration::from_secs(29))
                .is_none()
        );
        assert_eq!(
            configured.until_next_round(t0 + Duration::from_secs(29)),
            Some(Duration::from_secs(1)),
            "the timer waits out the gap from the round's own stamp"
        );
        assert_eq!(
            ConfiguredPropagationNodes::default().until_next_round(t0),
            None,
            "no round has begun"
        );
        assert!(
            configured
                .begin_round(t0 + Duration::from_secs(30))
                .is_some()
        );
    }
}
