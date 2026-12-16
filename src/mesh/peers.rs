use crate::mesh::announce::{HEARTBEAT_PERIOD_SECS, PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT};
use crate::mesh::lock::acquire_mesh_lock;
use crate::mesh::protocol::Compatibility;
use crate::mesh::request::NAME_HASH_LEN;
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::trust::{InstancePresence, PresenceRow};
use crate::mesh::{decode_hex, destination_address, redact_hashes, short, write_atomically};
use crate::utils::fs::EXCLUSIVE_LOCK_WAIT;

use anyhow::{Context, Result, bail};
use log::{debug, warn};
use parking_lot::Mutex;
use rns_transport::destination::{DestinationDesc, DestinationName};
use rns_transport::identity::Identity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Upper bound on remembered peers; the least recently seen is evicted first.
pub(crate) const PEER_TABLE_MAX_ENTRIES: usize = 1024;

/// A peer silent for this long since `last_seen` is aged out: it has missed
/// `PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT` heartbeats at the period its ticker uses.
pub(crate) const PEER_TTL: Duration =
    Duration::from_secs(HEARTBEAT_PERIOD_SECS * (PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT as u64));

/// A peer silent for this long is flagged in listings as probably gone, one heartbeat
/// before `PEER_TTL` removes it. Two periods, not two bare hours, so a peer that missed
/// exactly one heartbeat is not read stale before its next one is due.
pub(crate) const PEER_STALE_AFTER: Duration = Duration::from_secs(2 * HEARTBEAT_PERIOD_SECS);

pub(crate) const PEER_TABLE_VERSION: u64 = 2;

const PEER_TABLE_STORE: Store = Store {
    store: "table of heard sessions",
    record: "table of heard sessions",
    version: PEER_TABLE_VERSION,
    remedy: Remedy::Cache,
};

/// How many of a row's latest announce blobs are remembered to know a replay by.
const SEEN_ANNOUNCE_BLOBS: usize = 32;
/// How far behind this node's clock, once moved onto it by the learnt offset, a path
/// response's emission may be and still be taken as the instance answering for itself
/// now rather than a relay answering from a copy it stored.
const CURRENT_EMISSION_MS: i64 = 10_000;

/// `peers.json` whole: the version first, then the peers. Rejects unknown fields, as does
/// each `PeerRecord`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerTableFile {
    pub version: u64,
    pub peers: Vec<PeerRecord>,
}

/// One remembered peer. A field may be added inside a version only with a default, so a
/// table written before the field existed loads with the default; a field this build does
/// not know still refuses the record. Only a change an older table cannot be read through
/// that way bumps `PEER_TABLE_VERSION`, and `load` refuses every other version, so a bump
/// costs every table already on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerRecord {
    pub destination_hash: String,
    pub identity_hash: String,
    /// Lower-hex of the announce's 10-byte name hash; it is what lets the trust store prove
    /// the destination belongs to the identity. Empty when a current-version table omits it.
    #[serde(default)]
    pub name_hash: String,
    /// Lower hex of the announced identity's encryption key then its signing key, as
    /// `Identity::to_hex_string` writes them, so a held message from this peer can be
    /// checked after a restart before the peer announces again. Read only through
    /// `verified_destination`. `None` until an announce carrying it is filed.
    #[serde(default)]
    pub public_key: Option<String>,
    pub display_name: Option<String>,
    pub protocol_version: u16,
    /// Whether this Coyote speaks `protocol_version`, kept so the outbound gate reads a
    /// verdict. A current-version table that omits it loads it as compatible and `load`
    /// reconciles it against `protocol_version`.
    #[serde(default)]
    pub compatibility: Compatibility,
    pub hops: u8,
    pub first_seen: SystemTime,
    pub last_seen: SystemTime,
    /// When this node received the instance's farewell (`fields.presence: leaving`), by
    /// this node's clock; `None` once it announces again or is heard over a link, and on
    /// every row it has not said goodbye from. Advisory: the row, its trust and its open
    /// questions stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_at: Option<SystemTime>,
    /// The instance ids of this cache dir's nodes the instance served a status card or a
    /// message during their latest run. The table is shared by every session on the
    /// cache dir, so each node keeps its own mark: `claim_served` reads a node's mark
    /// back as "served the previous run" when it starts and clears it, and a write keeps
    /// the marks other nodes wrote meanwhile. The background card fetch asks only an
    /// instance that served this node in this run or the previous one, unless the owner
    /// has just trusted it with `.mesh access trust` or it has just contacted this node.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub served_instances: BTreeSet<String>,
}

impl PeerRecord {
    pub(crate) fn compatibility_line(&self) -> Option<String> {
        self.compatibility.line()
    }

    /// The peer's destination rebuilt from the stored key, only when the key derives this
    /// row's identity hash and, with its name hash, its destination hash. The file is
    /// writable by anyone who can edit the cache, so a key that fails either check is
    /// ignored rather than trusted on the row's word.
    pub(crate) fn verified_destination(&self) -> Option<DestinationDesc> {
        let key = self.public_key.as_deref()?;
        let ignored = |why: &str| -> Option<DestinationDesc> {
            debug!(
                "Mesh peer {} has a stored public key that {}; it is not used",
                short(&self.destination_hash),
                redact_hashes(why)
            );
            None
        };
        let Ok(identity) = Identity::new_from_hex_string(key) else {
            return ignored("is not a public key");
        };
        if identity.address_hash.to_hex_string() != self.identity_hash {
            return ignored("does not derive its identity hash");
        }
        let Some(name_hash) = decode_hex(&self.name_hash)
            .and_then(|bytes| <[u8; NAME_HASH_LEN]>::try_from(bytes).ok())
        else {
            return ignored("cannot be checked without a name hash");
        };
        let address_hash = destination_address(&name_hash, &identity.address_hash);
        if address_hash.to_hex_string() != self.destination_hash {
            return ignored("does not derive its destination hash");
        }
        Some(DestinationDesc {
            identity,
            address_hash,
            name: DestinationName::new_from_hash_slice(&name_hash),
        })
    }

    /// A `last_seen` in the future (clock stepped back) reads as just seen.
    pub(crate) fn is_stale(&self, now: SystemTime) -> bool {
        now.duration_since(self.last_seen).unwrap_or_default() >= PEER_STALE_AFTER
    }

    /// Whether this row is stale and `other` is a newer instance of its identity: the same
    /// identity announcing from another destination (as after `.mesh on --fresh`), heard
    /// more recently, and when both rows carry a display name, under the same one. A row
    /// missing its name cannot disagree, so identity alone decides then. A row still
    /// announcing is never superseded: two live sessions on one config dir share an
    /// identity under two destinations, and each is current. This is a render-time
    /// reading of the table; the older row still ages out by `PEER_TTL`. The destination
    /// compare is the self-comparison guard, since `successor_in` is handed every row.
    fn is_superseded_by(&self, other: &PeerRecord, now: SystemTime) -> bool {
        self.is_stale(now)
            && self.identity_hash == other.identity_hash
            && self.destination_hash != other.destination_hash
            && other.last_seen > self.last_seen
            && match (&self.display_name, &other.display_name) {
                (Some(mine), Some(theirs)) => mine == theirs,
                _ => true,
            }
    }

    /// The most recently heard row in `rows` that supersedes this one at `now`, if any.
    pub(crate) fn successor_in<'a>(
        &self,
        rows: impl IntoIterator<Item = &'a PeerRecord>,
        now: SystemTime,
    ) -> Option<&'a PeerRecord> {
        rows.into_iter()
            .filter(|other| self.is_superseded_by(other, now))
            .max_by_key(|other| other.last_seen)
    }

    /// Takes the sighting's facts, timestamps aside. A row whose identity differs follows
    /// the sighting: the transport verified that the announced identity and name hash
    /// derive the destination, so the row can only disagree when `peers.json` was
    /// corrupted or hand-edited. The change is logged rather than silent, and the stored
    /// key, which belonged to the old identity, is dropped unless the sighting carries the
    /// new one. A sighting without a key keeps the key of an unchanged identity.
    fn follow(&mut self, sighting: PeerSighting) {
        if self.identity_hash != sighting.identity_hash {
            warn!(
                "Mesh peer {} re-bound from identity {} to {}: the row follows the verified announce",
                short(&self.destination_hash),
                short(&self.identity_hash),
                short(&sighting.identity_hash)
            );
            self.public_key = None;
        }
        if sighting.public_key.is_some() {
            self.public_key = sighting.public_key;
        }
        self.identity_hash = sighting.identity_hash;
        self.name_hash = sighting.name_hash;
        self.display_name = sighting.display_name;
        self.protocol_version = sighting.protocol_version;
        self.compatibility = Compatibility::of(sighting.protocol_version);
        self.hops = sighting.hops;
    }
}

pub(crate) struct PeerSighting {
    pub destination_hash: String,
    pub identity_hash: String,
    pub name_hash: String,
    /// The announced identity's key as `Identity::to_hex_string` writes it, stored on the
    /// row for `PeerRecord::verified_destination`.
    pub public_key: Option<String>,
    pub display_name: Option<String>,
    pub protocol_version: u16,
    pub hops: u8,
}

/// When an announce was made, by the emitter's clock: its Unix seconds and the random
/// blob that carries them. A relay answering a path request from its stored copy sends
/// both unchanged; the instance answering for itself, or announcing, makes new ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnnounceStamp {
    pub emitted: u64,
    pub blob: [u8; 10],
}

/// What this run learnt of one row's instance from its fresh announces.
struct AnnounceClock {
    /// The newest `emitted` of a fresh announce or path response.
    latest_emitted: u64,
    /// The blobs of the latest fresh ones, oldest first.
    blobs: VecDeque<[u8; 10]>,
    /// The least (receipt here minus `emitted` there) over plain announces, in ms: this
    /// node's clock less the instance's, plus the quickest transit. A path response is
    /// left out, since a relay may answer it from a copy it held.
    offset_ms: Option<i64>,
}

impl AnnounceClock {
    /// `offset_ms` as the offset to apply. `emitted` drops the part second, so the
    /// offset is known only to within the second below it; the value in that window
    /// nearest zero is taken, so clocks that agree are not read as apart.
    fn offset(&self) -> Option<i64> {
        self.offset_ms
            .map(|measured| 0.clamp(measured.saturating_sub(1000), measured))
    }

    /// Whether the instance was heard at or after `sent`, its own clock: by an announce
    /// it made then or later, or by a presence here that, moved onto its clock, is no
    /// earlier. Until a plain announce has taught the offset, the presence is taken as
    /// it stands, as it is with no announce time at all.
    fn heard_since(&self, sent: SystemTime, presence: Option<SystemTime>) -> bool {
        let sent = unix_millis(sent);
        if sent <= emitted_millis(self.latest_emitted) {
            return true;
        }
        presence.is_some_and(|heard| {
            sent <= unix_millis(heard).saturating_sub(self.offset().unwrap_or(0))
        })
    }
}

fn unix_millis(at: SystemTime) -> i64 {
    match at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

fn emitted_millis(emitted: u64) -> i64 {
    i64::try_from(emitted)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerChange {
    Added,
    Refreshed,
}

/// What `mark_left` made of a farewell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftMark {
    Marked,
    /// The table holds no row for the destination.
    Unknown,
    /// The row is marked already; the first farewell's time stands.
    AlreadyLeft,
    /// The farewell's time is no later than the latest presence the row holds.
    HeardSince,
}

/// The time a farewell is ordered by against the row's latest presence, which depends on
/// the route it came by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FarewellTime {
    /// When this node received it over a live link: the sender's clock plays no part,
    /// so one running behind cannot age a farewell past a request it sent just before.
    Arrived(SystemTime),
    /// When the sender stamped it, never later than this node received it: a farewell
    /// held at a propagation node arrives long after it was sent, so its arrival says
    /// nothing about what came first. Once this run holds an announce's `emitted` for
    /// the row it is ordered on the sender's clock, since this node's would misorder it
    /// by however far the two clocks differ.
    Stamped(SystemTime),
}

impl FarewellTime {
    fn at(self) -> SystemTime {
        match self {
            Self::Arrived(at) | Self::Stamped(at) => at,
        }
    }
}

/// Coyote peers seen on the mesh, keyed by destination hash and mirrored to `path` as JSON.
/// Time is always passed in so expiry is testable without a clock.
pub(crate) struct PeerTable {
    path: PathBuf,
    inner: Mutex<BTreeMap<String, PeerRecord>>,
    /// Set by every change since the last write, so a burst of announces costs one write.
    dirty: AtomicBool,
    /// The rows whose last link attempt failed, until a link to them comes up or they
    /// announce again. Held in memory only: a restart starts with none marked.
    link_failed: Mutex<BTreeSet<String>>,
    /// When each row was last heard by a path response or a request over a live link,
    /// which do not move `last_seen`. Held in memory only, so the shared file keeps the
    /// shape older sessions read; after a restart a row's latest presence is its
    /// `last_seen` until it is heard again.
    presence: Mutex<BTreeMap<String, SystemTime>>,
    /// Each row's announce times and blobs from this run, held in memory only like
    /// `presence`, so a replay is known and a fetched farewell is ordered on its
    /// sender's clock.
    announce_clocks: Mutex<BTreeMap<String, AnnounceClock>>,
    /// When each row was last heard by a path response that may be a relay's stored
    /// copy, which is neither presence nor a sighting: it only keeps the row from aging
    /// out while the route stays known. Never read for farewell ordering and never lifts
    /// a `left` mark. Held in memory only.
    route_alive: Mutex<BTreeMap<String, SystemTime>>,
    /// The node this table marks `served_instances` for, set by `claim_served`; until
    /// then nothing is marked.
    own_instance: Mutex<Option<String>>,
    /// The rows whose `served_instances` held this node's id when it started, cleared
    /// from the rows so a mark on disk speaks for one run only.
    served_previous_run: Mutex<BTreeSet<String>>,
    /// When this node swept or evicted each destination, so `persist` does not write
    /// back the row as the file still held it. Held in memory only; an entry older than
    /// `PEER_TTL` is dropped, since a disk row it would hold back is expired by then.
    removed: Mutex<BTreeMap<String, SystemTime>>,
    /// Runs as each write of a changed table begins.
    #[cfg(test)]
    persist_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl PeerTable {
    /// Loads the table at `path`, dropping entries already expired at `now`. A missing file
    /// is an empty table. A file that cannot be read or parsed (an unclean shutdown can
    /// leave it truncated or empty) or whose version cannot be read is moved aside to
    /// `<path>.corrupt` with a warning and the table starts empty: the peer table is
    /// disposable cache and must never keep the node from starting over a shape it cannot
    /// name, but the bytes are kept for a bug report rather than overwritten. The one
    /// exception is a readable version other than `PEER_TABLE_VERSION`: that file is
    /// refused and left in place, since the remedy depends on which Coyote wrote it.
    pub(crate) fn load(path: PathBuf, now: SystemTime) -> Result<Self> {
        let records = match fs::read(&path) {
            Ok(bytes) => match parse_peer_file(&bytes) {
                Ok(records) => records,
                Err(PeerFileParse::Version(found)) => {
                    bail!(PEER_TABLE_STORE.version_refusal(&path, None, found))
                }
                Err(PeerFileParse::Corrupt(what)) => set_aside_corrupt(&path, what),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => set_aside_corrupt(&path, format!("could not be read: {err}")),
        };
        let inner = records
            .into_iter()
            .filter(|record| !is_expired(record, now))
            .map(|mut record| {
                // A record inside the current version that lacks the field loads as
                // compatible and is judged from its announced version here (older versions
                // are refused by the version gate). An `Incompatible` written by a previous
                // run is kept as written until the peer's next announce re-judges it.
                if record.compatibility == Compatibility::Compatible {
                    record.compatibility = Compatibility::of(record.protocol_version);
                }
                record
            })
            .map(|record| (record.destination_hash.clone(), record))
            .collect();
        Ok(Self {
            path,
            inner: Mutex::new(inner),
            dirty: AtomicBool::new(false),
            link_failed: Mutex::new(BTreeSet::new()),
            presence: Mutex::new(BTreeMap::new()),
            announce_clocks: Mutex::new(BTreeMap::new()),
            route_alive: Mutex::new(BTreeMap::new()),
            own_instance: Mutex::new(None),
            served_previous_run: Mutex::new(BTreeSet::new()),
            removed: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            persist_hook: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_persist_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.persist_hook.lock() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn presence_keys(&self) -> Vec<String> {
        self.presence.lock().keys().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn route_alive_keys(&self) -> Vec<String> {
        self.route_alive.lock().keys().cloned().collect()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn latest_emitted(&self, destination_hash: &str) -> Option<u64> {
        self.announce_clocks
            .lock()
            .get(destination_hash)
            .map(|clock| clock.latest_emitted)
    }

    /// Holds `route_alive` so a test can see what waits on it. The holder may probe the
    /// row lock only with `try_lock` (`row_lock_is_held`), since production takes `inner`
    /// before `route_alive`.
    #[cfg(test)]
    pub(crate) fn hold_route_alive(
        &self,
    ) -> parking_lot::MutexGuard<'_, BTreeMap<String, SystemTime>> {
        self.route_alive.lock()
    }

    #[cfg(test)]
    pub(crate) fn row_lock_is_held(&self) -> bool {
        self.inner.try_lock().is_none()
    }

    /// Makes `instance_id` the node `mark_served` marks for, and takes its marks off the
    /// rows as "served the previous run". A node started for a fork claims the fork's id;
    /// what it already held as the previous run stays. Other nodes' marks are left alone.
    pub(crate) fn claim_served(&self, instance_id: &str) {
        let mut previous = self.served_previous_run.lock();
        for record in self.inner.lock().values_mut() {
            if record.served_instances.remove(instance_id) {
                previous.insert(record.destination_hash.clone());
                self.dirty.store(true, Ordering::Release);
            }
        }
        *self.own_instance.lock() = Some(instance_id.to_string());
    }

    /// The announce clears any failed-link mark the row had, and any farewell: an instance
    /// that announces is back.
    pub(crate) fn observe(&self, sighting: PeerSighting, now: SystemTime) -> PeerChange {
        self.link_failed.lock().remove(&sighting.destination_hash);
        let mut peers = self.inner.lock();
        self.removed.lock().remove(&sighting.destination_hash);
        let change = match peers.get_mut(&sighting.destination_hash) {
            Some(record) => {
                record.follow(sighting);
                record.last_seen = now;
                record.left_at = None;
                PeerChange::Refreshed
            }
            None => {
                peers.insert(
                    sighting.destination_hash.clone(),
                    PeerRecord {
                        destination_hash: sighting.destination_hash,
                        identity_hash: sighting.identity_hash,
                        name_hash: sighting.name_hash,
                        public_key: sighting.public_key,
                        display_name: sighting.display_name,
                        protocol_version: sighting.protocol_version,
                        compatibility: Compatibility::of(sighting.protocol_version),
                        hops: sighting.hops,
                        first_seen: now,
                        last_seen: now,
                        left_at: None,
                        served_instances: BTreeSet::new(),
                    },
                );
                PeerChange::Added
            }
        };
        while peers.len() > PEER_TABLE_MAX_ENTRIES {
            let oldest = peers
                .values()
                .min_by_key(|record| record.last_seen)
                .map(|record| record.destination_hash.clone())
                .expect("a table over its cap is not empty");
            peers.remove(&oldest);
            self.link_failed.lock().remove(&oldest);
            self.presence.lock().remove(&oldest);
            self.announce_clocks.lock().remove(&oldest);
            self.route_alive.lock().remove(&oldest);
            self.removed.lock().insert(oldest, now);
        }
        self.dirty.store(true, Ordering::Release);
        change
    }

    /// Route facts from an announce the peer sent as a path response: everything `observe`
    /// would set except `last_seen`, which only a plain announce may move. A destination
    /// without a row is not refreshed; its first announce files normally. The response
    /// counts as presence at `now`.
    pub(crate) fn refresh_route(&self, sighting: PeerSighting, now: SystemTime) -> bool {
        let mut peers = self.inner.lock();
        let Some(record) = peers.get_mut(&sighting.destination_hash) else {
            return false;
        };
        self.hear(&sighting.destination_hash, now);
        record.follow(sighting);
        self.dirty.store(true, Ordering::Release);
        true
    }

    /// Route facts from a replayed announce: what `refresh_route` sets, with nothing
    /// that says the instance is there, since a relay may replay it long after the
    /// instance left. A destination without a row is not followed.
    pub(crate) fn follow_route(&self, sighting: PeerSighting) -> bool {
        let mut peers = self.inner.lock();
        let Some(record) = peers.get_mut(&sighting.destination_hash) else {
            return false;
        };
        record.follow(sighting);
        self.dirty.store(true, Ordering::Release);
        true
    }

    /// Whether `stamp` repeats what the row's instance already said this run: a blob
    /// heard before, or an emission older than the newest held, as a stored copy is. A
    /// destination with nothing held, such as one heard for the first time, never is.
    pub(crate) fn is_replay(&self, destination_hash: &str, stamp: &AnnounceStamp) -> bool {
        self.announce_clocks
            .lock()
            .get(destination_hash)
            .is_some_and(|clock| {
                stamp.emitted < clock.latest_emitted || clock.blobs.contains(&stamp.blob)
            })
    }

    /// Whether a fresh path response stamped `stamp` was made by the instance about now:
    /// its emission, moved onto this node's clock by the offset plain announces taught,
    /// is within `CURRENT_EMISSION_MS` of `now` on either side. Only such a response says
    /// the instance is there; one a relay answers from a copy it stored, perhaps from
    /// before the instance left, says only where it was. Without a learnt offset, as
    /// after a restart, nothing can tell the two apart, so none is. An emission is cut to
    /// whole seconds, which only makes it read older, so the bound ahead needs no
    /// allowance for it. A false "not current" costs only presence: the route is still
    /// followed and the row kept alive.
    pub(crate) fn emission_is_current(
        &self,
        destination_hash: &str,
        stamp: &AnnounceStamp,
        now: SystemTime,
    ) -> bool {
        self.announce_clocks
            .lock()
            .get(destination_hash)
            .and_then(AnnounceClock::offset)
            .is_some_and(|offset| {
                let age = unix_millis(now)
                    .saturating_sub(emitted_millis(stamp.emitted))
                    .saturating_sub(offset);
                (-CURRENT_EMISSION_MS..=CURRENT_EMISSION_MS).contains(&age)
            })
    }

    /// Whether `stamp` was emitted no later than the row's farewell, its `left_at` moved
    /// onto the instance's clock by the learnt offset, or taken as it stands without one.
    /// Such an announce was made before the instance left, however late a relay forwards
    /// it, so it says only where the instance was. A row not marked left never is. An
    /// emission is cut to whole seconds, so a return within the farewell's second reads
    /// as made before it and stays left until the next announce.
    pub(crate) fn emitted_before_left(
        &self,
        destination_hash: &str,
        stamp: &AnnounceStamp,
    ) -> bool {
        let Some(left_at) = self
            .inner
            .lock()
            .get(destination_hash)
            .and_then(|record| record.left_at)
        else {
            return false;
        };
        let offset = self
            .announce_clocks
            .lock()
            .get(destination_hash)
            .and_then(AnnounceClock::offset)
            .unwrap_or(0);
        emitted_millis(stamp.emitted) <= unix_millis(left_at).saturating_sub(offset)
    }

    /// Notes that a route to `destination_hash` was heard at `at` from a path response
    /// that may be a stored copy: the row does not age out for `PEER_TTL` after it.
    pub(crate) fn note_route_alive(&self, destination_hash: &str, at: SystemTime) {
        // Nested as `sweep` nests them, so a row swept or evicted meanwhile is never left noted.
        let peers = self.inner.lock();
        if peers.contains_key(destination_hash) {
            self.route_alive
                .lock()
                .insert(destination_hash.to_string(), at);
        }
    }

    /// Notes a fresh announce (`plain`) or path response for `destination_hash` received
    /// at `now`. A destination the table does not know is left unknown.
    pub(crate) fn note_stamp(
        &self,
        destination_hash: &str,
        stamp: AnnounceStamp,
        plain: bool,
        now: SystemTime,
    ) {
        let peers = self.inner.lock();
        if !peers.contains_key(destination_hash) {
            return;
        }
        let mut clocks = self.announce_clocks.lock();
        let clock = clocks
            .entry(destination_hash.to_string())
            .or_insert_with(|| AnnounceClock {
                latest_emitted: stamp.emitted,
                blobs: VecDeque::new(),
                offset_ms: None,
            });
        clock.latest_emitted = clock.latest_emitted.max(stamp.emitted);
        if !clock.blobs.contains(&stamp.blob) {
            clock.blobs.push_back(stamp.blob);
            if clock.blobs.len() > SEEN_ANNOUNCE_BLOBS {
                clock.blobs.pop_front();
            }
        }
        if plain {
            let offset = unix_millis(now).saturating_sub(emitted_millis(stamp.emitted));
            clock.offset_ms = Some(clock.offset_ms.map_or(offset, |held| held.min(offset)));
        }
    }

    /// Notes that `destination_hash` was heard over a live link at `now`. A destination
    /// the table does not know is left unknown.
    pub(crate) fn note_presence(&self, destination_hash: &str, now: SystemTime) {
        let peers = self.inner.lock();
        if peers.contains_key(destination_hash) {
            self.hear(destination_hash, now);
        }
    }

    /// Callers hold the row lock first, as `sweep` takes them, so a row swept meanwhile
    /// keeps no entry.
    fn hear(&self, destination_hash: &str, now: SystemTime) {
        let mut presence = self.presence.lock();
        let latest = presence.entry(destination_hash.to_string()).or_insert(now);
        *latest = (*latest).max(now);
    }

    /// A peer the table does not know is left unknown; nothing about it is worth
    /// remembering until it announces.
    pub(crate) fn mark_incompatible(&self, destination_hash: &str, found: u16) {
        let mut peers = self.inner.lock();
        let Some(record) = peers.get_mut(destination_hash) else {
            return;
        };
        record.compatibility = Compatibility::Incompatible { found };
        self.dirty.store(true, Ordering::Release);
    }

    /// Marks the row of `destination_hash` as one no link could be opened to, so listings
    /// read it `no route` and a request to it waits on no path request; a destination the
    /// table does not know is left unmarked.
    pub(crate) fn mark_link_failed(&self, destination_hash: &str) {
        // Nested as `sweep` nests them, so a row swept meanwhile is never left marked.
        let peers = self.inner.lock();
        if peers.contains_key(destination_hash) {
            self.link_failed.lock().insert(destination_hash.to_string());
        }
    }

    /// Lifts the mark `mark_link_failed` set, once a link to the peer came up.
    pub(crate) fn clear_link_failed(&self, destination_hash: &str) {
        self.link_failed.lock().remove(destination_hash);
    }

    /// Whether the last link attempt to `destination_hash` failed and the peer has
    /// neither linked nor announced since.
    pub(crate) fn link_failed(&self, destination_hash: &str) -> bool {
        self.link_failed.lock().contains(destination_hash)
    }

    /// Notes that `destination_hash` served this node a status card or a message in this
    /// run; a destination the table does not know is left unknown, and so is everything
    /// before `claim_served` named this node.
    pub(crate) fn mark_served(&self, destination_hash: &str) {
        let Some(own) = self.own_instance.lock().clone() else {
            return;
        };
        let mut peers = self.inner.lock();
        if let Some(record) = peers.get_mut(destination_hash)
            && record.served_instances.insert(own)
        {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Whether `destination_hash` served this node a status card or a message in this run
    /// or the previous one.
    pub(crate) fn served_recently(&self, destination_hash: &str) -> bool {
        if self.served_previous_run.lock().contains(destination_hash) {
            return true;
        }
        let Some(own) = self.own_instance.lock().clone() else {
            return false;
        };
        self.inner
            .lock()
            .get(destination_hash)
            .is_some_and(|record| record.served_instances.contains(&own))
    }

    /// Marks the row of `destination_hash` as having said it is leaving the mesh, at the
    /// farewell's time: its arrival for one over a live link, its stamp for one held at a
    /// propagation node. A farewell whose time is no later than the row's latest presence
    /// (its last announce, path response or request over a live link) is refused, since
    /// the instance has been heard since, and so is one for a destination the table does
    /// not know, and a repeat for a row already marked, which keeps the time of the first.
    /// A stamped farewell for a row with an announce time held this run is weighed on the
    /// sender's clock: against that announce's `emitted`, and against the latest presence
    /// here less the learnt clock offset; `last_seen`, this node's clock, plays no part.
    pub(crate) fn mark_left(&self, destination_hash: &str, time: FarewellTime) -> LeftMark {
        let mut peers = self.inner.lock();
        let Some(record) = peers.get_mut(destination_hash) else {
            return LeftMark::Unknown;
        };
        if record.left_at.is_some() {
            return LeftMark::AlreadyLeft;
        }
        let presence = self.presence.lock().get(destination_hash).copied();
        let at = time.at();
        let heard_since = match (time, self.announce_clocks.lock().get(destination_hash)) {
            (FarewellTime::Stamped(sent), Some(clock)) => clock.heard_since(sent, presence),
            _ => at <= presence.map_or(record.last_seen, |heard| heard.max(record.last_seen)),
        };
        if heard_since {
            return LeftMark::HeardSince;
        }
        record.left_at = Some(at);
        self.dirty.store(true, Ordering::Release);
        LeftMark::Marked
    }

    /// Lifts the mark `mark_left` set, once the instance was heard from over a live link:
    /// it is back as surely as if it had announced. `last_seen` stays the announce's. `true`
    /// when the row was marked.
    pub(crate) fn clear_left(&self, destination_hash: &str) -> bool {
        let mut peers = self.inner.lock();
        let Some(record) = peers.get_mut(destination_hash) else {
            return false;
        };
        if record.left_at.take().is_none() {
            return false;
        }
        self.dirty.store(true, Ordering::Release);
        true
    }

    pub(crate) fn sweep(&self, now: SystemTime) -> Vec<String> {
        let mut peers = self.inner.lock();
        let mut route_alive = self.route_alive.lock();
        let expired: Vec<String> = peers
            .values()
            .filter(|record| {
                is_expired(record, now)
                    && route_alive
                        .get(&record.destination_hash)
                        .is_none_or(|at| now.duration_since(*at).unwrap_or_default() >= PEER_TTL)
            })
            .map(|record| record.destination_hash.clone())
            .collect();
        let mut link_failed = self.link_failed.lock();
        let mut presence = self.presence.lock();
        let mut announce_clocks = self.announce_clocks.lock();
        let mut removed = self.removed.lock();
        for hash in &expired {
            peers.remove(hash);
            link_failed.remove(hash);
            presence.remove(hash);
            announce_clocks.remove(hash);
            route_alive.remove(hash);
            removed.insert(hash.clone(), now);
        }
        removed.retain(|_, at| now.duration_since(*at).unwrap_or_default() < PEER_TTL);
        if !expired.is_empty() {
            self.dirty.store(true, Ordering::Release);
        }
        expired
    }

    pub(crate) fn snapshot(&self) -> Vec<PeerRecord> {
        self.inner.lock().values().cloned().collect()
    }

    /// Exact-key lookup; keys are the lower-hex the transport's to_hex_string produces.
    pub(crate) fn get(&self, destination_hash: &str) -> Option<PeerRecord> {
        self.inner.lock().get(destination_hash).cloned()
    }

    /// Writes the table only if it changed since the last write, as `persist` says. The
    /// flag is cleared before the snapshot is taken so a change that lands mid-write is
    /// not lost, and restored on failure so the next call retries.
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

    /// Writes the table under the table's lock, merged with the file as it is now, which
    /// every session on the cache dir shares. A row this node holds is written as held,
    /// unless the file's row for that destination has a strictly later `last_seen`; then
    /// the file's row is written. `last_seen` alone orders the two, so a change that
    /// does not move it, such as `left_at` or a compatibility verdict, is decided by
    /// whichever session writes. A row only on the disk is not adopted into memory; it
    /// is written back unless it is expired or this node swept or evicted that
    /// destination at or after the row's `last_seen`. Either way each row keeps the
    /// served marks other nodes on the cache dir wrote for it and this node's own mark as
    /// held in memory, never this node's mark read back from the disk, since
    /// `claim_served` cleared it on purpose. Past `PEER_TABLE_MAX_ENTRIES` rows, rows only
    /// on the disk are left out first, the least recently seen first, so a session never
    /// writes out a row it holds. A file this build cannot read holds nothing to merge
    /// and is replaced, but for one of another readable version, which is refused and
    /// left as it is.
    fn persist(&self) -> Result<()> {
        let _held = acquire_mesh_lock(
            &self.path.with_added_extension("lock"),
            "mesh table of heard sessions",
            EXCLUSIVE_LOCK_WAIT,
        )?;
        let on_disk = match fs::read(&self.path).map(|bytes| parse_peer_file(&bytes)) {
            Ok(Ok(records)) => records,
            Ok(Err(PeerFileParse::Version(found))) => {
                bail!(PEER_TABLE_STORE.version_refusal(&self.path, None, found))
            }
            Ok(Err(PeerFileParse::Corrupt(_))) | Err(_) => Vec::new(),
        };
        let now = SystemTime::now();
        // Rows before removals, so a sweep or eviction in between cannot let the disk's copy back.
        let held = self.inner.lock().clone();
        let removed = {
            let mut removed = self.removed.lock();
            removed.retain(|_, at| now.duration_since(*at).unwrap_or_default() < PEER_TTL);
            removed.clone()
        };
        let mut rows = held.clone();
        let mut marks_on_disk: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for mut record in on_disk {
            let hash = record.destination_hash.clone();
            let written = match held.get(&hash) {
                Some(mine) => record.last_seen > mine.last_seen,
                None => {
                    !is_expired(&record, now)
                        && removed.get(&hash).is_none_or(|at| record.last_seen > *at)
                }
            };
            marks_on_disk.insert(hash.clone(), std::mem::take(&mut record.served_instances));
            if written {
                rows.insert(hash, record);
            }
        }
        let own = self.own_instance.lock().clone();
        let mut peers: Vec<PeerRecord> = rows
            .into_values()
            .map(|mut record| {
                let mut served = marks_on_disk
                    .remove(&record.destination_hash)
                    .unwrap_or_default();
                // Before `claim_served` this node marks nothing, so the disk's marks are
                // the whole truth.
                if let Some(own) = &own {
                    served.remove(own);
                    if held
                        .get(&record.destination_hash)
                        .is_some_and(|mine| mine.served_instances.contains(own))
                    {
                        served.insert(own.clone());
                    }
                }
                record.served_instances = served;
                record
            })
            .collect();
        if peers.len() > PEER_TABLE_MAX_ENTRIES {
            peers.sort_by_key(|record| {
                (
                    !held.contains_key(&record.destination_hash),
                    std::cmp::Reverse(record.last_seen),
                )
            });
            peers.truncate(PEER_TABLE_MAX_ENTRIES);
            peers.sort_by(|a, b| a.destination_hash.cmp(&b.destination_hash));
        }
        let file = PeerTableFile {
            version: PEER_TABLE_VERSION,
            peers,
        };
        let json = serde_json::to_vec_pretty(&file)
            .context("Failed to serialize the mesh table of heard sessions")?;
        write_atomically(&self.path, &json)
    }
}

enum PeerFileParse {
    Version(u64),
    Corrupt(String),
}

/// `Version` for a table the caller refuses; `Corrupt` for one it sets aside or replaces.
fn parse_peer_file(bytes: &[u8]) -> Result<Vec<PeerRecord>, PeerFileParse> {
    let file: PeerTableFile = PEER_TABLE_STORE
        .decode_versioned(bytes, Format::Json)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                PeerFileParse::Corrupt(PEER_TABLE_STORE.unversioned_cause_with(&err))
            }
            Undecoded::Version(found) => PeerFileParse::Version(found),
            Undecoded::Malformed(err) => {
                PeerFileParse::Corrupt(PEER_TABLE_STORE.not_this_version(&err))
            }
        })?;
    Ok(file.peers)
}

/// Warns about a peer table that cannot be used, renames it to `<path>.corrupt` (replacing
/// any earlier one) and returns the empty record list the node starts with. A failed rename
/// is only warned about; the file is cache and nothing downstream depends on the move.
fn set_aside_corrupt(path: &Path, what_happened: String) -> Vec<PeerRecord> {
    let aside = path.with_extension("json.corrupt");
    warn!(
        "Mesh peer table '{}' {}. Starting with an empty peer table; peers re-appear as they announce. The file is kept at '{}'.",
        path.display(),
        redact_hashes(&what_happened),
        aside.display()
    );
    if let Err(err) = fs::rename(path, &aside) {
        warn!(
            "Failed to move the unusable mesh peer table '{}' to '{}': {}",
            path.display(),
            aside.display(),
            redact_hashes(&err.to_string())
        );
    }
    Vec::new()
}

fn is_expired(record: &PeerRecord, now: SystemTime) -> bool {
    // A `last_seen` in the future (clock stepped back) reads as just seen, not as expired.
    now.duration_since(record.last_seen).unwrap_or_default() >= PEER_TTL
}

impl InstancePresence for PeerTable {
    fn heard_rows(&self, name_hash: &str, now: SystemTime) -> Vec<PresenceRow> {
        let inner = self.inner.lock();
        let mut rows: Vec<PresenceRow> = inner
            .values()
            .filter(|peer| peer.name_hash == name_hash && !is_expired(peer, now))
            .map(|peer| PresenceRow {
                destination_hash: peer.destination_hash.clone(),
                identity_hash: peer.identity_hash.clone(),
                first_seen: peer.first_seen,
            })
            .collect();
        rows.sort_by(|a, b| {
            a.first_seen
                .cmp(&b.first_seen)
                .then_with(|| a.destination_hash.cmp(&b.destination_hash))
        });
        rows
    }
}

#[cfg(test)]
mod public_key_tests {
    use super::super::test_support::{TempDir, announced_as, t_epoch};
    use super::*;
    use crate::mesh::protocol::MESH_PROTOCOL_VERSION;
    use crate::testing::{debug_snapshot, install_log_collector};
    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;

    /// A sighting whose hashes and key derive from a real identity, as an announce's do,
    /// and that key. The hashes come from the transport derivation, not from the helper
    /// under test.
    fn keyed_sighting() -> (PeerSighting, String) {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let key = identity.as_identity().to_hex_string();
        let peer = announced_as(identity, "instance");
        let sighting = PeerSighting {
            destination_hash: peer.destination_hash,
            identity_hash: peer.identity_hash,
            name_hash: peer.name_hash,
            public_key: Some(key.clone()),
            display_name: Some("Ada".to_string()),
            protocol_version: MESH_PROTOCOL_VERSION,
            hops: 1,
        };
        (sighting, key)
    }

    fn path_in(tmp: &TempDir) -> PathBuf {
        tmp.path.join("mesh").join("peers.json")
    }

    #[test]
    fn a_stored_key_round_trips_and_rebuilds_the_announced_destination() {
        let tmp = TempDir::new("peers-key-round-trip");
        let t0 = t_epoch(1_000);
        let table = PeerTable::load(path_in(&tmp), t0).unwrap();
        let (sighting, key) = keyed_sighting();
        let destination = sighting.destination_hash.clone();
        table.observe(sighting, t0);
        table.persist_if_dirty().unwrap();

        let row = PeerTable::load(path_in(&tmp), t0)
            .unwrap()
            .get(&destination)
            .unwrap();

        assert_eq!(row.public_key.as_deref(), Some(key.as_str()));
        let desc = row
            .verified_destination()
            .expect("an announced key verifies");
        assert_eq!(desc.address_hash.to_hex_string(), destination);
        assert_eq!(desc.identity.to_hex_string(), key);
    }

    /// A key that does not derive the row's identity hash, or with its name hash the
    /// row's destination, is not used, and neither is text that is not a key.
    #[test]
    fn a_tampered_key_is_not_used() {
        install_log_collector();
        let (sighting, key) = keyed_sighting();
        let (_, other_key) = keyed_sighting();
        let row = PeerRecord {
            destination_hash: sighting.destination_hash.clone(),
            identity_hash: sighting.identity_hash.clone(),
            name_hash: sighting.name_hash.clone(),
            public_key: Some(key.clone()),
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
            compatibility: Compatibility::Compatible,
            hops: 1,
            first_seen: SystemTime::UNIX_EPOCH,
            last_seen: SystemTime::UNIX_EPOCH,
            left_at: None,
            served_instances: BTreeSet::new(),
        };
        assert!(row.verified_destination().is_some());

        let swapped = PeerRecord {
            public_key: Some(other_key),
            ..row.clone()
        };
        assert!(swapped.verified_destination().is_none());
        let wrong_name = PeerRecord {
            name_hash: "ab".repeat(NAME_HASH_LEN),
            ..row.clone()
        };
        assert!(wrong_name.verified_destination().is_none());
        let garbage = PeerRecord {
            public_key: Some("\u{e9}".repeat(64)),
            ..row.clone()
        };
        assert!(garbage.verified_destination().is_none());

        let expected = format!(
            "Mesh peer {} has a stored public key that does not derive its identity hash; it is not used",
            short(&row.destination_hash)
        );
        assert!(
            debug_snapshot().iter().any(|line| line == &expected),
            "no debug line {expected:?}"
        );
    }

    #[test]
    fn a_row_that_follows_a_new_identity_drops_the_old_key() {
        let tmp = TempDir::new("peers-key-rebound");
        let t0 = t_epoch(1_000);
        let table = PeerTable::load(path_in(&tmp), t0).unwrap();
        let (sighting, _) = keyed_sighting();
        let destination = sighting.destination_hash.clone();
        table.observe(sighting, t0);

        let (mut rebound, _) = keyed_sighting();
        rebound.destination_hash = destination.clone();
        rebound.public_key = None;
        table.observe(rebound, t0 + Duration::from_secs(1));

        assert_eq!(table.get(&destination).unwrap().public_key, None);
    }

    #[test]
    fn a_sighting_without_a_key_keeps_the_key_of_an_unchanged_identity() {
        let tmp = TempDir::new("peers-key-kept");
        let t0 = t_epoch(1_000);
        let table = PeerTable::load(path_in(&tmp), t0).unwrap();
        let (sighting, key) = keyed_sighting();
        let destination = sighting.destination_hash.clone();
        let keyless = PeerSighting {
            destination_hash: sighting.destination_hash.clone(),
            identity_hash: sighting.identity_hash.clone(),
            name_hash: sighting.name_hash.clone(),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
            hops: 2,
        };
        table.observe(sighting, t0);

        assert!(table.refresh_route(keyless, t0));

        assert_eq!(
            table.get(&destination).unwrap().public_key.as_deref(),
            Some(key.as_str())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{TempDir, siblings_of, t_epoch, warning_naming};
    use super::*;
    use crate::mesh::protocol::MESH_PROTOCOL_VERSION;
    use crate::testing::{install_log_collector, warn_snapshot};

    fn sighting(hash: &str, name: Option<&str>) -> PeerSighting {
        PeerSighting {
            destination_hash: hash.to_string(),
            identity_hash: format!("id-{hash}"),
            name_hash: format!("name-{hash}"),
            public_key: None,
            display_name: name.map(str::to_string),
            protocol_version: 1,
            hops: 2,
        }
    }

    fn table(tag: &str) -> (PeerTable, TempDir) {
        let tmp = TempDir::new(tag);
        let table =
            PeerTable::load(tmp.path.join("mesh").join("peers.json"), SystemTime::now()).unwrap();
        (table, tmp)
    }

    fn hashes(table: &PeerTable) -> Vec<String> {
        table
            .snapshot()
            .into_iter()
            .map(|record| record.destination_hash)
            .collect()
    }

    fn record(destination: &str, protocol_version: u16, at: SystemTime) -> PeerRecord {
        PeerRecord {
            destination_hash: destination.to_string(),
            identity_hash: format!("id-{destination}"),
            name_hash: format!("name-{destination}"),
            public_key: None,
            display_name: None,
            protocol_version,
            compatibility: Compatibility::Compatible,
            hops: 1,
            first_seen: at,
            last_seen: at,
            left_at: None,
            served_instances: BTreeSet::new(),
        }
    }

    /// The file as this build writes it, as JSON to edit before writing.
    fn file_of(peers: Vec<PeerRecord>) -> serde_json::Value {
        serde_json::to_value(PeerTableFile {
            version: PEER_TABLE_VERSION,
            peers,
        })
        .unwrap()
    }

    /// A stale row is superseded by another heard row of the same identity at a different
    /// destination, seen later, under the same name when both have one. A row of a
    /// different identity, an older row, the row itself, or a row under a different name
    /// never supersedes; a nameless row on either side does. With several candidates
    /// the most recently heard wins. A row that is not stale has no successor whatever
    /// else was heard: two live instances under one identity are both current.
    #[test]
    fn a_rows_successor_is_the_newest_later_sighting_of_its_identity_elsewhere() {
        let named = |destination: &str, identity: &str, name: Option<&str>, at| PeerRecord {
            identity_hash: identity.to_string(),
            display_name: name.map(str::to_string),
            ..record(destination, MESH_PROTOCOL_VERSION, at)
        };
        let old = named("a", "x", Some("bob"), t_epoch(1_000));
        let newer = named("b", "x", Some("bob"), t_epoch(1_005));
        let newest = named("c", "x", Some("bob"), t_epoch(1_010));
        let renamed = named("d", "x", Some("carol"), t_epoch(1_020));
        let nameless = named("e", "x", None, t_epoch(1_030));
        let stranger = named("f", "y", Some("bob"), t_epoch(1_040));
        let earlier = named("g", "x", Some("bob"), t_epoch(900));
        let now = t_epoch(1_000) + PEER_STALE_AFTER;

        assert!(
            old.successor_in([&old], now).is_none(),
            "a row is not its own successor"
        );
        assert!(old.successor_in([&earlier], now).is_none());
        assert!(old.successor_in([&stranger], now).is_none());
        assert!(old.successor_in([&renamed], now).is_none());
        assert_eq!(old.successor_in([&newer], now), Some(&newer));
        assert_eq!(
            old.successor_in([&old, &newer, &newest, &renamed, &stranger, &earlier], now),
            Some(&newest)
        );
        assert!(newest.successor_in([&old, &newer], now).is_none());
        assert_eq!(
            old.successor_in([&nameless], now),
            Some(&nameless),
            "a row without a name cannot disagree with one"
        );
        assert_eq!(
            nameless.successor_in([&renamed], now + Duration::from_secs(30)),
            None,
            "renamed was heard earlier"
        );
        assert_eq!(
            named("h", "x", None, t_epoch(1_000)).successor_in([&renamed], now),
            Some(&renamed)
        );
        assert_eq!(
            named("i", "x", None, t_epoch(1_000)).successor_in([&renamed, &nameless], now),
            Some(&nameless)
        );

        assert!(
            old.successor_in([&newer, &newest], now - Duration::from_secs(1))
                .is_none(),
            "one second short of stale, old is a live instance beside newer and newest"
        );
        assert!(
            newer.successor_in([&newest], now).is_none(),
            "newer is not stale at this now, so newest is a second live instance"
        );
    }

    #[test]
    fn ttl_is_three_heartbeats() {
        assert_eq!(PEER_TTL, Duration::from_secs(10980));
        assert_eq!(PEER_TABLE_MAX_ENTRIES, 1024);
    }

    /// A failed link marks a known row until a link comes up, its next announce or its
    /// age-out; a destination the table does not know is never marked, and nothing of the
    /// mark reaches the file.
    #[test]
    fn a_failed_link_marks_the_row_until_a_link_or_an_announce() {
        let (table, tmp) = table("peers-link-failed");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        table.observe(sighting("aa", None), t0);

        table.mark_link_failed("unknown");
        assert!(!table.link_failed("unknown"));

        table.mark_link_failed("aa");
        assert!(table.link_failed("aa"));
        table.persist_if_dirty().unwrap();
        let reloaded = PeerTable::load(tmp.path.join("mesh").join("peers.json"), t0).unwrap();
        assert!(reloaded.get("aa").is_some());
        assert!(
            !reloaded.link_failed("aa"),
            "the mark is held in memory only"
        );
        table.clear_link_failed("aa");
        assert!(!table.link_failed("aa"));

        table.mark_link_failed("aa");
        table.observe(sighting("aa", None), t0 + Duration::from_secs(60));
        assert!(
            !table.link_failed("aa"),
            "the next announce clears the mark"
        );

        table.mark_link_failed("aa");
        assert_eq!(table.sweep(t0 + Duration::from_secs(60) + PEER_TTL), ["aa"]);
        table.observe(sighting("aa", None), t0 + PEER_TTL * 2);
        assert!(
            !table.link_failed("aa"),
            "an aged-out row takes its mark with it"
        );
    }

    /// A farewell marks a known row at its receive time and the mark is written to the
    /// file; a farewell received before the row's latest announce is ignored, as is one
    /// for a destination the table does not know; the next announce clears the mark. A
    /// row with no mark writes no `left_at`, so a table written before the field existed
    /// reads the same.
    #[test]
    fn a_farewell_marks_the_row_left_until_its_next_announce_and_a_stale_one_is_ignored() {
        let (table, tmp) = table("peers-left");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        table.observe(sighting("aa", None), t0);
        table.persist_if_dirty().unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(
            written["peers"][0].get("left_at").is_none(),
            "an unmarked row writes no left_at: {written}"
        );

        assert_eq!(
            table.mark_left("unknown", FarewellTime::Stamped(t0)),
            LeftMark::Unknown
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(t0 - Duration::from_secs(1))),
            LeftMark::HeardSince,
            "a farewell received before the latest announce is ignored"
        );
        assert_eq!(table.get("aa").unwrap().left_at, None);

        let left = t0 + Duration::from_secs(5);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(left)),
            LeftMark::Marked
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(left + Duration::from_secs(1))),
            LeftMark::AlreadyLeft,
            "a repeated farewell is ignored"
        );
        let row = table.get("aa").unwrap();
        assert_eq!(row.left_at, Some(left), "the first farewell's time is kept");
        assert_eq!(row.last_seen, t0, "a farewell is not an announce");
        table.persist_if_dirty().unwrap();
        let reloaded = PeerTable::load(path.clone(), left).unwrap();
        assert_eq!(reloaded.get("aa").unwrap().left_at, Some(left));

        table.observe(sighting("aa", None), left + Duration::from_secs(60));
        assert_eq!(
            table.get("aa").unwrap().left_at,
            None,
            "the next announce clears the mark"
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(left)),
            LeftMark::HeardSince,
            "the farewell is older than the announce that followed it"
        );
    }

    /// Traffic over a live link lifts the mark once and leaves `last_seen` to announces; a
    /// row with no mark, or no row, reports nothing lifted. The lifted mark is persisted.
    #[test]
    fn traffic_over_a_link_lifts_the_left_mark_once_and_keeps_last_seen() {
        let (table, tmp) = table("peers-left-cleared");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        table.observe(sighting("aa", None), t0);
        assert!(
            !table.clear_left("aa"),
            "an unmarked row has nothing to lift"
        );
        assert!(!table.clear_left("unknown"));
        let left = t0 + Duration::from_secs(5);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(left)),
            LeftMark::Marked
        );
        table.persist_if_dirty().unwrap();

        assert!(table.clear_left("aa"));
        assert!(!table.clear_left("aa"), "the mark lifts once");
        let row = table.get("aa").unwrap();
        assert_eq!(row.left_at, None);
        assert_eq!(row.last_seen, t0, "traffic is not an announce");
        table.persist_if_dirty().unwrap();
        let reloaded = PeerTable::load(path, left).unwrap();
        assert_eq!(reloaded.get("aa").unwrap().left_at, None);
    }

    /// A farewell sent after the row's latest presence marks it at the time it was sent;
    /// one sent at or before a later announce, path response or request over a live link
    /// is refused and leaves the row live. A repeat keeps the first time.
    #[test]
    fn a_farewell_counts_only_when_sent_after_the_latest_presence() {
        let (table, _tmp) = table("peers-left-presence");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |secs| t0 + Duration::from_secs(secs);
        table.observe(sighting("aa", None), t0);

        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(1))),
            LeftMark::Marked
        );
        assert_eq!(table.get("aa").unwrap().left_at, Some(at(1)));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(2))),
            LeftMark::AlreadyLeft
        );
        assert_eq!(
            table.get("aa").unwrap().left_at,
            Some(at(1)),
            "a repeat keeps the first time"
        );

        table.observe(sighting("aa", None), at(10));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(10))),
            LeftMark::HeardSince,
            "a farewell sent as the instance announced is not later than the announce"
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(9))),
            LeftMark::HeardSince
        );

        assert!(table.refresh_route(sighting("aa", None), at(20)));
        assert_eq!(table.get("aa").unwrap().last_seen, at(10));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(15))),
            LeftMark::HeardSince,
            "a farewell sent before a later path response is refused"
        );

        table.note_presence("aa", at(30));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(25))),
            LeftMark::HeardSince,
            "a farewell sent before a later request over a live link is refused"
        );
        table.note_presence("aa", at(28));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(29))),
            LeftMark::HeardSince,
            "an older presence does not move the latest back"
        );
        assert_eq!(table.get("aa").unwrap().left_at, None);

        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(31))),
            LeftMark::Marked
        );
        assert_eq!(table.get("aa").unwrap().left_at, Some(at(31)));
    }

    /// A farewell that came over a link is ordered by when it arrived, strictly after the
    /// latest presence, and marks the row at that arrival.
    #[test]
    fn a_direct_farewell_is_ordered_by_its_arrival_not_its_stamp() {
        let (table, _tmp) = table("peers-left-arrived");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |secs| t0 + Duration::from_secs(secs);
        table.observe(sighting("aa", None), t0);
        table.note_presence("aa", at(10));

        assert_eq!(
            table.mark_left("aa", FarewellTime::Arrived(at(10))),
            LeftMark::HeardSince,
            "a farewell arriving as the request did is not later than it"
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Arrived(at(12))),
            LeftMark::Marked
        );
        assert_eq!(table.get("aa").unwrap().left_at, Some(at(12)));
    }

    fn stamp(emitted: SystemTime, tag: u8) -> AnnounceStamp {
        let emitted = emitted
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        AnnounceStamp {
            emitted,
            blob: [tag; 10],
        }
    }

    /// An announce from an instance whose clock runs an hour behind, heard here at `heard`:
    /// filed, then its stamp noted, as the announce receiver does.
    fn hear_behind(table: &PeerTable, heard: SystemTime, tag: u8) -> AnnounceStamp {
        let stamp = stamp(heard - Duration::from_secs(3600), tag);
        assert!(!table.is_replay("aa", &stamp));
        table.observe(sighting("aa", None), heard);
        table.note_stamp("aa", stamp, true, heard);
        stamp
    }

    /// With an offset of about an hour learnt, a path response emitted ten seconds
    /// before now on this node's clock is current, eleven seconds before is not, and one
    /// eleven seconds ahead is not either: the bound holds on both sides.
    #[test]
    fn a_current_emission_is_bounded_on_both_sides() {
        let (table, _tmp) = table("peers-current-bounds");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        hear_behind(&table, t0, 1);
        let now = t0 + Duration::from_secs(100);
        // The learnt offset is the hour less the second an emission may have lost.
        let on_their_clock = |at: SystemTime| at - Duration::from_secs(3599);
        let current = |ahead: i64, tag| {
            let at = if ahead >= 0 {
                now + Duration::from_secs(ahead.unsigned_abs())
            } else {
                now - Duration::from_secs(ahead.unsigned_abs())
            };
            table.emission_is_current("aa", &stamp(on_their_clock(at), tag), now)
        };
        assert!(current(0, 2));
        assert!(current(-10, 3), "10 s behind");
        assert!(!current(-11, 4), "11 s behind");
        assert!(current(10, 5), "10 s ahead");
        assert!(!current(11, 6), "11 s ahead");
    }

    /// A path response that is not current only follows the route: a row already marked
    /// left keeps its mark and its `last_seen`.
    #[test]
    fn following_a_route_keeps_the_left_mark_and_last_seen() {
        let (table, _tmp) = table("peers-follow-left");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        hear_behind(&table, t0, 1);
        let left = t0 + Duration::from_secs(60);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Arrived(left)),
            LeftMark::Marked
        );
        let before = table.get("aa").unwrap();
        assert!(table.follow_route(sighting("aa", Some("Renamed"))));
        table.note_route_alive("aa", t0 + Duration::from_secs(120));
        let after = table.get("aa").unwrap();
        assert_eq!(after.left_at, Some(left));
        assert_eq!(after.last_seen, before.last_seen);
    }

    /// After a restart no offset is learnt, so a path response is not current; its
    /// emission still counts against a fetched farewell sent before it.
    #[test]
    fn a_farewell_stamped_before_a_not_current_path_response_was_heard_since() {
        let (table, _tmp) = table("peers-restart-path-response");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        table.observe(sighting("aa", None), t0);
        let emitted = t0 + Duration::from_secs(30);
        let response = stamp(emitted, 7);
        assert!(!table.emission_is_current("aa", &response, emitted));
        table.note_stamp("aa", response, false, emitted);
        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(emitted - Duration::from_secs(1))
            ),
            LeftMark::HeardSince
        );
    }

    /// A row heard only through path responses that may be stored copies is not aged
    /// out while they keep coming, and is once they stop; a fetched farewell after such
    /// a response is still applied, as the response is no presence.
    #[test]
    fn a_row_kept_alive_by_path_responses_is_not_swept_and_still_takes_a_farewell() {
        let (table, _tmp) = table("peers-route-alive");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let emitted = hear_behind(&table, t0, 1).emitted;
        let late = t0 + PEER_TTL - Duration::from_secs(60);
        table.note_route_alive("aa", late);
        assert!(table.sweep(t0 + PEER_TTL).is_empty(), "kept by the route");
        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(SystemTime::UNIX_EPOCH + Duration::from_secs(emitted + 10))
            ),
            LeftMark::Marked,
            "the stored-copy response is no presence"
        );
        assert!(table.clear_left("aa"));
        assert_eq!(table.sweep(late + PEER_TTL), ["aa"]);
        table.note_route_alive("unknown", t0);
        assert!(table.get("unknown").is_none());
    }

    /// A direct farewell keeps its arrival time once an announce time is held, even from
    /// a sender whose clock runs an hour behind: it is weighed on this node's clock, where
    /// the same time, stamped, is weighed on the sender's.
    #[test]
    fn a_direct_farewell_stays_on_its_arrival_with_an_announce_time_held() {
        let (table, _tmp) = table("peers-left-arrived-clock");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let at = |secs| t0 + Duration::from_secs(secs);
        hear_behind(&table, t0, 1);
        table.note_presence("aa", at(10));

        assert_eq!(
            table.mark_left("aa", FarewellTime::Arrived(at(10))),
            LeftMark::HeardSince,
            "a farewell arriving as the request did is not later than it"
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(at(10))),
            LeftMark::Marked,
            "stamped, the same time is an hour after the request on the sender's clock"
        );
        assert!(table.clear_left("aa"));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Arrived(at(12))),
            LeftMark::Marked
        );
        assert_eq!(table.get("aa").unwrap().left_at, Some(at(12)));
    }

    /// A fetched farewell is weighed on the sender's clock once an announce time is held:
    /// sent ten seconds after the sender's last announce it counts, though this node heard
    /// that announce an hour later by its own clock; sent at or before it, it does not.
    #[test]
    fn a_fetched_farewell_is_ordered_against_the_senders_own_announce_time() {
        let (table, _tmp) = table("peers-left-emitted");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let emitted = hear_behind(&table, t0, 1).emitted;
        let sender = |secs: i64| {
            SystemTime::UNIX_EPOCH + Duration::from_secs(emitted.checked_add_signed(secs).unwrap())
        };

        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(sender(0))),
            LeftMark::HeardSince,
            "a farewell sent as the sender announced is not later than the announce"
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(sender(-5))),
            LeftMark::HeardSince
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(sender(10))),
            LeftMark::Marked,
            "this node's later last_seen is on another clock"
        );
        assert_eq!(table.get("aa").unwrap().left_at, Some(sender(10)));
    }

    /// A request over a live link is moved onto the sender's clock by the offset its
    /// announces taught, so a fetched farewell sent before that request is refused.
    #[test]
    fn a_fetched_farewell_sent_before_a_link_request_is_refused_by_the_learnt_offset() {
        let (table, _tmp) = table("peers-left-offset");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let behind = |at: SystemTime| at - Duration::from_secs(3600);
        hear_behind(&table, t0, 1);
        table.note_presence("aa", t0 + Duration::from_secs(100));

        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(behind(t0 + Duration::from_secs(50)))
            ),
            LeftMark::HeardSince,
            "the request came after this farewell on the sender's clock"
        );
        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(behind(t0 + Duration::from_secs(110)))
            ),
            LeftMark::Marked
        );
    }

    /// An announce's time drops its part second, so an offset that small reads as clocks
    /// that agree: a farewell sent just before a request over a live link is refused.
    #[test]
    fn a_sub_second_offset_reads_as_clocks_that_agree() {
        let (table, _tmp) = table("peers-left-agreeing");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let heard = t0 + Duration::from_millis(300);
        table.observe(sighting("aa", None), heard);
        table.note_stamp("aa", stamp(t0, 1), true, heard);
        table.note_presence("aa", t0 + Duration::from_secs(10));

        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(t0 + Duration::from_millis(9_950))
            ),
            LeftMark::HeardSince
        );
        assert_eq!(
            table.mark_left(
                "aa",
                FarewellTime::Stamped(t0 + Duration::from_millis(10_050))
            ),
            LeftMark::Marked
        );
    }

    /// With no announce time held this run, as after a restart, a fetched farewell keeps
    /// the rule on this node's clock.
    #[test]
    fn a_fetched_farewell_without_an_announce_time_keeps_the_local_rule() {
        let (table, _tmp) = table("peers-left-no-emitted");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        table.observe(sighting("aa", None), t0);
        table.note_stamp("unknown", stamp(t0, 1), true, t0);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(t0 - Duration::from_secs(3590))),
            LeftMark::HeardSince
        );
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(t0 + Duration::from_secs(1))),
            LeftMark::Marked
        );
    }

    /// A replay, the same blob again or an older emission under a new one, is not
    /// presence: it leaves the mark, `last_seen` and the latest presence alone. A fresh
    /// stamp lifts the mark. A destination first heard is never a replay.
    #[test]
    fn a_replayed_announce_neither_lifts_the_mark_nor_counts_as_presence() {
        let (table, _tmp) = table("peers-left-replay");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let first = stamp(t0, 1);
        assert!(!table.is_replay("aa", &first), "a first sighting is fresh");
        table.observe(sighting("aa", None), t0);
        table.note_stamp("aa", first, true, t0);
        let newer = stamp(t0 + Duration::from_secs(20), 2);
        table.observe(sighting("aa", None), t0 + Duration::from_secs(20));
        table.note_stamp("aa", newer, true, t0 + Duration::from_secs(20));
        let left = t0 + Duration::from_secs(30);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(left)),
            LeftMark::Marked
        );

        assert!(table.is_replay("aa", &newer), "the same blob is a replay");
        let older_copy = stamp(t0 + Duration::from_secs(10), 3);
        assert!(
            table.is_replay("aa", &older_copy),
            "an emission older than the newest held is a replay"
        );
        let mut moved = sighting("aa", None);
        moved.hops = 5;
        assert!(table.follow_route(moved));
        let row = table.get("aa").unwrap();
        assert_eq!(row.left_at, Some(left), "a replay does not lift the mark");
        assert_eq!(row.last_seen, t0 + Duration::from_secs(20));
        assert_eq!(row.hops, 5, "a replay still says where the instance was");
        assert!(table.clear_left("aa"));
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(t0 + Duration::from_secs(25))),
            LeftMark::Marked,
            "a replay records no presence"
        );

        let fresh = stamp(t0 + Duration::from_secs(40), 4);
        assert!(!table.is_replay("aa", &fresh));
        table.observe(sighting("aa", None), t0 + Duration::from_secs(40));
        table.note_stamp("aa", fresh, true, t0 + Duration::from_secs(40));
        assert_eq!(table.get("aa").unwrap().left_at, None, "a fresh one does");
    }

    /// The announce times go with the row: a swept or evicted row's next sighting is
    /// a first one, never a replay.
    #[test]
    fn announce_times_are_swept_with_their_rows() {
        let (table, _tmp) = table("peers-emitted-swept");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let heard = stamp(t0, 1);
        table.observe(sighting("aa", None), t0);
        table.note_stamp("aa", heard, true, t0);
        assert!(table.is_replay("aa", &heard));
        table.sweep(t0 + PEER_TTL);
        assert!(!table.is_replay("aa", &heard));
    }

    /// Presence is kept for rows only, and a swept row takes its presence with it, so a
    /// later row under the same hash starts from its own announce.
    #[test]
    fn presence_is_kept_for_known_rows_and_swept_with_them() {
        let (table, _tmp) = table("peers-presence-swept");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        table.note_presence("unknown", t0);
        table.observe(sighting("unknown", None), t0 - Duration::from_secs(5));
        assert_eq!(
            table.mark_left(
                "unknown",
                FarewellTime::Stamped(t0 - Duration::from_secs(1))
            ),
            LeftMark::Marked,
            "presence noted before the row existed is not kept"
        );

        table.observe(sighting("aa", None), t0);
        table.note_presence("aa", t0 + PEER_TTL + Duration::from_secs(60));
        table.sweep(t0 + PEER_TTL);
        assert!(table.get("aa").is_none());
        let later = t0 + PEER_TTL + Duration::from_secs(1);
        table.observe(sighting("aa", None), later);
        assert_eq!(
            table.mark_left("aa", FarewellTime::Stamped(later + Duration::from_secs(1))),
            LeftMark::Marked
        );
    }

    #[test]
    fn stale_is_two_heartbeats_and_never_for_a_future_sighting() {
        let (table, _tmp) = table("peers-stale");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        table.observe(sighting("a", None), seen);
        let record = table.get("a").unwrap();

        assert!(!record.is_stale(seen + PEER_STALE_AFTER - Duration::from_secs(1)));
        assert!(record.is_stale(seen + PEER_STALE_AFTER));
        assert!(record.is_stale(seen + PEER_TTL));
        assert!(!record.is_stale(seen - Duration::from_secs(60)));
    }

    #[test]
    fn observe_adds_then_refreshes_keeping_first_seen() {
        let (table, _tmp) = table("peers-observe");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let t1 = t0 + Duration::from_secs(60);

        assert_eq!(
            table.observe(sighting("aa", Some("Alex")), t0),
            PeerChange::Added
        );
        assert_eq!(
            table.observe(sighting("aa", Some("Alexandra")), t1),
            PeerChange::Refreshed
        );

        let peers = table.snapshot();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].display_name.as_deref(), Some("Alexandra"));
        assert_eq!(peers[0].first_seen, t0);
        assert_eq!(peers[0].last_seen, t1);
        assert_eq!(peers[0].identity_hash, "id-aa");
        assert_eq!(peers[0].name_hash, "name-aa");
        assert_eq!(peers[0].hops, 2);
    }

    #[test]
    fn observe_logs_when_a_row_changes_identity() {
        install_log_collector();
        let (table, _tmp) = table("peers-observe-identity-change");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let destination = "rebound-row-destination";
        let old_identity = "first-key-of-rebound-row";
        let new_identity = "second-key-of-rebound-row";
        let rebound = |identity: &str| PeerSighting {
            identity_hash: identity.to_string(),
            ..sighting(destination, None)
        };

        table.observe(rebound(old_identity), t0);
        let change = table.observe(rebound(new_identity), t0 + Duration::from_secs(1));

        assert_eq!(change, PeerChange::Refreshed);
        assert_eq!(table.get(destination).unwrap().identity_hash, new_identity);
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| {
                message.contains(&format!(
                    "Mesh peer {} re-bound from identity {} to {}",
                    short(destination),
                    short(old_identity),
                    short(new_identity)
                ))
            }),
            "no warn line names the re-binding; captured: {warns:#?}"
        );
    }

    #[test]
    fn sweep_ages_out_exactly_at_ttl_and_keeps_fresher_peers() {
        let (table, _tmp) = table("peers-sweep");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        table.observe(sighting("old", None), t0);
        table.observe(sighting("new", None), t0 + Duration::from_secs(1));

        assert!(
            table
                .sweep(t0 + PEER_TTL - Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(table.sweep(t0 + PEER_TTL), vec!["old".to_string()]);
        assert_eq!(hashes(&table), vec!["new".to_string()]);
    }

    #[test]
    fn sweep_treats_future_last_seen_as_fresh() {
        let (table, _tmp) = table("peers-future");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        table.observe(sighting("aa", None), t0);

        assert!(table.sweep(t0 - Duration::from_secs(3_600)).is_empty());
    }

    #[test]
    fn cap_evicts_least_recently_seen() {
        let (table, _tmp) = table("peers-cap");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        for i in 0..PEER_TABLE_MAX_ENTRIES {
            table.observe(
                sighting(&format!("{i:04}"), None),
                t0 + Duration::from_secs(i as u64),
            );
        }
        // The oldest peer is refreshed so eviction must follow last_seen, not insertion order.
        table.observe(sighting("0000", None), t0 + Duration::from_secs(10_000));

        table.observe(sighting("newcomer", None), t0 + Duration::from_secs(10_001));

        let hashes = hashes(&table);
        assert_eq!(hashes.len(), PEER_TABLE_MAX_ENTRIES);
        assert!(hashes.contains(&"0000".to_string()));
        assert!(hashes.contains(&"newcomer".to_string()));
        assert!(!hashes.contains(&"0001".to_string()));
    }

    #[test]
    fn cap_evicts_the_first_key_among_rows_seen_at_the_same_time() {
        let (table, _tmp) = table("peers-cap-tie");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        // Filed in descending key order, so the victim follows key order, not insertion.
        for i in (0..PEER_TABLE_MAX_ENTRIES).rev() {
            table.observe(sighting(&format!("{i:04}"), None), t0);
        }

        table.observe(sighting("newcomer", None), t0 + Duration::from_secs(1));

        let hashes = hashes(&table);
        assert_eq!(hashes.len(), PEER_TABLE_MAX_ENTRIES);
        assert!(!hashes.contains(&"0000".to_string()));
        assert!(hashes.contains(&"0001".to_string()));
        assert!(hashes.contains(&format!("{:04}", PEER_TABLE_MAX_ENTRIES - 1)));
        assert!(hashes.contains(&"newcomer".to_string()));
    }

    #[test]
    fn cap_eviction_drops_the_victims_link_mark_presence_announce_times_and_route() {
        let (table, _tmp) = table("peers-cap-runtime");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        for i in 0..PEER_TABLE_MAX_ENTRIES {
            table.observe(
                sighting(&format!("{i:04}"), None),
                t0 + Duration::from_secs(i as u64),
            );
        }
        let heard = stamp(t0, 1);
        table.mark_link_failed("0000");
        table.note_presence("0000", t0 + Duration::from_secs(5));
        table.note_stamp("0000", heard, true, t0);
        table.note_route_alive("0000", t0 + Duration::from_secs(5));
        assert!(table.link_failed("0000"));
        assert!(table.presence_keys().contains(&"0000".to_string()));
        assert!(table.is_replay("0000", &heard));
        assert!(table.route_alive_keys().contains(&"0000".to_string()));

        table.observe(sighting("newcomer", None), t0 + Duration::from_secs(10_000));

        assert!(table.get("0000").is_none(), "the oldest row is evicted");
        assert!(!table.link_failed("0000"));
        assert!(!table.presence_keys().contains(&"0000".to_string()));
        assert!(!table.is_replay("0000", &heard));
        assert!(!table.route_alive_keys().contains(&"0000".to_string()));
    }

    #[test]
    fn route_alive_keeps_only_rows_still_in_the_table_under_churn() {
        let (table, _tmp) = table("peers-cap-route-alive");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        for i in 0..3 * PEER_TABLE_MAX_ENTRIES {
            let hash = format!("{i:04}");
            let at = t0 + Duration::from_secs(i as u64);
            table.observe(sighting(&hash, None), at);
            table.note_route_alive(&hash, at);
        }

        assert_eq!(
            table.route_alive_keys(),
            hashes(&table),
            "route_alive holds exactly the rows of a table capped at {PEER_TABLE_MAX_ENTRIES}"
        );
    }

    #[test]
    fn note_route_alive_waits_on_its_entry_holding_the_row_lock() {
        let (table, _tmp) = table("peers-route-alive-nested");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        table.observe(sighting("aa", None), t0);

        std::thread::scope(|scope| {
            let held = table.hold_route_alive();
            let noting = scope.spawn(|| table.note_route_alive("aa", t0));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !table.row_lock_is_held() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                table.row_lock_is_held(),
                "the row lock is held while the entry waits"
            );
            drop(held);
            noting.join().unwrap();
        });

        assert_eq!(table.route_alive_keys(), ["aa"]);
    }

    #[test]
    fn persist_and_reload_drops_expired_entries() {
        let tmp = TempDir::new("peers-reload");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let table = PeerTable::load(path.clone(), t0).unwrap();
        table.observe(sighting("stale", Some("Old")), t0);
        table.observe(
            sighting("fresh", Some("New")),
            t0 + Duration::from_secs(1_000),
        );
        table.persist().unwrap();
        assert!(path.exists());
        assert_eq!(
            siblings_of(&path),
            ["peers.json", "peers.json.lock"],
            "the atomic write leaves no temp file behind"
        );

        let reloaded = PeerTable::load(path, t0 + PEER_TTL).unwrap();

        let peers = reloaded.snapshot();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].destination_hash, "fresh");
        assert_eq!(peers[0].display_name.as_deref(), Some("New"));
        assert_eq!(peers[0].last_seen, t0 + Duration::from_secs(1_000));
    }

    /// The exact bytes `peers.json` is written as: a keyed, named row this instance
    /// served, a row that said farewell, and an incompatible one.
    #[test]
    fn persist_writes_the_table_file_byte_for_byte() {
        let tmp = TempDir::new("peers-golden");
        let path = tmp.path.join("mesh").join("peers.json");
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let table = PeerTable::load(path.clone(), at(1_000)).unwrap();
        table.observe(
            PeerSighting {
                public_key: Some("key-aa".to_string()),
                ..sighting("aa", Some("Ada"))
            },
            at(1_000),
        );
        table.observe(sighting("bb", None), at(1_010));
        table.observe(
            PeerSighting {
                protocol_version: MESH_PROTOCOL_VERSION + 1,
                ..sighting("cc", None)
            },
            at(1_020),
        );
        table.observe(sighting("aa", Some("Ada")), at(1_030));
        table.claim_served("instance-1");
        table.mark_served("aa");
        assert_eq!(
            table.mark_left("bb", FarewellTime::Stamped(at(1_040))),
            LeftMark::Marked
        );

        table.persist().unwrap();

        let expected = r#"{
  "version": 2,
  "peers": [
    {
      "destination_hash": "aa",
      "identity_hash": "id-aa",
      "name_hash": "name-aa",
      "public_key": "key-aa",
      "display_name": "Ada",
      "protocol_version": 1,
      "compatibility": "compatible",
      "hops": 2,
      "first_seen": {
        "secs_since_epoch": 1000,
        "nanos_since_epoch": 0
      },
      "last_seen": {
        "secs_since_epoch": 1030,
        "nanos_since_epoch": 0
      },
      "served_instances": [
        "instance-1"
      ]
    },
    {
      "destination_hash": "bb",
      "identity_hash": "id-bb",
      "name_hash": "name-bb",
      "public_key": null,
      "display_name": null,
      "protocol_version": 1,
      "compatibility": "compatible",
      "hops": 2,
      "first_seen": {
        "secs_since_epoch": 1010,
        "nanos_since_epoch": 0
      },
      "last_seen": {
        "secs_since_epoch": 1010,
        "nanos_since_epoch": 0
      },
      "left_at": {
        "secs_since_epoch": 1040,
        "nanos_since_epoch": 0
      }
    },
    {
      "destination_hash": "cc",
      "identity_hash": "id-cc",
      "name_hash": "name-cc",
      "public_key": null,
      "display_name": null,
      "protocol_version": 2,
      "compatibility": {
        "incompatible": {
          "found": 2
        }
      },
      "hops": 2,
      "first_seen": {
        "secs_since_epoch": 1020,
        "nanos_since_epoch": 0
      },
      "last_seen": {
        "secs_since_epoch": 1020,
        "nanos_since_epoch": 0
      }
    }
  ]
}"#;
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn load_accepts_a_table_written_before_name_hash_was_kept() {
        let tmp = TempDir::new("peers-no-name-hash");
        let path = tmp.path.join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut old = file_of(vec![record("aa", 1, t0)]);
        old["peers"][0].as_object_mut().unwrap().remove("name_hash");
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let table = PeerTable::load(path, t0).unwrap();

        let peers = table.snapshot();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].name_hash, "");
    }

    #[test]
    fn observe_marks_an_unsupported_announce_version_incompatible() {
        let (table, _tmp) = table("peers-incompatible");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let newer = PeerSighting {
            protocol_version: MESH_PROTOCOL_VERSION + 1,
            ..sighting("aa", Some("Alex"))
        };

        assert_eq!(table.observe(newer, t0), PeerChange::Added);

        let peers = table.snapshot();
        assert_eq!(peers.len(), 1, "the sighting is recorded, not suppressed");
        assert_eq!(
            peers[0].compatibility,
            Compatibility::Incompatible {
                found: MESH_PROTOCOL_VERSION + 1
            }
        );
        assert_eq!(
            peers[0].compatibility_line().as_deref(),
            Some("incompatible: speaks protocol 2, this Coyote supports 1..=1")
        );

        table.observe(sighting("aa", Some("Alex")), t0 + Duration::from_secs(1));

        let record = table.get("aa").unwrap();
        assert_eq!(record.compatibility, Compatibility::Compatible);
        assert_eq!(record.compatibility_line(), None);
    }

    #[test]
    fn load_reconciles_compatibility_for_tables_written_before_the_field() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let load_without_field = |tag: &str, protocol_version: u16| {
            let tmp = TempDir::new(tag);
            let path = tmp.path.join("peers.json");
            let mut old = file_of(vec![record("aa", protocol_version, t0)]);
            assert!(
                old["peers"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("compatibility")
                    .is_some(),
                "the field must be present to be removed"
            );
            fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
            let table = PeerTable::load(path, t0).unwrap();
            table.get("aa").unwrap().compatibility
        };

        assert_eq!(
            load_without_field("peers-reconcile-newer", MESH_PROTOCOL_VERSION + 1),
            Compatibility::Incompatible {
                found: MESH_PROTOCOL_VERSION + 1
            }
        );
        assert_eq!(
            load_without_field("peers-reconcile-current", MESH_PROTOCOL_VERSION),
            Compatibility::Compatible
        );
    }

    /// A path response refreshes the route facts of a row that exists and leaves both
    /// sighting times alone; a destination without a row is reported back as not
    /// refreshed and nothing is filed for it, so the caller files it as a first sighting.
    #[test]
    fn refresh_route_follows_an_existing_row_and_files_nothing_for_a_missing_one() {
        let tmp = TempDir::new("peers-refresh-route");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let table = PeerTable::load(path.clone(), t0).unwrap();
        table.observe(sighting("aa", Some("Ada")), t0);
        table.persist_if_dirty().unwrap();
        fs::remove_file(&path).unwrap();

        let mut swept = sighting("gone", Some("Gus"));
        swept.hops = 7;
        assert!(
            !table.refresh_route(swept, t0),
            "a destination without a row is not refreshed"
        );
        assert!(table.get("gone").is_none(), "nothing is filed for it");
        table.persist_if_dirty().unwrap();
        assert!(
            !path.exists(),
            "a refresh that touched no row must not dirty the table"
        );
        assert_eq!(hashes(&table), vec!["aa".to_string()]);

        let mut answer = sighting("aa", Some("Ada again"));
        answer.identity_hash = "id-aa-rotated".to_string();
        answer.hops = 5;
        assert!(table.refresh_route(answer, t0));
        let row = table.get("aa").unwrap();
        assert_eq!(row.hops, 5, "the hop count follows the path response");
        assert_eq!(row.identity_hash, "id-aa-rotated");
        assert_eq!(row.display_name.as_deref(), Some("Ada again"));
        assert_eq!(row.first_seen, t0);
        assert_eq!(row.last_seen, t0, "a path response is not a sighting");
        table.persist_if_dirty().unwrap();
        assert!(path.exists(), "a refreshed row is written");
        let reloaded = PeerTable::load(path, t0).unwrap();
        let row = reloaded.get("aa").unwrap();
        assert_eq!((row.hops, row.last_seen), (5, t0));
    }

    #[test]
    fn mark_incompatible_sets_the_field_and_dirties_the_table() {
        let tmp = TempDir::new("peers-mark-incompatible");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let table = PeerTable::load(path.clone(), t0).unwrap();
        table.observe(sighting("aa", None), t0);
        table.persist_if_dirty().unwrap();
        fs::remove_file(&path).unwrap();

        table.mark_incompatible("nobody", 2);
        table.persist_if_dirty().unwrap();
        assert!(!path.exists(), "an unknown hash must not dirty the table");
        assert_eq!(table.snapshot().len(), 1);

        table.mark_incompatible("aa", 2);
        assert_eq!(
            table.get("aa").unwrap().compatibility,
            Compatibility::Incompatible { found: 2 }
        );
        table.persist_if_dirty().unwrap();
        assert!(path.exists(), "a marked peer must be written");

        let reloaded = PeerTable::load(path, t0).unwrap();
        assert_eq!(
            reloaded.get("aa").unwrap().compatibility,
            Compatibility::Incompatible { found: 2 },
            "a stored incompatibility survives a load whose announced version looks fine"
        );
    }

    #[test]
    fn an_announce_refresh_rejudges_a_wire_learned_mark() {
        let (table, _tmp) = table("peers-rejudge-mark");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        table.observe(sighting("aa", None), t0);

        table.mark_incompatible("aa", 2);
        assert_eq!(
            table.get("aa").unwrap().compatibility,
            Compatibility::Incompatible { found: 2 }
        );

        table.observe(sighting("aa", None), t0 + Duration::from_secs(1));
        assert_eq!(
            table.get("aa").unwrap().compatibility,
            Compatibility::Compatible,
            "an announce at a supported version overrides a wire-learned mark"
        );
    }

    #[test]
    fn persist_if_dirty_writes_once_per_change() {
        let tmp = TempDir::new("peers-dirty");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let table = PeerTable::load(path.clone(), t0).unwrap();

        table.persist_if_dirty().unwrap();
        assert!(!path.exists(), "an untouched table must not be written");

        table.observe(sighting("aa", None), t0);
        table.persist_if_dirty().unwrap();
        assert!(path.exists(), "an observed peer must be written");

        fs::remove_file(&path).unwrap();
        table.persist_if_dirty().unwrap();
        assert!(!path.exists(), "a clean table must not be written again");

        assert_eq!(
            table.sweep(t0 + Duration::from_secs(1)),
            Vec::<String>::new()
        );
        table.persist_if_dirty().unwrap();
        assert!(
            !path.exists(),
            "a sweep that removed nothing must not dirty the table"
        );

        assert_eq!(table.sweep(t0 + PEER_TTL), vec!["aa".to_string()]);
        table.persist_if_dirty().unwrap();
        assert!(path.exists(), "a sweep that removed a peer must be written");
    }

    /// A session that served this node is remembered for this run and the next one, and
    /// no further: the mark on disk speaks for the run that wrote it. The table is shared
    /// by every node on the cache dir, so each node's mark is its own.
    #[test]
    fn a_served_mark_lasts_this_run_and_the_next_and_belongs_to_one_node() {
        let tmp = TempDir::new("peers-served");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let first = PeerTable::load(path.clone(), t0).unwrap();
        first.observe(sighting("aa", None), t0);
        first.observe(sighting("bb", None), t0);
        first.mark_served("aa");
        assert!(
            !first.served_recently("aa"),
            "nothing is marked before a node claims the table"
        );
        first.claim_served("node-1");
        first.mark_served("aa");
        first.mark_served("unknown");
        assert!(first.served_recently("aa"));
        assert!(!first.served_recently("bb"));
        assert!(!first.served_recently("unknown"));
        first.persist_if_dirty().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("node-1").count(), 1, "{text}");

        let other = PeerTable::load(path.clone(), t0).unwrap();
        other.claim_served("node-2");
        assert!(
            !other.served_recently("aa"),
            "another node on the cache dir does not inherit node-1's mark"
        );
        other.persist_if_dirty().unwrap();
        assert!(
            fs::read_to_string(&path).unwrap().contains("node-1"),
            "another node's write keeps node-1's mark"
        );

        let second = PeerTable::load(path.clone(), t0).unwrap();
        second.claim_served("node-1");
        assert!(second.served_recently("aa"), "served the previous run");
        assert!(second.get("aa").unwrap().served_instances.is_empty());
        second.persist_if_dirty().unwrap();
        assert!(
            !fs::read_to_string(&path).unwrap().contains("node-1"),
            "the claim cleared the mark and the next write drops it"
        );

        let third = PeerTable::load(path, t0).unwrap();
        third.claim_served("node-1");
        assert!(
            !third.served_recently("aa"),
            "two runs ago no longer counts"
        );
    }

    /// Two nodes on one cache dir hold the same row and each marks it served: whichever
    /// writes last keeps the other's mark, since each node's mark on disk is that node's
    /// latest word.
    #[test]
    fn two_nodes_on_one_cache_dir_keep_each_others_served_marks() {
        for first_to_write in [0, 1] {
            let tmp = TempDir::new("peers-served-merge");
            let path = tmp.path.join("mesh").join("peers.json");
            let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
            let seed = PeerTable::load(path.clone(), t0).unwrap();
            seed.observe(sighting("aa", None), t0);
            seed.persist_if_dirty().unwrap();

            let tables = [
                PeerTable::load(path.clone(), t0).unwrap(),
                PeerTable::load(path.clone(), t0).unwrap(),
            ];
            tables[0].claim_served("node-1");
            tables[1].claim_served("node-2");
            for table in &tables {
                table.mark_served("aa");
            }
            tables[first_to_write].persist_if_dirty().unwrap();
            tables[1 - first_to_write].persist_if_dirty().unwrap();

            let reloaded = PeerTable::load(path, t0).unwrap();
            assert_eq!(
                reloaded.get("aa").unwrap().served_instances,
                BTreeSet::from(["node-1".to_string(), "node-2".to_string()]),
                "table {first_to_write} wrote first"
            );
        }
    }

    /// A node's own mark on disk is cleared by its claim and stays cleared: the merge on
    /// write takes other nodes' marks from the disk, never its own.
    #[test]
    fn a_claimed_mark_is_not_read_back_from_the_disk_on_write() {
        let tmp = TempDir::new("peers-served-own");
        let path = tmp.path.join("mesh").join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let earlier = PeerTable::load(path.clone(), t0).unwrap();
        earlier.claim_served("node-1");
        earlier.observe(sighting("aa", None), t0);
        earlier.mark_served("aa");
        earlier.persist_if_dirty().unwrap();

        let next = PeerTable::load(path.clone(), t0).unwrap();
        next.claim_served("node-1");
        next.persist_if_dirty().unwrap();
        assert!(
            PeerTable::load(path, t0)
                .unwrap()
                .get("aa")
                .unwrap()
                .served_instances
                .is_empty(),
            "the stale mark of node-1 is not resurrected"
        );
    }

    /// Two sessions on one cache dir each file a different peer: whichever writes last
    /// keeps the other's row in the file.
    #[test]
    fn two_sessions_on_one_cache_dir_keep_each_others_rows() {
        for first_to_write in [0, 1] {
            let tmp = TempDir::new("peers-rows-merge");
            let path = tmp.path.join("mesh").join("peers.json");
            let t0 = SystemTime::now();
            let tables = [
                PeerTable::load(path.clone(), t0).unwrap(),
                PeerTable::load(path.clone(), t0).unwrap(),
            ];
            tables[0].observe(sighting("aa", None), t0);
            tables[1].observe(sighting("bb", None), t0);
            tables[first_to_write].persist_if_dirty().unwrap();
            tables[1 - first_to_write].persist_if_dirty().unwrap();

            let reloaded = PeerTable::load(path, t0).unwrap();
            assert_eq!(
                hashes(&reloaded),
                ["aa", "bb"],
                "table {first_to_write} wrote first"
            );
        }
    }

    fn write_rows(path: &Path, rows: Vec<PeerRecord>) {
        fs::write(path, serde_json::to_vec(&file_of(rows)).unwrap()).unwrap();
    }

    /// A destination this table swept is not written back from the disk while the disk
    /// row was heard no later than the sweep, write after write; a disk row heard after
    /// it is another session's fresh sighting and is kept.
    #[test]
    fn a_swept_row_stays_out_of_the_file_until_it_is_heard_after_the_sweep() {
        let tmp = TempDir::new("peers-swept-merge");
        let path = tmp.path.join("mesh").join("peers.json");
        let real = SystemTime::now();
        let t0 = real - PEER_TTL - Duration::from_secs(600);
        let swept_at = t0 + PEER_TTL;
        let table = PeerTable::load(path.clone(), t0).unwrap();
        table.observe(sighting("gone", None), t0);
        table.observe(sighting("kept", None), real);
        table.persist().unwrap();
        assert_eq!(table.sweep(swept_at), ["gone"]);

        write_rows(
            &path,
            vec![record("gone", 1, swept_at - Duration::from_secs(600))],
        );
        table.persist().unwrap();
        assert_eq!(
            hashes(&PeerTable::load(path.clone(), real).unwrap()),
            ["kept"]
        );
        table.persist().unwrap();
        assert_eq!(
            hashes(&PeerTable::load(path.clone(), real).unwrap()),
            ["kept"],
            "stays gone"
        );

        let heard_later = swept_at + Duration::from_secs(300);
        write_rows(&path, vec![record("gone", 1, heard_later)]);
        table.persist().unwrap();
        let reloaded = PeerTable::load(path, real).unwrap();
        assert_eq!(hashes(&reloaded), ["gone", "kept"]);
        assert_eq!(reloaded.get("gone").unwrap().last_seen, heard_later);
    }

    /// A row only on the disk that is already expired is not written back, though this
    /// table never held or removed it.
    #[test]
    fn an_expired_row_only_on_the_disk_is_not_written_back() {
        let (table, _tmp) = table("peers-expired-merge");
        fs::create_dir_all(table.path.parent().unwrap()).unwrap();
        let long_ago = SystemTime::now() - PEER_TTL - Duration::from_secs(600);
        write_rows(&table.path, vec![record("old", 1, long_ago)]);
        table.persist().unwrap();
        let Ok(written) = parse_peer_file(&fs::read(&table.path).unwrap()) else {
            panic!("the written file reads back");
        };
        assert!(written.is_empty(), "{written:?}");
    }

    /// A destination this table evicted for room is held back from the disk the same way
    /// a swept one is, and the merged write keeps the cap by leaving out rows only on the
    /// disk, however recently seen, before any row this table holds.
    #[test]
    fn an_evicted_row_stays_out_of_the_file_and_the_merge_keeps_the_cap() {
        let (table, _tmp) = table("peers-evicted-merge");
        let base = SystemTime::now() - Duration::from_secs(7_200);
        let at = |secs| base + Duration::from_secs(secs);
        for i in 0..PEER_TABLE_MAX_ENTRIES {
            table.observe(sighting(&format!("{i:04}"), None), at(i as u64));
        }
        let evicted_at = at(5_000);
        table.observe(sighting("newcomer", None), evicted_at);
        assert!(table.get("0000").is_none());
        fs::create_dir_all(table.path.parent().unwrap()).unwrap();

        write_rows(&table.path, vec![record("0000", 1, at(100))]);
        table.persist().unwrap();
        let written = PeerTable::load(table.path.clone(), at(5_000)).unwrap();
        assert!(written.get("0000").is_none());
        assert_eq!(written.snapshot().len(), PEER_TABLE_MAX_ENTRIES);

        write_rows(&table.path, vec![record("0000", 1, at(5_001))]);
        table.persist().unwrap();
        let written = PeerTable::load(table.path.clone(), at(5_001)).unwrap();
        let hashes = hashes(&written);
        assert_eq!(hashes.len(), PEER_TABLE_MAX_ENTRIES);
        assert!(
            !hashes.contains(&"0000".to_string()),
            "a row only on the disk makes room first"
        );
        assert!(
            hashes.contains(&"0001".to_string()),
            "a held row is kept, however old"
        );
    }

    /// Two sessions hold the same row: whichever writes last, the file holds the row with
    /// the later `last_seen`, with the served mark of the session whose row lost.
    #[test]
    fn a_row_both_sessions_hold_is_written_from_the_later_sighting() {
        for first_to_write in [0, 1] {
            let tmp = TempDir::new("peers-shared-merge");
            let path = tmp.path.join("mesh").join("peers.json");
            let t0 = SystemTime::now() - Duration::from_secs(600);
            let tables = [
                PeerTable::load(path.clone(), t0).unwrap(),
                PeerTable::load(path.clone(), t0).unwrap(),
            ];
            tables[0].claim_served("node-1");
            tables[1].claim_served("node-2");
            tables[0].observe(sighting("aa", Some("Older")), t0);
            tables[0].mark_served("aa");
            let later = t0 + Duration::from_secs(60);
            tables[1].observe(sighting("aa", Some("Newer")), later);
            tables[first_to_write].persist_if_dirty().unwrap();
            tables[1 - first_to_write].persist_if_dirty().unwrap();

            let row = PeerTable::load(path, t0).unwrap().get("aa").unwrap();
            assert_eq!(
                (row.display_name.as_deref(), row.last_seen),
                (Some("Newer"), later),
                "table {first_to_write} wrote first"
            );
            assert_eq!(
                row.served_instances,
                BTreeSet::from(["node-1".to_string()]),
                "table {first_to_write} wrote first"
            );
        }
    }

    #[test]
    fn load_of_missing_file_is_empty_and_creates_nothing() {
        let tmp = TempDir::new("peers-missing");
        let path = tmp.path.join("mesh").join("peers.json");

        let table = PeerTable::load(path.clone(), SystemTime::now()).unwrap();

        assert!(table.snapshot().is_empty());
        assert!(!tmp.path.join("mesh").exists());

        table.persist().unwrap();
        let written: PeerTableFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written.version, PEER_TABLE_VERSION);
        assert_eq!(written.peers, Vec::new());
    }

    #[test]
    fn load_round_trips_a_current_table() {
        let tmp = TempDir::new("peers-current");
        let path = tmp.path.join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let file = file_of(vec![record("aa", 1, t0), record("bb", 1, t0)]);
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let table = PeerTable::load(path, t0).unwrap();

        assert_eq!(hashes(&table), vec!["aa", "bb"]);
    }

    /// A version this build does not write is refused outright, the file left in place:
    /// unlike a corrupt file, its remedy depends on which Coyote wrote it.
    fn assert_version_is_refused(tag: &str, found: u64, cause: &str) {
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("peers.json");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut file = file_of(vec![record("aa", 1, t0)]);
        file["version"] = serde_json::json!(found);
        let bytes = serde_json::to_vec(&file).unwrap();
        fs::write(&path, &bytes).unwrap();

        let err = match PeerTable::load(path.clone(), t0) {
            Ok(_) => panic!("a version {found} table must be refused"),
            Err(err) => err.to_string(),
        };

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains(&format!("version {found}")), "{err}");
        assert!(
            err.contains(&format!("version {PEER_TABLE_VERSION}")),
            "{err}"
        );
        assert!(err.contains(cause), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "a refused file is left as it was"
        );
        assert!(!tmp.path.join("peers.json.corrupt").exists());
    }

    /// A well-formed version-1 `peers.json` (its destination hashes derived from the
    /// pre-SCOPE application name) is refused with a clear message, not loaded as an
    /// empty table.
    #[test]
    fn load_refuses_a_well_formed_version_1_table_written_before_scope() {
        assert_eq!(
            PEER_TABLE_VERSION, 2,
            "the SCOPE wire rename bumps the peer table 1 -> 2"
        );
        assert_version_is_refused("peers-pre-scope-v1", 1, "no migration");
    }

    /// The whole warning a load of `bytes` sets the file aside with, `{path}` standing for
    /// the table's path and `{aside}` for where it was moved, over any earlier copy there.
    fn set_aside_warning(tag: &str, bytes: &[u8]) -> String {
        install_log_collector();
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("peers.json");
        let aside = tmp.path.join("peers.json.corrupt");
        fs::write(&path, bytes).unwrap();
        fs::write(&aside, "older corrupt copy").unwrap();
        let table = PeerTable::load(path.clone(), SystemTime::now()).unwrap();
        assert!(table.snapshot().is_empty());
        assert!(!path.exists(), "the unusable file is moved aside");
        assert_eq!(fs::read(&aside).unwrap(), bytes);
        warning_naming("Mesh peer table", &path)
    }

    fn set_aside_text(what: &str) -> String {
        format!(
            "Mesh peer table '{{path}}' {what}. Starting with an empty peer table; peers re-appear as they announce. The file is kept at '{{aside}}'."
        )
    }

    #[test]
    fn each_set_aside_warning_reads_in_full() {
        let unversioned = "has no readable `version` field, so its shape is unknown; this Coyote writes version 2";
        assert_eq!(
            set_aside_warning("peers-full-empty", b""),
            set_aside_text(&format!(
                "{unversioned}: EOF while parsing a value at line 1 column 0"
            ))
        );
        assert_eq!(
            set_aside_warning("peers-full-garbage", b"{not json"),
            set_aside_text(&format!(
                "{unversioned}: key must be a string at line 1 column 2"
            ))
        );
        assert_eq!(
            set_aside_warning("peers-full-bare-array", b"[]"),
            set_aside_text(&format!(
                "{unversioned}: invalid length 0, expected struct VersionProbe with 1 element at line 1 column 2"
            ))
        );
        assert_eq!(
            set_aside_warning(
                "peers-full-unknown-field",
                b"{\"version\": 2, \"peers\": [], \"later\": true}"
            ),
            set_aside_text(
                "is not a version-2 table of heard sessions: unknown field `later`, expected `version` or `peers` at line 1 column 35"
            )
        );
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let bare = serde_json::to_vec(&vec![record("aa", 1, t0)]).unwrap();
        let mut row_field = file_of(vec![record("aa", 1, t0)]);
        row_field["peers"][0]["later"] = serde_json::json!(true);
        let mut compatibility_field = file_of(vec![record("aa", 1, t0)]);
        compatibility_field["peers"][0]["compatibility"] =
            serde_json::json!({"incompatible": {"found": 2, "later": 1}});
        let said: Vec<String> = [
            ("peers-full-bare-rows", bare),
            (
                "peers-full-unknown-row-field",
                serde_json::to_vec(&row_field).unwrap(),
            ),
            (
                "peers-full-unknown-compatibility-field",
                serde_json::to_vec(&compatibility_field).unwrap(),
            ),
        ]
        .iter()
        .map(|(tag, bytes)| set_aside_warning(tag, bytes))
        .collect();
        assert_eq!(
            said,
            [
                set_aside_text(&format!(
                    "{unversioned}: invalid type: map, expected u64 at line 1 column 1"
                )),
                set_aside_text(
                    "is not a version-2 table of heard sessions: unknown field `later`, expected one of `destination_hash`, `identity_hash`, `name_hash`, `public_key`, `display_name`, `protocol_version`, `compatibility`, `hops`, `first_seen`, `last_seen`, `left_at`, `served_instances` at line 1 column 318"
                ),
                set_aside_text(
                    "is not a version-2 table of heard sessions: unknown field `later`, expected `found` at line 1 column 202"
                ),
            ]
        );
    }

    #[test]
    fn a_table_that_cannot_be_read_is_set_aside_naming_the_error() {
        install_log_collector();
        let tmp = TempDir::new("peers-full-unreadable");
        let path = tmp.path.join("peers.json");
        fs::create_dir_all(&path).unwrap();
        let cause = fs::read(&path).unwrap_err();

        let table = PeerTable::load(path.clone(), SystemTime::now()).unwrap();

        assert!(table.snapshot().is_empty());
        assert!(tmp.path.join("peers.json.corrupt").is_dir());
        assert_eq!(
            warning_naming("Mesh peer table", &path),
            set_aside_text(&format!("could not be read: {cause}"))
        );
    }

    /// A rename that fails leaves the file where it was, warned about, and the table
    /// still starts empty.
    #[test]
    fn a_failed_move_aside_warning_reads_in_full() {
        install_log_collector();
        let tmp = TempDir::new("peers-full-stuck");
        let path = tmp.path.join("peers.json");
        let aside = tmp.path.join("peers.json.corrupt");
        fs::create_dir_all(aside.join("occupied")).unwrap();
        let probe = tmp.path.join("probe");
        fs::write(&probe, b"").unwrap();
        let cause = fs::rename(&probe, &aside)
            .expect_err("renaming a file onto a non-empty directory must fail");
        fs::write(&path, b"{not json").unwrap();

        let table = PeerTable::load(path.clone(), SystemTime::now()).unwrap();

        assert!(table.snapshot().is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        assert_eq!(
            warning_naming("Mesh peer table", &path),
            set_aside_text(
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 2: key must be a string at line 1 column 2"
            )
        );
        assert_eq!(
            warning_naming("Failed to move the unusable mesh peer table", &path),
            format!(
                "Failed to move the unusable mesh peer table '{{path}}' to '{{aside}}': {cause}"
            )
        );
    }

    #[test]
    fn each_version_refusal_reads_in_full() {
        for (found, cause) in [
            (3, "A newer Coyote wrote it: upgrade Coyote to read it."),
            (
                1,
                "It predates this layout and no migration exists for versions before 2.",
            ),
            (
                0,
                "It predates this layout and no migration exists for versions before 2.",
            ),
        ] {
            let tmp = TempDir::new("peers-full-version");
            let path = tmp.path.join("peers.json");
            let bytes = format!("{{\"version\": {found}, \"peers\": []}}");
            fs::write(&path, &bytes).unwrap();

            let err = match PeerTable::load(path.clone(), SystemTime::now()) {
                Ok(_) => panic!("a version {found} table must be refused"),
                Err(err) => err.to_string(),
            };

            assert_eq!(
                err,
                format!(
                    "Mesh table of heard sessions '{}' is version {found} but this Coyote writes version 2. {cause} It is cache: move the file aside to start fresh.",
                    path.display()
                )
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                bytes,
                "a refused file is left as it was"
            );
            assert!(!tmp.path.join("peers.json.corrupt").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_peer_table_is_written_owner_only_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let (table, _tmp) = table("peers-mode");
        table.observe(sighting("aa", None), SystemTime::now());

        table.persist_if_dirty().unwrap();

        let mode = fs::metadata(&table.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// On write, a file this build cannot read holds nothing to merge: it is replaced
    /// with this table, not set aside and not refused.
    #[test]
    fn persist_replaces_a_table_it_cannot_read() {
        for bytes in [
            b"{not json".as_slice(),
            b"",
            b"{\"version\": 2, \"peers\": [], \"later\": true}",
        ] {
            let (table, _tmp) = table("peers-persist-corrupt");
            table.observe(sighting("aa", None), SystemTime::now());
            fs::create_dir_all(table.path.parent().unwrap()).unwrap();
            fs::write(&table.path, bytes).unwrap();

            table.persist_if_dirty().unwrap();

            let written: PeerTableFile =
                serde_json::from_slice(&fs::read(&table.path).unwrap()).unwrap();
            let destinations: Vec<String> = written
                .peers
                .into_iter()
                .map(|record| record.destination_hash)
                .collect();
            assert_eq!(destinations, ["aa"]);
            assert!(!table.path.with_extension("json.corrupt").exists());
        }
    }

    #[test]
    fn persist_refusal_of_another_version_reads_in_full() {
        let (table, _tmp) = table("peers-persist-version-full");
        table.observe(sighting("aa", None), SystemTime::now());
        fs::create_dir_all(table.path.parent().unwrap()).unwrap();
        let bytes = b"{\"version\": 3, \"peers\": []}";
        fs::write(&table.path, bytes).unwrap();

        let err = table.persist_if_dirty().unwrap_err().to_string();

        assert_eq!(
            err,
            format!(
                "Mesh table of heard sessions '{}' is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.",
                table.path.display()
            )
        );
        assert_eq!(fs::read(&table.path).unwrap(), bytes);
    }

    /// The write reads the disk only once it holds the table's lock, so a file another
    /// writer finished while this one waited is what it merges with or refuses.
    #[test]
    fn persist_reads_the_disk_only_once_it_holds_the_lock() {
        // The writer gives no sign once it waits on the lock, so it is given this long to
        // get there; a read taken before the lock lands well inside it.
        const REACH_THE_LOCK: Duration = Duration::from_millis(200);
        let (table, _tmp) = table("peers-persist-lock-order");
        table.observe(sighting("aa", None), SystemTime::now());
        let held = acquire_mesh_lock(
            &table.path.with_added_extension("lock"),
            "test",
            EXCLUSIVE_LOCK_WAIT,
        )
        .unwrap();
        let (started, starting) = std::sync::mpsc::channel();
        let started = Mutex::new(started);
        table.set_persist_hook(move || started.lock().send(()).unwrap());
        let newer = b"{\"version\": 3, \"peers\": []}";

        let written = std::thread::scope(|scope| {
            let writer = scope.spawn(|| table.persist_if_dirty());
            starting.recv().unwrap();
            std::thread::sleep(REACH_THE_LOCK);
            assert!(
                !writer.is_finished(),
                "the writer returned within {REACH_THE_LOCK:?} while the lock was held"
            );
            fs::write(&table.path, newer).unwrap();
            drop(held);
            writer.join().unwrap()
        });

        let Err(err) = written else {
            panic!(
                "the version 3 file written {REACH_THE_LOCK:?} into the writer's wait, under the held lock, was not read and refused"
            );
        };
        assert!(err.to_string().contains("upgrade Coyote"), "{err}");
        assert_eq!(fs::read(&table.path).unwrap(), newer);
    }

    /// The presence query the trust store asks for identity-tier rotation returns only
    /// rows that ARE a presence at `now` (the same instance id, not expired)
    /// with the row first heard earliest first, so the store's first-heard holder is the
    /// head whatever order the rows were refreshed in; a refresh keeps `first_seen`, so a
    /// row heard again does not move. Another instance's rows are never returned. An
    /// expired row is not a presence (the cache would sweep it), so a rotation older than
    /// the TTL surfaces nothing.
    #[test]
    fn presence_query_orders_live_rows_by_first_seen_and_skips_expired_rows_and_other_instances() {
        let (table, _tmp) = table("peers-presence-query");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        let same_instance = |destination: &str, identity: &str| PeerSighting {
            destination_hash: destination.to_string(),
            identity_hash: identity.to_string(),
            name_hash: "name-shared".to_string(),
            public_key: None,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
            hops: 1,
        };
        let row = |destination: &str, identity: &str, first_seen: SystemTime| PresenceRow {
            destination_hash: destination.to_string(),
            identity_hash: identity.to_string(),
            first_seen,
        };
        table.observe(same_instance("dest-old", "id-old"), t0);
        table.observe(
            same_instance("dest-older", "id-older"),
            t0 - Duration::from_secs(60),
        );
        table.observe(
            same_instance("dest-new", "id-new"),
            t0 + Duration::from_secs(5),
        );
        table.observe(sighting("unrelated", None), t0 + Duration::from_secs(5));
        // Heard again: `last_seen` moves, `first_seen` and the order do not.
        table.observe(
            same_instance("dest-older", "id-older"),
            t0 + Duration::from_secs(8),
        );

        assert_eq!(
            table.heard_rows("name-shared", t0 + Duration::from_secs(10)),
            vec![
                row("dest-older", "id-older", t0 - Duration::from_secs(60)),
                row("dest-old", "id-old", t0),
                row("dest-new", "id-new", t0 + Duration::from_secs(5)),
            ],
            "first heard first, other instances excluded"
        );

        // At the TTL the old row is no longer a presence; the refreshed older row still is.
        assert_eq!(
            table.heard_rows("name-shared", t0 + PEER_TTL),
            vec![
                row("dest-older", "id-older", t0 - Duration::from_secs(60)),
                row("dest-new", "id-new", t0 + Duration::from_secs(5)),
            ]
        );
        assert!(
            table
                .heard_rows("name-shared", t0 + Duration::from_secs(8) + PEER_TTL)
                .is_empty(),
            "an expired row is not a presence"
        );
        assert!(table.heard_rows("name-nobody", t0).is_empty());
    }
}
