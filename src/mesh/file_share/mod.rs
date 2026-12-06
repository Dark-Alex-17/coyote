//! `/list` and `/fetch`: the two paths a trusted peer reads files through. Both are
//! answered from the share set and the grant store alone; no model, tool or REPL line
//! sees a request, and the bytes of a served file go to the wire and nowhere else. The
//! dispatcher has settled who may ask before a handler here runs, so what remains is what
//! the share root serves to that peer. Every answer a peer could use to map the tree is
//! folded into one: a file that does not exist, one outside every allow and one a deny
//! refuses are all `not_shared`, built by the one function that spells it.
//!
//! The requester half, `list_shares` and `fetch_file`, is the mirror image: it treats the
//! reply as peer-controlled data, caps what it keeps, checks the bytes against the hash the
//! peer sent, and stages them under this instance's inbox.

use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
use crate::mesh::card::StatusCard;
use crate::mesh::decline::{DeclineKind, DeclineLog, PeerDecline};
use crate::mesh::events::{AccessDecision, MeshEvent, MeshHooks};
use crate::mesh::grants::GrantStore;
use crate::mesh::inbox::StageError;
use crate::mesh::message::{
    PEER_LINK_TIMEOUT, PEER_REQUEST_TIMEOUT, PEER_WIRE_VERSION, Part, Route,
};
use crate::mesh::node::MeshRuntime;
use crate::mesh::notify::NoticeText;
use crate::mesh::request::{
    AdmittedRequest, DispatchError, FETCH_PATH, Handler, LIST_PATH, MAX_REQUEST_PAYLOAD_BYTES,
    RefusalCode, Reply, RequestError, RequestOptions, Settlement, request_remedy,
};
use crate::mesh::shares::{
    self, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE, Listed, PeerRef, Served, ServedFile,
    ShareLocations, ShareSet, Via,
};
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::wire_path::{WIRE_PATH_MAX_BYTES, WirePath, is_rule_id};
use crate::mesh::{hex_lower, redact_hashes, rfc3339_utc, short};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use rmpv::Value;
use rns_transport::destination::DestinationDesc;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a fetch waits for its answer: a `MAX_FETCH_FILE_BYTES` Resource on a slow
/// interface takes minutes, where a status card takes a round trip.
pub(crate) const FILE_FETCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// How many peers' last status card and last listing are kept, oldest out first.
pub(crate) const LAST_CARD_CACHE_PEERS: usize = 32;
pub(crate) const LAST_LIST_CACHE_PEERS: usize = 32;
/// How many paths listed by one peer are kept across its listing pages, oldest out
/// first, so a path read on a later page still counts as served.
pub(crate) const LISTED_PATHS_PER_PEER: usize = 512;
/// How many peers' claims (reference attachments and received grants) are kept, how
/// many of each kind per peer, and how many access requests may wait on a deferred
/// decision; each oldest out first.
pub(crate) const CLAIMS_CACHE_PEERS: usize = 32;
pub(crate) const CLAIMS_PER_PEER: usize = 64;
pub(crate) const PENDING_ACCESS_CLAIMS: usize = 64;
/// Bytes left free under `MAX_REQUEST_PAYLOAD_BYTES` by a listing page, for the frame, the
/// envelope and the page's own keys around the entries.
pub(crate) const LIST_PAGE_HEADROOM: usize = 2048;
/// The longest cursor a peer may send or return; `shares::list_cursor` makes 32 bytes.
pub(crate) const CURSOR_MAX_BYTES: usize = 64;
const UNKNOWN_RULE: &str = "unknown";

/// `max_bytes` is `mesh.fetch.max_bytes`, never a peer's number, and is the size every
/// served file is held to (`serving_limit`). `inbox_dir` is protected from serving along
/// with the cache dir so a peer cannot fetch what another peer sent. The grant store is
/// swapped by `rebind_grants` when the node re-keys, so a fork honours its own grants and
/// not the original's.
pub(crate) struct FetchServing {
    config_dir: PathBuf,
    cache_dir: PathBuf,
    inbox_dir: Option<PathBuf>,
    max_bytes: u64,
    grants: ArcSwap<GrantStore>,
    hooks: MeshHooks,
    /// The last root probed and what the probe said; `None` inside means the probe
    /// failed and that root serves nothing until the root changes.
    probe: parking_lot::Mutex<Option<(PathBuf, Option<bool>)>>,
    /// The share-list refusal last warned about, so a list that stays broken is warned
    /// about once and not once per peer request.
    refused: parking_lot::Mutex<Option<String>>,
}

impl FetchServing {
    pub(crate) fn new(
        config_dir: PathBuf,
        cache_dir: PathBuf,
        inbox_dir: Option<PathBuf>,
        max_bytes: u64,
        grants: GrantStore,
        hooks: MeshHooks,
    ) -> Self {
        Self {
            config_dir,
            cache_dir,
            inbox_dir,
            max_bytes,
            grants: ArcSwap::from_pointee(grants),
            hooks,
            probe: parking_lot::Mutex::new(None),
            refused: parking_lot::Mutex::new(None),
        }
    }

    /// Opens the grant store of `instance_id` and serves from it, handing back the store it
    /// displaces so a caller that has to undo the switch can put it back without touching
    /// the disk; a store that cannot be opened leaves the current one in place.
    pub(crate) fn rebind_grants(
        &self,
        instance_id: &str,
        now: SystemTime,
    ) -> anyhow::Result<Arc<GrantStore>> {
        let grants = GrantStore::open(&self.cache_dir, instance_id, now)?;
        Ok(self.grants.swap(Arc::new(grants)))
    }

    /// Serves from `grants` again: the infallible half of `rebind_grants`.
    pub(crate) fn restore_grants(&self, grants: Arc<GrantStore>) {
        self.grants.store(grants);
    }

    pub(crate) fn grants(&self) -> Arc<GrantStore> {
        self.grants.load_full()
    }

    /// The size a served file is held to: `mesh.fetch.max_bytes`.
    pub(crate) fn serving_limit(&self) -> u64 {
        self.max_bytes
    }

    /// Whether `root` folds case, learned once per root. The probe writes a file under
    /// the root, so it is never repeated per request; a probe that fails is remembered
    /// as failed, warned about once, and leaves that root serving nothing.
    pub(crate) fn case_insensitive_for(&self, root: &Path) -> Option<bool> {
        let mut probe = self.probe.lock();
        if let Some((probed, answer)) = probe.as_ref()
            && probed == root
        {
            return *answer;
        }
        let answer = match shares::probe_case_insensitive(root) {
            Ok(folds) => Some(folds),
            Err(err) => {
                warn!(
                    "Mesh file sharing is off for this workspace: the share root could not be probed: {}",
                    redact_hashes(&err.to_string())
                );
                None
            }
        };
        *probe = Some((root.to_path_buf(), answer));
        answer
    }

    /// The memoised probe answer for `root`, never probing: `None` when `root` has not
    /// been probed, `Some(None)` when its probe failed, `Some(Some(folds))` otherwise.
    pub(crate) fn probed_case_for(&self, root: &Path) -> Option<Option<bool>> {
        let probe = self.probe.lock();
        match probe.as_ref() {
            Some((probed, answer)) if probed == root => Some(*answer),
            _ => None,
        }
    }

    pub(crate) fn share_locations(&self, root: &Path) -> ShareLocations {
        let mut locations =
            ShareLocations::new(&self.config_dir, root).with_cache_dir(&self.cache_dir);
        if let Some(inbox_dir) = &self.inbox_dir {
            locations = locations.with_protected(inbox_dir);
        }
        locations
    }

    /// Loads the share set for `root`. A refused share list is the operator's to fix and
    /// is warned about when its refusal first appears or changes; the requests that keep
    /// finding it broken say so at `debug!`.
    pub(crate) fn shares_under(&self, root: &Path) -> ShareSet {
        let (shares, warning) = ShareSet::load_quietly(self.share_locations(root));
        let mut refused = self.refused.lock();
        match warning {
            Some(warning) if refused.as_deref() == Some(warning.as_str()) => {
                debug!("Mesh share list still refused; nothing is shared");
            }
            Some(warning) => {
                warn!("{warning}");
                *refused = Some(warning);
            }
            None => *refused = None,
        }
        shares
    }
}

/// Where the two providers read from: the session's share root and the node's serving
/// state. Both are `None` while the mesh is off or no snapshot has been published, and
/// then nothing is shared.
pub(crate) trait ShareSource: Send + Sync {
    fn share_root(&self) -> Option<PathBuf>;
    fn serving(&self) -> Option<Arc<FetchServing>>;
}

/// The read of a served file, behind a seam so a test can make it fail after
/// `is_served` has spent a grant use.
pub(crate) trait FileReader: Send + Sync {
    fn read_bounded(&self, file: std::fs::File, limit: u64) -> std::io::Result<Vec<u8>>;
}

struct ReadToEnd;

impl FileReader for ReadToEnd {
    fn read_bounded(&self, file: std::fs::File, limit: u64) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.take(limit).read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

struct Requester {
    identity_hex: String,
    destination_hex: String,
}

impl Requester {
    fn of(request: &AdmittedRequest) -> Self {
        Self {
            identity_hex: request.identity.address_hash.to_hex_string(),
            destination_hex: request.destination_hash.to_hex_string(),
        }
    }

    fn peer(&self) -> PeerRef<'_> {
        PeerRef {
            identity: &self.identity_hex,
            destination: &self.destination_hex,
        }
    }

    fn logged(&self) -> (String, String) {
        (
            short(&self.identity_hex).to_string(),
            short(&self.destination_hex).to_string(),
        )
    }
}

/// Serves `/list`. The source is held weakly because the slot owns the runtime that owns
/// the dispatcher that owns this handler.
pub(crate) struct ListHandler {
    source: Weak<dyn ShareSource>,
}

impl ListHandler {
    pub(crate) fn new(source: Weak<dyn ShareSource>) -> Self {
        Self { source }
    }
}

#[async_trait]
impl Handler for ListHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let requester = Requester::of(&request);
        let (id8, dest8) = requester.logged();
        let list = match decode_list(&request.body) {
            Ok(list) => list,
            Err(why) => {
                debug!(
                    "Mesh /list from {id8} (instance {dest8}) refused: {}",
                    redact_hashes(why)
                );
                return Reply::Code(RefusalCode::InvalidData);
            }
        };
        let Some(source) = self.source.upgrade() else {
            debug!(
                "Mesh /list from {id8} (instance {dest8}) dropped: the session slot behind the provider is gone"
            );
            return Reply::Silent;
        };
        let (Some(serving), Some(root)) = (source.serving(), source.share_root()) else {
            debug!("Mesh /list from {id8} (instance {dest8}) served 0 entries");
            return Reply::Value(list_page(Vec::new(), None));
        };
        let listed = tokio::task::spawn_blocking(move || {
            let Some(case_insensitive) = serving.case_insensitive_for(&root) else {
                return shares::Listing::default();
            };
            serving.shares_under(&root).list(
                &requester.peer(),
                list.prefix.as_deref(),
                list.cursor.as_deref(),
                case_insensitive,
                DEFAULT_LIST_WALK_BOUND,
            )
        })
        .await;
        let listing = match listed {
            Ok(listing) => listing,
            Err(err) => {
                warn!(
                    "Mesh /list from {id8} (instance {dest8}) was not answered: {}",
                    redact_hashes(&err.to_string())
                );
                return Reply::Silent;
            }
        };
        let (entries, next) = bound_page(listing);
        debug!(
            "Mesh /list from {id8} (instance {dest8}) served {} entries",
            entries.len()
        );
        Reply::Value(list_page(entries, next))
    }
}

/// Serves `/fetch`. Everything that touches the filesystem, from loading the share set to
/// reading the file, runs off the request loop.
pub(crate) struct FetchHandler {
    source: Weak<dyn ShareSource>,
    reader: Arc<dyn FileReader>,
}

impl FetchHandler {
    pub(crate) fn new(source: Weak<dyn ShareSource>) -> Self {
        Self::with_reader(source, Arc::new(ReadToEnd))
    }

    pub(crate) fn with_reader(source: Weak<dyn ShareSource>, reader: Arc<dyn FileReader>) -> Self {
        Self { source, reader }
    }
}

#[async_trait]
impl Handler for FetchHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let requester = Requester::of(&request);
        let (id8, dest8) = requester.logged();
        let fetch = match decode_fetch(&request.body) {
            Ok(fetch) => fetch,
            Err(why) => {
                debug!(
                    "Mesh /fetch from {id8} (instance {dest8}) refused: {}",
                    redact_hashes(why)
                );
                return Reply::Code(RefusalCode::InvalidData);
            }
        };
        let Some(source) = self.source.upgrade() else {
            debug!(
                "Mesh /fetch from {id8} (instance {dest8}) dropped: the session slot behind the provider is gone"
            );
            return Reply::Silent;
        };
        let (Some(serving), Some(root)) = (source.serving(), source.share_root()) else {
            debug!("Mesh /fetch from {id8} (instance {dest8}) refused: not_shared");
            return Reply::Value(not_shared());
        };
        let reader = Arc::clone(&self.reader);
        let served = tokio::task::spawn_blocking(move || {
            serve_fetch(
                serving,
                &root,
                requester,
                fetch,
                reader.as_ref(),
                SystemTime::now(),
            )
        })
        .await;
        let outcome = match served {
            Ok(outcome) => outcome,
            Err(err) => {
                warn!(
                    "Mesh /fetch from {id8} (instance {dest8}) was not answered: {}",
                    redact_hashes(&err.to_string())
                );
                return Reply::Silent;
            }
        };
        match outcome {
            FetchOutcome::Refused { value, status } => {
                debug!("Mesh /fetch from {id8} (instance {dest8}) refused: {status}");
                Reply::Value(value)
            }
            FetchOutcome::NotModified(value) => {
                debug!("Mesh /fetch from {id8} (instance {dest8}) answered not_modified");
                Reply::Value(value)
            }
            FetchOutcome::Served { value, settlement } => {
                debug!(
                    "Mesh /fetch from {id8} (instance {dest8}) served {} bytes ({})",
                    settlement.size,
                    short(&hex_lower(&settlement.digest))
                );
                Reply::Settled { value, settlement }
            }
        }
    }
}

struct ListRequest {
    prefix: Option<String>,
    cursor: Option<String>,
}

struct FetchRequest {
    path: String,
    if_sha256: Option<[u8; 32]>,
}

/// What the blocking half of a fetch decided. `Refused` carries the status word for the
/// log; `Served` carries what happens once the reply is on the wire.
enum FetchOutcome {
    Refused {
        value: Value,
        status: String,
    },
    NotModified(Value),
    Served {
        value: Value,
        settlement: Box<FetchSettlement>,
    },
}

/// The `ok` reply's settlement: `sent` keeps the grant use spent and fires
/// `MeshEvent::FetchServed`; dropped unsent, the refund pays the use back and nothing fires.
struct FetchSettlement {
    size: u64,
    digest: [u8; 32],
    refund: Option<GrantRefund>,
    hooks: MeshHooks,
    event: MeshEvent,
}

impl Settlement for FetchSettlement {
    fn sent(self: Box<Self>) {
        if let Some(refund) = self.refund {
            refund.disarm();
        }
        self.hooks.fire(self.event);
    }
}

/// The use `is_served` spent on a grant, paid back when this is dropped unless the file
/// was delivered and `disarm` ran. Armed on creation, so every exit after `is_served`,
/// including a handler future dropped mid-flight, refunds without naming the case. The
/// refund goes to the store the use came out of, whatever store a re-key installed since.
struct GrantRefund {
    grants: Arc<GrantStore>,
    identity_hex: String,
    destination_hex: String,
    path: String,
    now: SystemTime,
    armed: bool,
}

impl GrantRefund {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for GrantRefund {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let peer = PeerRef {
            identity: &self.identity_hex,
            destination: &self.destination_hex,
        };
        if let Err(err) = self.grants.refund(&peer, &self.path, self.now) {
            debug!(
                "Mesh grant use could not be refunded: {}",
                redact_hashes(&err.to_string())
            );
        }
    }
}

/// A request whose `if_sha256` matches is answered `not_modified` and still counts as a
/// fetch: a grant use it spent stays spent.
fn serve_fetch(
    serving: Arc<FetchServing>,
    root: &Path,
    requester: Requester,
    fetch: FetchRequest,
    reader: &dyn FileReader,
    now: SystemTime,
) -> FetchOutcome {
    let refused = |value: Value, status: &str| FetchOutcome::Refused {
        value,
        status: status.to_string(),
    };
    let invalid_path = |rule: &'static str| {
        refused(
            status_reply("invalid_path", vec![("rule", Value::from(rule))]),
            &format!("invalid_path ({rule})"),
        )
    };
    // The grammar is checked before the probe so a bad name never touches the root.
    if let Err(invalid) = WirePath::parse(&fetch.path) {
        return invalid_path(invalid.rule);
    }
    let Some(case_insensitive) = serving.case_insensitive_for(root) else {
        return refused(not_shared(), "not_shared");
    };
    let limit = serving.serving_limit();
    let shares = serving.shares_under(root);
    let grants = serving.grants.load_full();
    let served = shares.is_served(
        &requester.peer(),
        &fetch.path,
        case_insensitive,
        limit,
        Some((&grants, now)),
    );
    let ServedFile {
        file, size, via, ..
    } = match served {
        Served::File(file) => file,
        Served::NotShared => return refused(not_shared(), "not_shared"),
        Served::InvalidPath { rule } => return invalid_path(rule),
        Served::TooLarge { size } => {
            return refused(
                too_large(limit),
                &format!("too_large ({size} bytes, limit {limit})"),
            );
        }
    };
    let refund = (via == Via::Grant).then(|| GrantRefund {
        grants: Arc::clone(&grants),
        identity_hex: requester.identity_hex.clone(),
        destination_hex: requester.destination_hex.clone(),
        path: fetch.path.clone(),
        now,
        armed: true,
    });
    // One byte past the limit tells a file that grew since `is_served` stat'ed it from one
    // that fits.
    let bytes = match reader.read_bounded(file, limit + 1) {
        Ok(bytes) if bytes.len() as u64 > limit => {
            return refused(
                too_large(limit),
                &format!("too_large (grew from {size} bytes past the limit {limit})"),
            );
        }
        Ok(bytes) => bytes,
        // The peer hears the same `not_shared` as for a missing file; the operator, whose
        // share list did serve this one, hears why.
        Err(err) => {
            return refused(
                not_shared(),
                &format!(
                    "not_shared (read failed: {})",
                    redact_hashes(&err.to_string())
                ),
            );
        }
    };
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if fetch.if_sha256 == Some(digest) {
        if let Some(refund) = refund {
            refund.disarm();
        }
        return FetchOutcome::NotModified(status_reply(
            "not_modified",
            vec![("sha256", Value::Binary(digest.to_vec()))],
        ));
    }
    let size = bytes.len() as u64;
    FetchOutcome::Served {
        value: status_reply(
            "ok",
            vec![
                ("size", Value::from(size)),
                ("sha256", Value::Binary(digest.to_vec())),
                ("bytes", Value::Binary(bytes)),
            ],
        ),
        settlement: Box::new(FetchSettlement {
            size,
            digest,
            refund,
            hooks: serving.hooks.clone(),
            event: MeshEvent::FetchServed {
                identity: requester.identity_hex,
                destination: requester.destination_hex,
                size,
                hash_prefix: hex_lower(&digest)[..8].to_string(),
            },
        }),
    }
}

/// The one place `not_shared` is spelled, so a nonexistent file and an unshared one are
/// answered byte for byte alike.
fn not_shared() -> Value {
    status_reply("not_shared", Vec::new())
}

fn too_large(limit: u64) -> Value {
    status_reply("too_large", vec![("limit", Value::from(limit))])
}

fn status_reply(status: &str, extra: Vec<(&str, Value)>) -> Value {
    let mut entries = vec![
        (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
        (Value::from("status"), Value::from(status)),
    ];
    entries.extend(
        extra
            .into_iter()
            .map(|(key, value)| (Value::from(key), value)),
    );
    Value::Map(entries)
}

fn decode_list(body: &Value) -> Result<ListRequest, &'static str> {
    let body = versioned_reader(body)?;
    let prefix = match body.str("prefix") {
        None => None,
        Some(text) => Some(text.ok().map(str::to_string).ok_or("prefix is not text")?),
    };
    let cursor = match body.str("cursor") {
        None => None,
        Some(text) => Some(
            text.ok()
                .filter(|cursor| cursor.len() <= CURSOR_MAX_BYTES)
                .map(str::to_string)
                .ok_or("cursor is not text or is too long")?,
        ),
    };
    Ok(ListRequest { prefix, cursor })
}

fn decode_fetch(body: &Value) -> Result<FetchRequest, &'static str> {
    let body = versioned_reader(body)?;
    let path = body
        .str("path")
        .and_then(Result::ok)
        .map(str::to_string)
        .ok_or("path is missing or not text")?;
    let if_sha256 = match body.bin_exact::<32>("if_sha256") {
        None => None,
        Some(hash) => Some(hash.ok().ok_or("if_sha256 is not a 32-byte hash")?),
    };
    Ok(FetchRequest { path, if_sha256 })
}

/// A request body read first-occurrence-wins once its `v` is the supported version.
pub(crate) fn versioned_reader(body: &Value) -> Result<MapReader<'_>, &'static str> {
    let body = MapReader::of(body, Dupes::FirstWins).ok_or("the body is not a map")?;
    if body.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
        return Err("v is missing or not the supported version");
    }
    Ok(body)
}

/// The value under `key`, a nil counting as absent and the first occurrence of a repeated
/// key winning.
#[cfg(test)]
pub(crate) fn field<'a>(entries: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    MapReader::new(entries, Dupes::FirstWins).get(key)
}

fn text_of(value: &Value) -> Option<&str> {
    value.as_str()
}

/// The rule a peer's `invalid_path` reply names, kept only when it is one of
/// `wire_path::RULES`' ids; the model reads it, so a peer may not put words there.
pub(crate) fn rule_of(value: &Value) -> Option<String> {
    let rule = text_of(value)?;
    Some(if is_rule_id(rule) {
        rule.to_string()
    } else {
        UNKNOWN_RULE.to_string()
    })
}

/// The page's entries as wire values, cut where the next one would take the encoded
/// response past `MAX_REQUEST_PAYLOAD_BYTES` less the headroom. A cut page's cursor names the
/// last entry kept so the peer resumes after it; an uncut page keeps the share set's.
fn bound_page(listing: shares::Listing) -> (Vec<Value>, Option<String>) {
    let mut entries = Vec::new();
    let mut last_kept = None;
    let mut total = 0;
    for listed in listing.entries {
        let value = entry_value(&listed);
        let encoded = encoded_len(&value);
        if total + encoded + LIST_PAGE_HEADROOM > MAX_REQUEST_PAYLOAD_BYTES {
            return (
                entries,
                last_kept
                    .as_deref()
                    .map(shares::list_cursor)
                    .or(listing.next),
            );
        }
        total += encoded;
        entries.push(value);
        last_kept = Some(listed.path);
    }
    (entries, listing.next)
}

fn entry_value(listed: &Listed) -> Value {
    Value::Map(vec![
        (Value::from("path"), Value::from(listed.path.as_str())),
        (Value::from("size"), Value::from(listed.size)),
        (Value::from("sha256"), Value::Binary(listed.sha256.to_vec())),
        (
            Value::from("mtime"),
            Value::F64(unix_secs_f64(listed.mtime)),
        ),
    ])
}

fn list_page(entries: Vec<Value>, next: Option<String>) -> Value {
    Value::Map(vec![
        (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
        (Value::from("entries"), Value::Array(entries)),
        (
            Value::from("next"),
            next.map_or(Value::Nil, |cursor| Value::from(cursor.as_str())),
        ),
    ])
}

fn encoded_len(value: &Value) -> usize {
    let mut bytes = Vec::new();
    // The only error source is the writer, and a `Vec` never fails to grow.
    let _ = rmpv::encode::write_value(&mut bytes, value);
    bytes.len()
}

fn unix_secs_f64(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharedEntry {
    pub path: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub mtime: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharesPage {
    pub entries: Vec<SharedEntry>,
    pub next: Option<String>,
}

impl SharesPage {
    /// The page as the peer sent it, capped and with malformed entries skipped.
    pub(crate) fn from_value(value: &Value, dest8: &str) -> Result<Self, FileShareError> {
        let page =
            MapReader::of(value, Dupes::FirstWins).ok_or(FileShareError::Malformed("map"))?;
        if page.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
            return Err(FileShareError::Malformed("v"));
        }
        let listed = page
            .array("entries")
            .and_then(Result::ok)
            .ok_or(FileShareError::Malformed("entries"))?;
        let next = match page.str("next") {
            None => None,
            Some(cursor) => Some(
                cursor
                    .ok()
                    .filter(|cursor| cursor.len() <= CURSOR_MAX_BYTES)
                    .map(str::to_string)
                    .ok_or(FileShareError::Malformed("next"))?,
            ),
        };
        let mut page = Vec::new();
        let mut skipped = 0;
        for entry in listed.iter().take(LIST_PAGE_SIZE) {
            match Self::entry(entry) {
                Some(entry) => page.push(entry),
                None => skipped += 1,
            }
        }
        if skipped > 0 {
            debug!("Mesh /list from {dest8} carried {skipped} entries this Coyote could not read");
        }
        Ok(Self {
            entries: page,
            next,
        })
    }

    pub(crate) fn entry(value: &Value) -> Option<SharedEntry> {
        let entry = MapReader::of(value, Dupes::FirstWins)?;
        let path = entry
            .str("path")
            .and_then(Result::ok)
            .filter(|path| path.len() <= WIRE_PATH_MAX_BYTES && WirePath::parse(path).is_ok())?;
        let size = entry.u64("size").and_then(Result::ok)?;
        let sha256 = entry.bin_exact::<32>("sha256").and_then(Result::ok)?;
        let mtime = entry
            .f64("mtime")
            .and_then(Result::ok)
            .filter(|mtime| mtime.is_finite())?;
        Some(SharedEntry {
            path: path.to_string(),
            size,
            sha256,
            mtime,
        })
    }
}

/// What a fetch came back with. Everything but `Staged` is the peer's typed answer;
/// a path this node's own grammar refuses is `InvalidPath` without a round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fetched {
    Staged {
        path: PathBuf,
        size: u64,
        sha256: [u8; 32],
    },
    NotModified {
        sha256: [u8; 32],
    },
    NotShared,
    InvalidPath {
        rule: String,
    },
    TooLarge {
        limit: u64,
    },
}

/// The peer's typed answer before this node has staged anything. An `ok` reply is judged
/// in the order bytes, their count against `MAX_FETCH_FILE_BYTES`, `size`, `sha256`, then
/// the digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchReply {
    Ok {
        bytes: Vec<u8>,
        size: u64,
        sha256: [u8; 32],
    },
    NotModified {
        sha256: [u8; 32],
    },
    NotShared,
    InvalidPath {
        rule: String,
    },
    TooLarge {
        limit: u64,
    },
}

/// Reads a `/fetch` reply body; a dispatch error there means the peer serves no files.
pub(crate) fn read_fetch_reply(value: &Value) -> Result<FetchReply, FileShareError> {
    if DispatchError::from_value(value).is_some() {
        return Err(FileShareError::NotServed);
    }
    let reply = MapReader::of(value, Dupes::FirstWins).ok_or(FileShareError::Malformed("map"))?;
    if reply.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
        return Err(FileShareError::Malformed("v"));
    }
    let status = reply
        .str("status")
        .and_then(Result::ok)
        .ok_or(FileShareError::Malformed("status"))?;
    match status {
        "ok" => {
            let bytes = reply
                .bin("bytes")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("bytes"))?;
            if bytes.len() as u64 > MAX_FETCH_FILE_BYTES {
                return Err(FileShareError::Oversize { len: bytes.len() });
            }
            let size = reply
                .u64("size")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("size"))?;
            if size != bytes.len() as u64 {
                return Err(FileShareError::Malformed("size"));
            }
            let sha256 = reply
                .bin_exact::<32>("sha256")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("sha256"))?;
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            if digest != sha256 {
                return Err(FileShareError::Corrupt);
            }
            Ok(FetchReply::Ok {
                bytes: bytes.to_vec(),
                size,
                sha256: digest,
            })
        }
        "not_modified" => {
            let sha256 = reply
                .bin_exact::<32>("sha256")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("sha256"))?;
            Ok(FetchReply::NotModified { sha256 })
        }
        "not_shared" => Ok(FetchReply::NotShared),
        "invalid_path" => {
            let rule = reply
                .get("rule")
                .and_then(rule_of)
                .ok_or(FileShareError::Malformed("rule"))?;
            Ok(FetchReply::InvalidPath { rule })
        }
        "too_large" => {
            let limit = reply
                .u64("limit")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("limit"))?;
            Ok(FetchReply::TooLarge { limit })
        }
        _ => Err(FileShareError::UnknownStatus),
    }
}

/// Why a listing or a fetch did not yield its answer. The file's bytes never appear in
/// one, and neither does a status word the peer made up.
#[derive(Debug)]
pub(crate) enum FileShareError {
    /// The request failed for any reason but the peer's `NoAccess` or its silence.
    Transport(RequestError),
    /// The peer refused (it answered `NoAccess`: this node trusts it, but it has not
    /// trusted this instance) or the link came up and it did not answer in time. Either
    /// way the remedy is on the peer's side.
    Declined(PeerDecline),
    /// The peer let the request through but serves no files.
    NotServed,
    /// The reply is not the shape this Coyote reads; names the key that broke it.
    Malformed(&'static str),
    /// The peer sent more than `MAX_FETCH_FILE_BYTES`; the bytes were discarded.
    Oversize {
        len: usize,
    },
    Corrupt,
    UnknownStatus,
    Stage(StageError),
}

impl fmt::Display for FileShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err)
                if err.is_retryable_wait() || matches!(err, RequestError::Timeout { .. }) =>
            {
                write!(f, "{err}. {}.", request_remedy(err))
            }
            Self::Transport(err) => write!(f, "{err}"),
            Self::Declined(d) => write!(f, "{d}"),
            Self::NotServed => write!(f, "that session does not share files"),
            Self::Malformed(key) => write!(f, "that session's reply could not be read: `{key}`"),
            Self::Oversize { len } => write!(
                f,
                "that session sent {len} bytes, above the {MAX_FETCH_FILE_BYTES}-byte limit; discarded"
            ),
            Self::Corrupt => write!(f, "that session's bytes do not match the hash it sent"),
            Self::UnknownStatus => write!(f, "that session sent an unknown status"),
            Self::Stage(err) => write!(f, "{err}"),
        }
    }
}

impl FileShareError {
    /// The sentence as a log line carries it, as `SendError::log_text` writes it.
    pub(crate) fn log_text(&self) -> String {
        self.decline_log_text()
    }
}

impl DeclineLog for FileShareError {
    fn declined(&self) -> Option<&PeerDecline> {
        match self {
            Self::Declined(d) => Some(d),
            _ => None,
        }
    }

    fn with_decline(&self, decline: PeerDecline) -> Self {
        Self::Declined(decline)
    }
}

impl std::error::Error for FileShareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(err) => Some(err),
            Self::Stage(err) => Some(err),
            _ => None,
        }
    }
}

/// One `/list` page as a peer answered it, with when it was heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listing {
    pub entries: Vec<ListedFile>,
    pub heard_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedFile {
    pub path: String,
    pub size: u64,
}

/// A file a peer attached to a message by reference rather than inline, for this node
/// to fetch. `staged` is where the fetch put it once it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReferenceClaim {
    pub path: String,
    pub message_id: String,
    pub staged: Option<PathBuf>,
}

/// An access grant a peer answered this node with. `expires` is `None` for a standing
/// grant, which never expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantClaim {
    pub path: String,
    pub expires: Option<SystemTime>,
}

impl GrantClaim {
    pub(crate) fn expired_at(&self, now: SystemTime) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// What one peer has told this node it may read: a path appears at most once per kind,
/// the newest word on it winning. Every entry remembers the identity behind the
/// destination so a forgotten identity takes its claims with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PeerClaims {
    identity: String,
    references: VecDeque<ReferenceClaim>,
    grants: VecDeque<GrantClaim>,
}

impl PeerClaims {
    pub(crate) fn references(&self) -> impl Iterator<Item = &ReferenceClaim> {
        self.references.iter()
    }

    pub(crate) fn grants(&self) -> impl Iterator<Item = &GrantClaim> {
        self.grants.iter()
    }

    /// Makes `identity_hex` the identity behind the destination. A rotated key announcing
    /// the same destination is a new peer to this node, so the claims the old identity
    /// held are dropped rather than re-attributed; the same identity, compared as hex
    /// the way `claim_count` reads it, keeps them.
    fn take_over(&mut self, identity_hex: &str) {
        if !self.identity.eq_ignore_ascii_case(identity_hex) {
            self.references.clear();
            self.grants.clear();
            self.identity = identity_hex.to_string();
        }
    }
}

/// An access request this node sent that the peer left pending: what was asked and of
/// whom, so the decision reply can be read when it settles the correlation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingAccessClaim {
    destination: String,
    identity: String,
    paths: Vec<String>,
}

/// The last status card, the last listing page and the claims per peer destination, so
/// a REPL or tool can show them without another round trip. Bounded per kind, oldest
/// insert out. Memory only: a restart forgets it all. The claims answer a fetch of a
/// one-time attachment this node already fetched before the peer is asked (see
/// `spent_attachment`); for any other fetch the peer's answer is what counts.
#[derive(Default)]
pub(crate) struct PeerMemory {
    cards: Recent<StatusCard>,
    lists: Recent<Listing>,
    /// Every path heard across the peer's listing pages since its last unprefixed
    /// first page, which starts the set again so a path the peer stopped sharing drops
    /// out.
    listed_paths: Recent<VecDeque<String>>,
    claims: Recent<PeerClaims>,
    /// Keyed by the access request id.
    pending_access: Recent<PendingAccessClaim>,
}

impl PeerMemory {
    pub(crate) fn remember_card(&self, destination_hex: &str, card: StatusCard) {
        self.cards
            .remember(destination_hex, card, LAST_CARD_CACHE_PEERS);
    }

    /// `from_the_start` is a page read with no cursor and no prefix.
    fn remember_list(&self, destination_hex: &str, listing: Listing, from_the_start: bool) {
        let mut paths = if from_the_start {
            VecDeque::new()
        } else {
            self.listed_paths.get(destination_hex).unwrap_or_default()
        };
        for entry in &listing.entries {
            paths.retain(|known| known != &entry.path);
            paths.push_back(entry.path.clone());
        }
        while paths.len() > LISTED_PATHS_PER_PEER {
            paths.pop_front();
        }
        self.listed_paths
            .remember(destination_hex, paths, LAST_LIST_CACHE_PEERS);
        self.lists
            .remember(destination_hex, listing, LAST_LIST_CACHE_PEERS);
    }

    fn was_listed(&self, destination_hex: &str, path: &str) -> bool {
        self.listed_paths
            .get(destination_hex)
            .is_some_and(|paths| paths.iter().any(|known| known == path))
    }

    /// `true` when a listing page or a claim from `destination_hex` is still remembered.
    fn has_answered(&self, destination_hex: &str) -> bool {
        self.lists.contains(destination_hex) || self.claims.contains(destination_hex)
    }

    /// The claims `identity_hex` holds at `destination_hex`; none when the entry there is
    /// another identity's. `take_over` drops an old identity's claims only when the new
    /// one first lends or grants, so until then this is what keeps them from being read
    /// as the new identity's word.
    pub(crate) fn claims_of(
        &self,
        destination_hex: &str,
        identity_hex: &str,
    ) -> Option<PeerClaims> {
        self.claims
            .get(destination_hex)
            .filter(|claims| claims.identity.eq_ignore_ascii_case(identity_hex))
    }

    #[cfg(test)]
    pub(crate) fn claims_for_tests(&self, destination_hex: &str) -> Option<PeerClaims> {
        self.claims.get(destination_hex)
    }

    /// How many references, grants and pending access requests the instances of
    /// `identity_hex` hold between them: what `forget_identity` would sweep.
    pub(crate) fn claim_count(&self, identity_hex: &str) -> usize {
        let identity = identity_hex.trim().to_ascii_lowercase();
        let claims = self.claims.sum_of(|claims| {
            if claims.identity.eq_ignore_ascii_case(&identity) {
                claims.references.len() + claims.grants.len()
            } else {
                0
            }
        });
        let pending = self
            .pending_access
            .sum_of(|pending| usize::from(pending.identity.eq_ignore_ascii_case(&identity)));
        claims + pending
    }

    /// Files a reference attachment on a message from `identity_hex` at `destination_hex`;
    /// a path the wire grammar refuses is dropped, since no fetch could name it. The same
    /// message heard again keeps a fetch already made; a new message is a fresh lend. A
    /// different identity at the destination starts with no claims: what the identity
    /// before it lent or granted is not its word.
    pub(crate) fn remember_reference(
        &self,
        destination_hex: &str,
        identity_hex: &str,
        message_id: &str,
        path: &str,
    ) {
        if WirePath::parse(path).is_err() {
            debug!(
                "Mesh message {message_id} from {} referenced a path outside the wire grammar; not remembered",
                short(identity_hex)
            );
            return;
        }
        self.claims
            .update(destination_hex, CLAIMS_CACHE_PEERS, |claims| {
                claims.take_over(identity_hex);
                let staged = claims
                    .references
                    .iter()
                    .find(|claim| claim.path == path && claim.message_id == message_id)
                    .and_then(|claim| claim.staged.clone());
                claims.references.retain(|claim| claim.path != path);
                claims.references.push_back(ReferenceClaim {
                    path: path.to_string(),
                    message_id: message_id.to_string(),
                    staged,
                });
                while claims.references.len() > CLAIMS_PER_PEER {
                    claims.references.pop_front();
                }
            });
    }

    /// Files a grant `identity_hex` at `destination_hex` answered for `path`; a path the
    /// wire grammar refuses is dropped, since no fetch could name it. A different identity
    /// at the destination starts with no claims, as for `remember_reference`.
    pub(crate) fn remember_grant(
        &self,
        destination_hex: &str,
        identity_hex: &str,
        path: &str,
        expires: Option<SystemTime>,
    ) {
        if WirePath::parse(path).is_err() {
            debug!(
                "Mesh grant from {} named a path outside the wire grammar; not remembered",
                short(identity_hex)
            );
            return;
        }
        self.claims
            .update(destination_hex, CLAIMS_CACHE_PEERS, |claims| {
                claims.take_over(identity_hex);
                claims.grants.retain(|claim| claim.path != path);
                claims.grants.push_back(GrantClaim {
                    path: path.to_string(),
                    expires,
                });
                while claims.grants.len() > CLAIMS_PER_PEER {
                    claims.grants.pop_front();
                }
            });
    }

    /// Keeps an access request the peer left pending until its decision reply settles
    /// the correlation `id`.
    pub(crate) fn remember_pending_access(
        &self,
        id: &str,
        destination_hex: &str,
        identity_hex: &str,
        paths: &[String],
    ) {
        self.pending_access.remember(
            id,
            PendingAccessClaim {
                destination: destination_hex.to_string(),
                identity: identity_hex.to_string(),
                paths: paths.to_vec(),
            },
            PENDING_ACCESS_CLAIMS,
        );
    }

    /// Drops the pending access request `id` unsettled, as when the wire answered it at
    /// once or not at all.
    pub(crate) fn forget_pending_access(&self, id: &str) {
        self.pending_access.take(id);
    }

    /// Reads the reply that settled the access request `id`, if one is waiting: a
    /// `granted` decision files a grant per path asked; a denial, an expiry this node
    /// cannot read or a reply carrying no decision at all drops the request.
    pub(crate) fn settle_pending_access(&self, id: &str, parts: &[Part]) {
        let Some(pending) = self.pending_access.take(id) else {
            return;
        };
        let Some(expires) = parts.iter().find_map(|part| granted_until(id, part)) else {
            return;
        };
        for path in &pending.paths {
            self.remember_grant(&pending.destination, &pending.identity, path, expires);
        }
    }

    /// A fetch of `path` from `destination_hex` landed at `staged`: the reference that
    /// named it is marked fetched and a one-off grant on it is spent.
    pub(crate) fn mark_fetched(&self, destination_hex: &str, path: &str, staged: &Path) {
        self.claims.edit_existing(destination_hex, |claims| {
            for claim in claims
                .references
                .iter_mut()
                .filter(|claim| claim.path == path)
            {
                claim.staged = Some(staged.to_path_buf());
            }
        });
        self.spend_grant(destination_hex, path);
    }

    /// The peer counted a fetch of `path` against the grant this node holds on it, so a
    /// one-off grant is spent. A standing grant stays.
    pub(crate) fn spend_grant(&self, destination_hex: &str, path: &str) {
        self.claims.edit_existing(destination_hex, |claims| {
            claims
                .grants
                .retain(|claim| claim.path != path || claim.expires.is_none());
        });
    }

    /// Drops every claim and pending access request of `identity_hex`, compared as
    /// canonical lower hex, and returns how many went: the `claim_count` of the identity
    /// before the sweep.
    pub(crate) fn forget_identity(&self, identity_hex: &str) -> usize {
        let identity = identity_hex.trim().to_ascii_lowercase();
        let claims = self
            .claims
            .forget_where(|claims| claims.identity.eq_ignore_ascii_case(&identity))
            .iter()
            .map(|claims| claims.references.len() + claims.grants.len())
            .sum::<usize>();
        let pending = self
            .pending_access
            .forget_where(|pending| pending.identity.eq_ignore_ascii_case(&identity))
            .len();
        claims + pending
    }

    /// Plants a listing as if `/list` had been heard, for the completion tests, which
    /// start a node and so run only on unix.
    #[cfg(all(test, unix))]
    pub(crate) fn remember_listing_for_tests(
        &self,
        destination_hex: &str,
        entries: Vec<ListedFile>,
        heard_at: SystemTime,
    ) {
        self.remember_list(destination_hex, Listing { entries, heard_at }, true);
    }
}

/// The debug line for a `granted` decision whose `expires` this node cannot read, after
/// the request id; shared with the reply path in `access`.
pub(crate) const UNREADABLE_GRANT_EXPIRY_DEBUG: &str =
    "was granted until an expiry this Coyote cannot read; the grant is not remembered";

/// The end of the grant a decision reply's `{"access": {"status", "expires"?}}` data
/// part carries: `Some(None)` for a standing grant, which names no `expires`. One
/// present but unreadable is no grant, since an end this node cannot tell cannot be
/// relied on.
fn granted_until(id: &str, part: &Part) -> Option<Option<SystemTime>> {
    let Part::Data { data } = part else {
        return None;
    };
    let access = data.get("access")?;
    if access.get("status")?.as_str()? != AccessDecision::Granted.wire_name() {
        return None;
    }
    match access.get("expires") {
        None => Some(None),
        Some(expires) => {
            let expires = expires.as_f64().and_then(grant_expires_at);
            if expires.is_none() {
                debug!(
                    "Mesh access request {} {UNREADABLE_GRANT_EXPIRY_DEBUG}",
                    short(id)
                );
            }
            expires.map(Some)
        }
    }
}

/// The wire's unix-seconds expiry as a time, or `None` when it is not one: not finite,
/// negative, or past what a calendar timestamp can hold, so no time that cannot be
/// rendered is ever stored.
pub(crate) fn grant_expires_at(expires: f64) -> Option<SystemTime> {
    let since_epoch = Duration::try_from_secs_f64(expires).ok()?;
    let secs = i64::try_from(since_epoch.as_secs()).ok()?;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, since_epoch.subsec_nanos())?;
    UNIX_EPOCH.checked_add(since_epoch)
}

/// Why a peer may have answered `not_shared`, read from what this node remembers about
/// it; the peer itself never says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSharedReason {
    /// The path was a one-time attachment this node has already fetched.
    AlreadyFetched {
        message_id: String,
        staged: PathBuf,
    },
    /// The grant this node held on the path ran out.
    GrantExpired {
        expires: SystemTime,
    },
    /// The peer serves no `/fetch` at all; never read from a `not_shared` answer, only
    /// from the refusal that says so.
    PeerWithoutFetch,
    Unknown,
}

/// The first thing `memory` knows that explains a `not_shared` answer for `path` from
/// `identity_hex` at `destination_hex`: a fetched reference, then an expired grant. The
/// identity is the one the peer table holds for the destination, so another identity's
/// claims there explain nothing.
pub(crate) fn not_shared_reason(
    memory: &PeerMemory,
    destination_hex: &str,
    identity_hex: &str,
    path: &str,
    now: SystemTime,
) -> NotSharedReason {
    let claims = memory
        .claims_of(destination_hex, identity_hex)
        .unwrap_or_default();
    if let Some((message_id, staged)) = claims
        .references()
        .filter(|claim| claim.path == path)
        .find_map(|claim| Some((claim.message_id.clone(), claim.staged.clone()?)))
    {
        return NotSharedReason::AlreadyFetched { message_id, staged };
    }
    if let Some(expires) = claims
        .grants()
        .filter(|claim| claim.path == path && claim.expired_at(now))
        .find_map(|claim| claim.expires)
    {
        return NotSharedReason::GrantExpired { expires };
    }
    NotSharedReason::Unknown
}

/// The `AlreadyFetched` answer `memory` gives for `path` before the peer is asked: a
/// one-time attachment from `identity_hex` at `destination_hex` that this node already
/// fetched. Anything that says the peer may still serve the path keeps the answer
/// `None` so the fetch goes out: an attachment of the path still waiting to be fetched,
/// a grant on it that has not run out, or the path on any listing page heard since the
/// peer's last unprefixed first page.
pub(crate) fn spent_attachment(
    memory: &PeerMemory,
    destination_hex: &str,
    identity_hex: &str,
    path: &str,
    now: SystemTime,
) -> Option<NotSharedReason> {
    let claims = memory.claims_of(destination_hex, identity_hex)?;
    let references: Vec<&ReferenceClaim> = claims
        .references()
        .filter(|claim| claim.path == path)
        .collect();
    if references.iter().any(|claim| claim.staged.is_none()) {
        return None;
    }
    let (message_id, staged) = references
        .iter()
        .find_map(|claim| Some((claim.message_id.clone(), claim.staged.clone()?)))?;
    let granted = claims
        .grants()
        .any(|claim| claim.path == path && !claim.expired_at(now));
    if granted || memory.was_listed(destination_hex, path) {
        return None;
    }
    Some(NotSharedReason::AlreadyFetched { message_id, staged })
}

/// Appended to an `AlreadyFetched` refusal when the staged copy has since been
/// removed, by the REPL and the tool alike.
pub(crate) const GONE_COPY_TAIL: &str = " That copy is no longer at that path.";

/// The refusal the REPL prints for a `not_shared` answer: `peer` names the session as
/// `<user> / <session> (<dest8>)`, `dest8` is the short destination a command takes,
/// `shown` the path as the REPL displays it and `path` the raw one a `.mesh files allow`
/// would take. The name, the paths and the staged location are the peer's words, so they
/// are quoted as they stand while the rest follows the command prefix.
pub(crate) fn not_shared_sentence(
    peer: &str,
    dest8: &str,
    shown: &str,
    path: &str,
    reason: &NotSharedReason,
) -> NoticeText {
    let quoted = [("peer", peer), ("shown", shown), ("path", path)];
    match reason {
        NotSharedReason::AlreadyFetched { staged, .. } => NoticeText::from_template(
            "`{shown}` was a one-time attachment from {peer} and you already fetched it (staged at {staged}). Ask for it again with .mesh messaging send {dest8} if you need a fresh copy.",
            &[("dest8", dest8)],
            &[
                ("peer", peer),
                ("shown", shown),
                ("staged", &staged.display().to_string()),
            ],
        ),
        NotSharedReason::GrantExpired { expires } => NoticeText::from_template(
            "The grant for `{shown}` from {peer} expired at {expires}; ask again with mesh__request_access, or ask the user of {peer} to run .mesh files allow {path}.",
            &[("expires", &rfc3339_utc(*expires))],
            &quoted,
        ),
        NotSharedReason::PeerWithoutFetch => NoticeText::from_template(
            "{peer} does not share files; it may run an older Coyote or have sharing off. .mesh people info {dest8} shows what its last status card advertises; ask the user of {peer} to upgrade or turn sharing on, then try again.",
            &[("dest8", dest8)],
            &[("peer", peer)],
        ),
        NotSharedReason::Unknown => NoticeText::from_template(
            "{peer} did not serve `{shown}`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of {peer} to run .mesh files allow {path}, or let the model request access with mesh__request_access.",
            &[],
            &quoted,
        ),
    }
}

/// The `message` the mesh__fetch tool gives the model for a `not_shared` answer: each
/// arm names the one thing to do next and the `mesh__request_access` call the result's
/// `next_action` spells out. `PeerWithoutFetch` reads as `Unknown`, since a `not_shared`
/// answer never carries it; the tool reports a peer without file service from the
/// refusal that says so. `peer` names the session in local words only.
pub(crate) fn not_shared_tool_message(peer: &str, shown: &str, reason: &NotSharedReason) -> String {
    match reason {
        NotSharedReason::AlreadyFetched { .. } => format!(
            "`{shown}` was a one-time attachment from {peer} and you already fetched it; read it at `already_staged_at`. A fresh copy needs that session to attach it again; the mesh__request_access call in next_action asks its human."
        ),
        NotSharedReason::GrantExpired { expires } => format!(
            "The grant for `{shown}` from {peer} expired at {expires}; ask again with the mesh__request_access call in next_action; its human decides.",
            expires = rfc3339_utc(*expires)
        ),
        NotSharedReason::PeerWithoutFetch | NotSharedReason::Unknown => format!(
            "{peer} did not serve `{shown}`: either it is not shared with you or it does not exist there - a session never says which. Ask for it with the mesh__request_access call in next_action; its human decides. Do not ask that session's envoy for the file in free text."
        ),
    }
}

/// The mesh__fetch tool's `message` for a spent attachment `spent_attachment` answered
/// before the peer was asked; the result's `next_action` is the mesh__list call named
/// here, since only a fresh listing can show the peer serving the path another way.
pub(crate) fn spent_attachment_tool_message(
    peer: &str,
    shown: &str,
    staged_present: bool,
) -> String {
    let gone = if staged_present { "" } else { GONE_COPY_TAIL };
    format!(
        "`{shown}` was a one-time attachment from {peer} and you already fetched it; read it at `already_staged_at`.{gone} This was answered from your own records without asking that session. If it now shares the file some other way, a mesh__list call that lists the path (start with the one in next_action and follow its cursor if needed) lets a fetch after that ask the session; a fresh one-time copy needs that session to attach it again, which mesh__request_access asks its human for."
    )
}

struct Recent<T> {
    entries: parking_lot::Mutex<VecDeque<(String, T)>>,
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self {
            entries: parking_lot::Mutex::new(VecDeque::new()),
        }
    }
}

impl<T: Clone> Recent<T> {
    fn remember(&self, key: &str, value: T, capacity: usize) {
        let mut entries = self.entries.lock();
        entries.retain(|(known, _)| known != key);
        entries.push_back((key.to_string(), value));
        while entries.len() > capacity {
            entries.pop_front();
        }
    }

    fn get(&self, key: &str) -> Option<T> {
        self.entries
            .lock()
            .iter()
            .find(|(known, _)| known == key)
            .map(|(_, value)| value.clone())
    }

    fn contains(&self, key: &str) -> bool {
        self.entries.lock().iter().any(|(known, _)| known == key)
    }

    fn take(&self, key: &str) -> Option<T> {
        let mut entries = self.entries.lock();
        let at = entries.iter().position(|(known, _)| known == key)?;
        entries.remove(at).map(|(_, value)| value)
    }

    fn forget_where(&self, mut gone: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut entries = self.entries.lock();
        let (removed, kept): (Vec<_>, Vec<_>) =
            entries.drain(..).partition(|(_, value)| gone(value));
        entries.extend(kept);
        removed.into_iter().map(|(_, value)| value).collect()
    }

    fn sum_of(&self, count: impl Fn(&T) -> usize) -> usize {
        self.entries
            .lock()
            .iter()
            .map(|(_, value)| count(value))
            .sum()
    }

    /// Edits the entry under `key` where there is one, leaving its place in the order.
    fn edit_existing(&self, key: &str, edit: impl FnOnce(&mut T)) {
        let mut entries = self.entries.lock();
        if let Some((_, value)) = entries.iter_mut().find(|(known, _)| known == key) {
            edit(value);
        }
    }
}

impl<T: Default> Recent<T> {
    /// Edits the entry under `key` in place, starting one when there is none, and makes
    /// it the newest.
    fn update(&self, key: &str, capacity: usize, edit: impl FnOnce(&mut T)) {
        let mut entries = self.entries.lock();
        let mut value = entries
            .iter()
            .position(|(known, _)| known == key)
            .and_then(|at| entries.remove(at))
            .map_or_else(T::default, |(_, value)| value);
        edit(&mut value);
        entries.push_back((key.to_string(), value));
        while entries.len() > capacity {
            entries.pop_front();
        }
    }
}

impl MeshRuntime {
    /// A request failure as a listing or fetch reports it: the peer's `NoAccess` or its
    /// silence once the link came up names which side has not trusted whom; anything else
    /// is the transport's to describe. Silence from a peer this node has heard a listing
    /// or a claim from since it started is the transport's too: that peer answered this
    /// instance, so it trusts it, and a retry is the step.
    fn fetch_failure(&self, destination: &DestinationDesc, err: RequestError) -> FileShareError {
        let dest_hex = destination.address_hash.to_hex_string();
        match err {
            err if err.is_access_refusal() => {
                FileShareError::Declined(self.decline(DeclineKind::Refused, &dest_hex))
            }
            RequestError::Timeout { .. } if !self.memory().has_answered(&dest_hex) => {
                FileShareError::Declined(self.decline(DeclineKind::Silent, &dest_hex))
            }
            err => FileShareError::Transport(err),
        }
    }

    /// One page of the files the peer `route` leads to shares with this node, answered live
    /// or not at all. A page that was read is remembered for `last_listing`.
    pub(crate) async fn list_shares(
        &self,
        route: Route,
        prefix: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<SharesPage, FileShareError> {
        let destination = &route.desc;
        let body = Value::Map(vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (
                Value::from("prefix"),
                prefix.map_or(Value::Nil, Value::from),
            ),
            (
                Value::from("cursor"),
                cursor.map_or(Value::Nil, Value::from),
            ),
        ]);
        let options = route.options(self.request_timeouts().raise(RequestOptions {
            request_timeout: PEER_REQUEST_TIMEOUT,
            link_timeout: PEER_LINK_TIMEOUT,
            path_requested: false,
            foreground: false,
        }));
        let reply = self
            .request(destination, LIST_PATH, body, options)
            .await
            .map_err(|err| self.fetch_failure(destination, err))?;
        if DispatchError::from_value(&reply).is_some() {
            return Err(FileShareError::NotServed);
        }
        let destination_hex = destination.address_hash.to_hex_string();
        let page = SharesPage::from_value(&reply, short(&destination_hex))?;
        self.memory().remember_list(
            &destination_hex,
            Listing {
                entries: page
                    .entries
                    .iter()
                    .map(|entry| ListedFile {
                        path: entry.path.clone(),
                        size: entry.size,
                    })
                    .collect(),
                heard_at: SystemTime::now(),
            },
            prefix.is_none() && cursor.is_none(),
        );
        Ok(page)
    }

    /// Fetches `path` from `destination` and stages the bytes under this instance's inbox,
    /// or returns the peer's typed answer. `if_sha256` is the hash this node already
    /// holds, so an unchanged file comes back as `NotModified` without its bytes.
    pub(crate) async fn fetch_file(
        &self,
        route: Route,
        path: &str,
        if_sha256: Option<[u8; 32]>,
    ) -> Result<Fetched, FileShareError> {
        let destination = &route.desc;
        let wire_path = match WirePath::parse(path) {
            Ok(wire_path) => wire_path,
            Err(invalid) => {
                return Ok(Fetched::InvalidPath {
                    rule: invalid.rule.to_string(),
                });
            }
        };
        let body = Value::Map(vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (Value::from("path"), Value::from(path)),
            (
                Value::from("if_sha256"),
                if_sha256.map_or(Value::Nil, |hash| Value::Binary(hash.to_vec())),
            ),
        ]);
        let options = route.options(RequestOptions {
            request_timeout: FILE_FETCH_REQUEST_TIMEOUT,
            link_timeout: PEER_LINK_TIMEOUT,
            path_requested: false,
            foreground: false,
        });
        let reply = self
            .request(destination, FETCH_PATH, body, options)
            .await
            .map_err(|err| self.fetch_failure(destination, err))?;
        match read_fetch_reply(&reply)? {
            FetchReply::Ok {
                bytes,
                size,
                sha256: digest,
            } => {
                let peer_destination = destination.address_hash.to_hex_string();
                // The peer counted the serve, so the use is gone whether or not staging
                // succeeds; the reference stays unfetched until something lands.
                self.memory().spend_grant(&peer_destination, path);
                let staging = self.inbox_staging();
                let staged_under = peer_destination.clone();
                let staged = tokio::task::spawn_blocking(move || {
                    staging.stage(&staged_under, &wire_path, &digest, &bytes)
                })
                .await
                .map_err(|err| FileShareError::Stage(StageError::Io(err.into())))?
                .map_err(FileShareError::Stage)?;
                self.memory().mark_fetched(&peer_destination, path, &staged);
                Ok(Fetched::Staged {
                    path: staged,
                    size,
                    sha256: digest,
                })
            }
            FetchReply::NotModified { sha256 } => {
                // The peer counts a hash match as the fetch, so the grant use is gone
                // here too; nothing was staged, so the reference stays as it was.
                self.memory()
                    .spend_grant(&destination.address_hash.to_hex_string(), path);
                Ok(Fetched::NotModified { sha256 })
            }
            FetchReply::NotShared => Ok(Fetched::NotShared),
            FetchReply::InvalidPath { rule } => Ok(Fetched::InvalidPath { rule }),
            FetchReply::TooLarge { limit } => Ok(Fetched::TooLarge { limit }),
        }
    }

    /// The status card `destination` last answered with, if it is among the last
    /// `LAST_CARD_CACHE_PEERS` peers asked.
    pub(crate) fn last_card(&self, destination_hex: &str) -> Option<StatusCard> {
        self.memory().cards.get(destination_hex)
    }

    /// The last listing page `destination` answered with, sizes and when it was heard
    /// included, if it is among the last `LAST_LIST_CACHE_PEERS` peers listed.
    pub(crate) fn last_listing(&self, destination_hex: &str) -> Option<Listing> {
        self.memory().lists.get(destination_hex)
    }
}

#[cfg(test)]
mod no_answer_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// How a listing or a fetch reports each way a request can end without a reply: the
    /// peer's silence on a link that came up names the remedy on the peer's side, its
    /// `NoAccess` keeps the refusal sentence, and a link that never came up stays the
    /// transport's to describe.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silence_after_the_link_came_up_is_reported_as_no_answer() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-no-answer").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let own = runtime.current_destination_hash();
        let after = Duration::from_secs(2);

        let silent = runtime.fetch_failure(
            &desc,
            RequestError::Timeout {
                path: FETCH_PATH.to_string(),
                after,
            },
        );
        let FileShareError::Declined(no_answer) = &silent else {
            panic!("{silent:?}");
        };
        let who = runtime
            .owner_namer()
            .who(runtime.identity_at(&to).as_deref(), &to)
            .to_string();
        assert_eq!(
            *no_answer,
            PeerDecline::silent(&to, own.clone()).named(Some(&who))
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"{who}\": most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session).",
            )
        );

        let refused = runtime.fetch_failure(&desc, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            refused.to_string(),
            runtime.decline(DeclineKind::Refused, &to).to_string()
        );

        let never_linked = runtime.fetch_failure(
            &desc,
            RequestError::LinkActivationTimeout {
                path: LIST_PATH.to_string(),
                after,
                recently_seen: false,
                retried_to: None,
            },
        );
        assert!(
            matches!(
                never_linked,
                FileShareError::Transport(RequestError::LinkActivationTimeout { .. })
            ),
            "{never_linked:?}"
        );
        assert_eq!(
            never_linked.to_string(),
            "No mesh link to that session came up within 2.0s. Try again in a minute; `.mesh people list` shows when that session was last heard."
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod listed_then_timeout_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// A peer that answered a listing, or lent this node a file, has trusted this
    /// instance, so its silence on a later request is a transport hiccup to retry, never
    /// the distrust a silent stranger is reported as.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listed_then_the_fetch_timed_out() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-listed").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let timed_out = RequestError::Timeout {
            path: FETCH_PATH.to_string(),
            after: Duration::from_secs(2),
        };
        runtime.memory().remember_listing_for_tests(
            &to,
            vec![ListedFile {
                path: "docs/a.md".to_string(),
                size: 3,
            }],
            SystemTime::now(),
        );

        let after_listing = runtime.fetch_failure(&desc, timed_out.clone());

        assert!(
            matches!(&after_listing, FileShareError::Transport(err) if *err == timed_out),
            "{after_listing:?}"
        );
        assert_eq!(
            after_listing.to_string(),
            format!("{timed_out}. {}.", request_remedy(&timed_out))
        );
        assert!(
            !after_listing.to_string().contains("trusted"),
            "{after_listing}"
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lent_a_file_then_the_fetch_timed_out() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-lent").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let timed_out = RequestError::Timeout {
            path: FETCH_PATH.to_string(),
            after: Duration::from_secs(2),
        };
        runtime
            .memory()
            .remember_reference(&to, &"cc".repeat(16), "message-1", "docs/a.md");

        let after_claim = runtime.fetch_failure(&desc, timed_out.clone());

        assert!(
            matches!(&after_claim, FileShareError::Transport(err) if *err == timed_out),
            "{after_claim:?}"
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
    use crate::hooks::HookEvent;
    use crate::mesh::card::build_card;
    use crate::mesh::events::{RecordingHookSink, env_value, one_fire};
    use crate::mesh::mesh_config_dir;
    use crate::mesh::request::{FETCH_PATH, LIST_PATH, PathHash, RequestId, ResponseFrame};
    use crate::mesh::test_support::{TempDir, map};
    use crate::mesh::wire_path::WIRE_PATH_MAX_BYTES;
    #[cfg(unix)]
    use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};
    use rns_transport::destination::link::LinkId;
    use rns_transport::hash::AddressHash;
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    use rns_transport::rand_core::OsRng;
    use rns_transport::resource::MAX_EFFICIENT_SIZE;
    use std::fs;

    const GRANT_ID: &str = "0123456789abcdef";

    struct TestSource {
        root: Option<PathBuf>,
        serving: Option<Arc<FetchServing>>,
    }

    impl ShareSource for TestSource {
        fn share_root(&self) -> Option<PathBuf> {
            self.root.clone()
        }

        fn serving(&self) -> Option<Arc<FetchServing>> {
            self.serving.clone()
        }
    }

    struct FailingReader;

    impl FileReader for FailingReader {
        fn read_bounded(&self, _file: fs::File, _limit: u64) -> std::io::Result<Vec<u8>> {
            Err(std::io::Error::other("the disk went away"))
        }
    }

    /// Hands back `limit` bytes whatever the file holds, as a file that grew past the
    /// limit between the stat and the read would.
    struct GrowingReader;

    impl FileReader for GrowingReader {
        fn read_bounded(&self, _file: fs::File, limit: u64) -> std::io::Result<Vec<u8>> {
            Ok(vec![b'x'; limit as usize])
        }
    }

    /// A share root under a temp dir with the global share list beside it, served to one
    /// peer through handlers that see the root and the serving state.
    struct Fixture {
        _tmp: TempDir,
        root: PathBuf,
        serving: Arc<FetchServing>,
        source: Arc<TestSource>,
        identity: TransportIdentity,
        destination: String,
    }

    impl Fixture {
        fn new(tag: &str, max_bytes: u64, allow: &[&str]) -> Self {
            Self::with_inbox_dir(tag, max_bytes, allow, None)
        }

        /// `inbox_dir` is relative to the share root, standing in for a
        /// `mesh.fetch.inbox_dir` the operator pointed inside a shared workspace.
        fn with_inbox_dir(
            tag: &str,
            max_bytes: u64,
            allow: &[&str],
            inbox_dir: Option<&str>,
        ) -> Self {
            let tmp = TempDir::new(tag);
            let root = tmp.path.join("workspace");
            fs::create_dir_all(&root).unwrap();
            write_allow(&tmp, allow);
            let serving = serving_for(&tmp, max_bytes, inbox_dir.map(|dir| root.join(dir)));
            let source = Arc::new(TestSource {
                root: Some(root.clone()),
                serving: Some(Arc::clone(&serving)),
            });
            let (identity, destination) = anyone();
            Self {
                _tmp: tmp,
                root,
                serving,
                source,
                identity,
                destination,
            }
        }

        fn file(&self, relative: &str, bytes: &[u8]) {
            let path = self.root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn weak_source(&self) -> Weak<dyn ShareSource> {
            Arc::downgrade(&self.source) as Weak<dyn ShareSource>
        }

        fn admitted(&self, path: &str, body: Value) -> AdmittedRequest {
            admitted(path, body, &self.identity, &self.destination)
        }

        async fn fetch(&self, path: &str, if_sha256: Option<[u8; 32]>) -> Reply {
            self.fetch_with(FetchHandler::new(self.weak_source()), path, if_sha256)
                .await
        }

        async fn fetch_with(
            &self,
            handler: FetchHandler,
            path: &str,
            if_sha256: Option<[u8; 32]>,
        ) -> Reply {
            handler
                .handle(self.admitted(FETCH_PATH, fetch_body(path, if_sha256)))
                .await
        }

        async fn list(&self, prefix: Option<&str>, cursor: Option<&str>) -> Value {
            let reply = ListHandler::new(self.weak_source())
                .handle(self.admitted(LIST_PATH, list_body(prefix, cursor)))
                .await;
            value_of(reply)
        }

        fn grant(&self, paths: &[&str]) {
            let paths: Vec<String> = paths.iter().map(|path| (*path).to_string()).collect();
            self.serving
                .grants()
                .grant(GRANT_ID, &self.destination, &paths, None, SystemTime::now())
                .unwrap();
        }
    }

    fn serving_for(tmp: &TempDir, max_bytes: u64, inbox_dir: Option<PathBuf>) -> Arc<FetchServing> {
        let cache_dir = tmp.path.join("cache");
        Arc::new(FetchServing::new(
            tmp.path.join("config"),
            cache_dir.clone(),
            inbox_dir,
            max_bytes,
            GrantStore::new(&cache_dir, "inst"),
            MeshHooks::default(),
        ))
    }

    /// Writes the global share list allowing `patterns`; none leaves the list absent.
    fn write_allow(tmp: &TempDir, patterns: &[&str]) {
        if patterns.is_empty() {
            return;
        }
        let path = mesh_config_dir(&tmp.path.join("config")).join("shares.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = String::from("version: 1\nallow:\n");
        for pattern in patterns {
            text.push_str(&format!("- pattern: '{pattern}'\n"));
        }
        fs::write(path, text).unwrap();
    }

    fn anyone() -> (TransportIdentity, String) {
        (
            TransportIdentity::new_from_rand(OsRng),
            hex_lower(&[0x2b; 16]),
        )
    }

    fn admitted(
        path: &str,
        body: Value,
        identity: &TransportIdentity,
        destination: &str,
    ) -> AdmittedRequest {
        AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(path),
            body,
        }
    }

    fn fetch_body(path: &str, if_sha256: Option<[u8; 32]>) -> Value {
        map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("path", Value::from(path)),
            (
                "if_sha256",
                if_sha256.map_or(Value::Nil, |hash| Value::Binary(hash.to_vec())),
            ),
        ])
    }

    fn list_body(prefix: Option<&str>, cursor: Option<&str>) -> Value {
        map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("prefix", prefix.map_or(Value::Nil, Value::from)),
            ("cursor", cursor.map_or(Value::Nil, Value::from)),
        ])
    }

    fn value_of(reply: Reply) -> Value {
        match reply {
            Reply::Value(value) | Reply::Settled { value, .. } => value,
            Reply::Code(code) => panic!("refused with {code:?}"),
            Reply::Silent => panic!("answered with silence"),
        }
    }

    /// The value of a settled reply once the server has reported it sent.
    fn sent(reply: Reply) -> Value {
        let Reply::Settled { value, settlement } = reply else {
            panic!("an ok reply settles on send");
        };
        settlement.sent();
        value
    }

    fn field_of<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        MapReader::of(value, Dupes::FirstWins).unwrap().get(key)
    }

    fn status_of(reply: &Reply) -> &str {
        let value = match reply {
            Reply::Value(value) | Reply::Settled { value, .. } => value,
            Reply::Code(code) => panic!("refused with {code:?}"),
            Reply::Silent => panic!("answered with silence"),
        };
        field_of(value, "status").and_then(text_of).unwrap()
    }

    fn entry_paths(page: &Value) -> Vec<String> {
        field_of(page, "entries")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|entry| {
                field_of(entry, "path")
                    .and_then(text_of)
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn next_of(page: &Value) -> Option<String> {
        field_of(page, "next").and_then(text_of).map(str::to_string)
    }

    fn encoded(reply: Reply) -> Vec<u8> {
        ResponseFrame::new(RequestId::from([1u8; 16]), value_of(reply)).encode()
    }

    fn sha256_of(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    #[tokio::test]
    async fn only_the_effective_share_set_is_listed() {
        let fx = Fixture::new("fetch-list-effective", MAX_FETCH_FILE_BYTES, &["docs/a.md"]);
        fx.file("docs/a.md", b"a");
        for n in 1..=9 {
            fx.file(&format!("docs/b{n}.md"), b"b");
        }
        fx.file("src/x.rs", b"x");

        let page = fx.list(None, None).await;

        assert_eq!(entry_paths(&page), ["docs/a.md"]);
        assert_eq!(next_of(&page), None);
    }

    /// Four hundred entries fit the share set's page but not the wire: the page is cut
    /// where the next entry would overflow the frame, and the cursor resumes after it.
    #[tokio::test]
    async fn a_list_page_is_cut_by_encoded_bytes_before_the_entry_count() {
        let fx = Fixture::new("fetch-list-cut", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        let deep = ["a", "b", "c", "d"].map(|c| c.repeat(200)).join("/");
        let all: Vec<String> = (0..400).map(|n| format!("docs/{deep}/{n:03}.md")).collect();
        for path in &all {
            assert!(path.len() <= WIRE_PATH_MAX_BYTES);
            fx.file(path, b"x");
        }

        let first = fx.list(None, None).await;

        let frame = ResponseFrame::new(RequestId::from([1u8; 16]), first.clone()).encode();
        assert!(
            frame.len() <= MAX_REQUEST_PAYLOAD_BYTES,
            "{} bytes",
            frame.len()
        );
        let kept = entry_paths(&first);
        assert!(
            !kept.is_empty() && kept.len() < all.len(),
            "{} entries",
            kept.len()
        );
        assert_eq!(kept, all[..kept.len()]);
        let cursor = next_of(&first).unwrap();
        assert_eq!(cursor, shares::list_cursor(kept.last().unwrap()));

        let second = fx.list(None, Some(&cursor)).await;

        assert_eq!(entry_paths(&second), all[kept.len()..]);
        assert_eq!(next_of(&second), None);
    }

    #[tokio::test]
    async fn a_malformed_list_or_fetch_body_is_refused_with_invalid_data() {
        let fx = Fixture::new("fetch-malformed", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        fx.file("docs/a.md", b"a");
        let v = || ("v", Value::from(PEER_WIRE_VERSION));
        let fetches = [
            map(vec![
                ("v", Value::from(2u64)),
                ("path", Value::from("docs/a.md")),
            ]),
            Value::Nil,
            map(vec![v(), ("path", Value::from(5u64))]),
            map(vec![
                v(),
                ("path", Value::from("docs/a.md")),
                ("if_sha256", Value::Binary(vec![0; 31])),
            ]),
        ];
        for body in fetches {
            let reply = FetchHandler::new(fx.weak_source())
                .handle(fx.admitted(FETCH_PATH, body.clone()))
                .await;
            assert!(
                matches!(reply, Reply::Code(RefusalCode::InvalidData)),
                "{body:?}"
            );
        }
        let lists = [
            map(vec![("v", Value::from(2u64))]),
            Value::Nil,
            map(vec![v(), ("cursor", Value::from("c".repeat(65)))]),
            map(vec![v(), ("prefix", Value::from(3u64))]),
        ];
        for body in lists {
            let reply = ListHandler::new(fx.weak_source())
                .handle(fx.admitted(LIST_PATH, body.clone()))
                .await;
            assert!(
                matches!(reply, Reply::Code(RefusalCode::InvalidData)),
                "{body:?}"
            );
        }

        let lenient_fetch = map(vec![
            v(),
            ("path", Value::from("docs/a.md")),
            ("colour", Value::from("blue")),
        ]);
        let reply = FetchHandler::new(fx.weak_source())
            .handle(fx.admitted(FETCH_PATH, lenient_fetch))
            .await;
        assert_eq!(status_of(&reply), "ok");
        let lenient_list = map(vec![v(), ("colour", Value::from("blue"))]);
        let reply = ListHandler::new(fx.weak_source())
            .handle(fx.admitted(LIST_PATH, lenient_list))
            .await;
        assert_eq!(entry_paths(&value_of(reply)), ["docs/a.md"]);
    }

    #[tokio::test]
    async fn not_shared_is_byte_identical_for_a_nonexistent_and_an_unshared_path() {
        let fx = Fixture::new(
            "fetch-not-shared-alike",
            MAX_FETCH_FILE_BYTES,
            &["docs/**", ".env"],
        );
        fx.file("src/x.rs", b"x");
        fx.file(".env", b"SECRET=1");

        let mut encodings = Vec::new();
        for path in ["docs/missing.md", "src/x.rs", ".env"] {
            let reply = fx.fetch(path, None).await;
            assert_eq!(status_of(&reply), "not_shared", "{path}");
            encodings.push(encoded(reply));
        }

        assert_eq!(encodings[0], encodings[1]);
        assert_eq!(encodings[0], encodings[2]);
    }

    #[tokio::test]
    async fn invalid_path_is_answered_before_the_filesystem_is_touched() {
        let fx = Fixture::new("fetch-invalid-first", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        fs::remove_dir(&fx.root).unwrap();

        for (path, rule) in [("../x", "segment"), ("a\\b", "backslash")] {
            let reply = fx.fetch(path, None).await;
            assert_eq!(status_of(&reply), "invalid_path", "{path}");
            assert_eq!(
                field_of(&value_of(reply), "rule").and_then(text_of),
                Some(rule)
            );
        }

        assert!(!fx.root.exists());
    }

    #[tokio::test]
    async fn too_large_carries_the_local_limit_and_not_modified_carries_no_body() {
        let fx = Fixture::new("fetch-limit-and-not-modified", 16, &["docs/**"]);
        fx.file("docs/big.md", &[b'x'; 17]);
        let bytes = b"0123456789";
        fx.file("docs/small.md", bytes);

        let reply = fx.fetch("docs/big.md", None).await;
        assert_eq!(status_of(&reply), "too_large");
        assert_eq!(
            field_of(&value_of(reply), "limit").and_then(Value::as_u64),
            Some(16)
        );

        let reply = fx.fetch("docs/small.md", Some(sha256_of(bytes))).await;
        assert_eq!(status_of(&reply), "not_modified");
        let value = value_of(reply);
        assert_eq!(
            field_of(&value, "sha256"),
            Some(&Value::Binary(sha256_of(bytes).to_vec()))
        );
        assert_eq!(field_of(&value, "bytes"), None);
        assert_eq!(field_of(&value, "size"), None);

        let reply = fx.fetch("docs/small.md", Some([0; 32])).await;
        assert_eq!(status_of(&reply), "ok");
        let value = value_of(reply);
        assert_eq!(field_of(&value, "size").and_then(Value::as_u64), Some(10));
        assert_eq!(
            field_of(&value, "bytes"),
            Some(&Value::Binary(bytes.to_vec()))
        );
    }

    /// `max_bytes` alone is what a request is held to and what `too_large` reports, with
    /// no cap at one Resource segment: a file exactly at a limit above one segment is served
    /// whole, in a response frame the transport splits.
    #[tokio::test]
    async fn a_file_above_max_bytes_is_too_large_with_that_limit() {
        let limit = crate::mesh::test_support::MULTI_SEGMENT_BYTES;
        let fx = Fixture::new("fetch-max-bytes", limit as u64, &["docs/**"]);
        fx.file("docs/over.bin", &vec![0x5a; limit + 1]);
        let at_limit = vec![0xa5; limit];
        fx.file("docs/at.bin", &at_limit);

        let reply = fx.fetch("docs/over.bin", None).await;
        assert_eq!(status_of(&reply), "too_large");
        assert_eq!(
            field_of(&value_of(reply), "limit").and_then(Value::as_u64),
            Some(limit as u64)
        );

        let reply = fx.fetch("docs/at.bin", None).await;
        assert_eq!(status_of(&reply), "ok");
        let value = value_of(reply);
        assert_eq!(field_of(&value, "bytes"), Some(&Value::Binary(at_limit)));
        let frame = ResponseFrame::new(RequestId::from([1u8; 16]), value).encode();
        assert!(
            frame.len() > MAX_EFFICIENT_SIZE,
            "a {}-byte frame fits one segment of {MAX_EFFICIENT_SIZE}; the limit under test is meant to exceed it",
            frame.len()
        );
    }

    /// What a fetch shows and logs for a peer that refused it and for one that stayed
    /// silent, word for word; the log line names the peer by its short hash alone.
    #[test]
    fn a_refused_and_a_silent_fetch_show_and_log_their_sentences_word_for_word() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let refused = FileShareError::Declined(PeerDecline::refused(
            &destination,
            Some("Ann / laptop"),
            own.clone(),
        ));
        let silent = FileShareError::Declined(
            PeerDecline::silent(&destination, own.clone()).named(Some("Ann / laptop")),
        );

        assert_eq!(
            refused.to_string(),
            format!(
                "\"Ann / laptop\" (abababab) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            refused.log_text(),
            format!(
                "abababab refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"Ann / laptop\" (abababab): most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
        assert_eq!(
            silent.log_text(),
            format!(
                "no answer from abababab: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
    }

    /// The response frame codec is size-agnostic: an `ok` reply above one Resource segment
    /// encodes and decodes back byte-exact.
    #[test]
    fn an_ok_reply_above_one_segment_encodes_and_decodes_byte_exact() {
        let bytes = vec![0xffu8; crate::mesh::test_support::MULTI_SEGMENT_BYTES];
        let digest = sha256_of(&bytes);
        let frame = ResponseFrame::new(
            RequestId::from([0xeeu8; 16]),
            status_reply(
                "ok",
                vec![
                    ("size", Value::from(bytes.len() as u64)),
                    ("sha256", Value::Binary(digest.to_vec())),
                    ("bytes", Value::Binary(bytes.clone())),
                ],
            ),
        );
        let encoded = frame.encode();
        assert!(encoded.len() > MAX_EFFICIENT_SIZE);
        let decoded = ResponseFrame::decode(&encoded).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(
            field_of(decoded.body(), "bytes"),
            Some(&Value::Binary(bytes))
        );
    }

    /// `fetch_file` waits `FILE_FETCH_REQUEST_TIMEOUT` for its reply where `list_shares`
    /// waits a status round trip: a file is a Resource that takes minutes on a slow
    /// interface. Also checked by `expected_constants_render_to_the_pinned_literal_sequence`.
    #[cfg(unix)]
    #[test]
    fn a_file_fetch_waits_two_minutes_where_a_listing_waits_a_round_trip() {
        assert_eq!(FILE_FETCH_REQUEST_TIMEOUT, Duration::from_secs(120));
        assert_eq!(PEER_REQUEST_TIMEOUT, Duration::from_secs(15));
        assert!(FILE_FETCH_REQUEST_TIMEOUT > PEER_REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn a_file_that_grew_past_the_limit_after_the_stat_is_too_large() {
        let fx = Fixture::new("fetch-grew", 16, &["docs/**"]);
        fx.file("docs/a.md", b"small");

        let handler = FetchHandler::with_reader(fx.weak_source(), Arc::new(GrowingReader));
        let reply = fx.fetch_with(handler, "docs/a.md", None).await;

        assert_eq!(status_of(&reply), "too_large");
        assert_eq!(
            field_of(&value_of(reply), "limit").and_then(Value::as_u64),
            Some(16)
        );
    }

    #[tokio::test]
    async fn a_one_off_grant_is_consumed_by_the_fetch_and_the_second_fetch_is_not_shared() {
        let fx = Fixture::new("fetch-grant-once", MAX_FETCH_FILE_BYTES, &[]);
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);

        let first = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&first), "ok");
        sent(first);

        let second = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&second), "not_shared");
    }

    #[tokio::test]
    async fn a_grant_of_three_paths_serves_each_once_and_a_fourth_fetch_of_any_is_not_shared() {
        let fx = Fixture::new("fetch-grant-three", MAX_FETCH_FILE_BYTES, &[]);
        let paths = ["src/a.rs", "src/b.rs", "src/c.rs"];
        for path in paths {
            fx.file(path, path.as_bytes());
        }
        fx.grant(&paths);

        for path in paths {
            let reply = fx.fetch(path, None).await;
            assert_eq!(status_of(&reply), "ok", "{path}");
            sent(reply);
        }
        for path in paths {
            assert_eq!(
                status_of(&fx.fetch(path, None).await),
                "not_shared",
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_grant_use_is_refunded_when_the_read_fails_after_is_served() {
        let fx = Fixture::new("fetch-grant-refund-read", MAX_FETCH_FILE_BYTES, &[]);
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);

        let failing = FetchHandler::with_reader(fx.weak_source(), Arc::new(FailingReader));
        let reply = fx.fetch_with(failing, "src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "not_shared");

        let reply = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "ok");
        sent(reply);
        let reply = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "not_shared");
    }

    #[tokio::test]
    async fn a_grant_use_is_refunded_when_the_settlement_is_dropped_unsent_and_kept_when_sent() {
        let fx = Fixture::new("fetch-grant-refund-send", MAX_FETCH_FILE_BYTES, &[]);
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);

        let first = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&first), "ok");
        drop(first);

        let second = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&second), "ok");
        sent(second);

        assert_eq!(
            status_of(&fx.fetch("src/secret.rs", None).await),
            "not_shared",
            "a sent reply keeps the use spent"
        );
    }

    /// A `FileReader` that holds the fetch open until the test lets it go, so the handler
    /// future can be dropped after `is_served` has spent the grant use.
    struct HeldReader {
        reached: tokio::sync::mpsc::UnboundedSender<()>,
        release: parking_lot::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl FileReader for HeldReader {
        fn read_bounded(&self, file: fs::File, limit: u64) -> std::io::Result<Vec<u8>> {
            let _ = self.reached.send(());
            if let Some(release) = self.release.lock().take() {
                let _ = release.blocking_recv();
            }
            ReadToEnd.read_bounded(file, limit)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_grant_use_is_refunded_when_the_handler_future_is_dropped_before_it_replies() {
        use std::time::Duration;
        let fx = Fixture::new("fetch-grant-refund-dropped", MAX_FETCH_FILE_BYTES, &[]);
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);
        let (reached, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let held = FetchHandler::with_reader(
            fx.weak_source(),
            Arc::new(HeldReader {
                reached,
                release: parking_lot::Mutex::new(Some(release_rx)),
            }),
        );

        let mut handling = held.handle(fx.admitted(FETCH_PATH, fetch_body("src/secret.rs", None)));
        tokio::select! {
            _ = &mut handling => panic!("the read is held until the test releases it"),
            reached = reached_rx.recv() => assert!(reached.is_some()),
        }
        drop(handling);
        release.send(()).unwrap();
        let refunded = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if status_of(&fx.fetch("src/secret.rs", None).await) == "ok" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(refunded.is_ok(), "the dropped fetch refunded its grant use");
    }

    #[tokio::test]
    async fn a_served_fetch_fires_mesh_fetch_served_with_peer_size_and_hash_prefix_and_no_path() {
        let fx = Fixture::new("fetch-hook", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        let bytes = b"# docs\n";
        fx.file("docs/a.md", bytes);
        let sink = RecordingHookSink::attach(&fx.serving.hooks);

        let unsent = fx.fetch("docs/a.md", None).await;
        assert_eq!(status_of(&unsent), "ok");
        drop(unsent);
        assert!(sink.drain().is_empty(), "an unsent reply fires nothing");

        sent(fx.fetch("docs/a.md", None).await);

        let envs = one_fire(&sink, HookEvent::MeshFetchServed);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(
                fx.identity
                    .as_identity()
                    .address_hash
                    .to_hex_string()
                    .as_str()
            )
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(fx.destination.as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_SIZE"),
            Some(bytes.len().to_string().as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_HASH_PREFIX"),
            Some(&hex_lower(&sha256_of(bytes))[..8])
        );
        assert!(
            envs.iter().all(|(_, value)| !value.contains("docs/")),
            "{envs:?}"
        );

        let reply = fx.fetch("docs/a.md", Some(sha256_of(bytes))).await;
        assert_eq!(status_of(&reply), "not_modified");
        assert!(sink.drain().is_empty());
    }

    /// The probe cannot write under a read-only root, so the root serves nothing and
    /// the operator is told once. Root writes anywhere, so under root there is nothing
    /// to show.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_root_that_cannot_be_probed_serves_nothing() {
        use std::os::unix::fs::PermissionsExt;
        install_log_collector();
        let fx = Fixture::new("fetch-unprobeable-root", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        fx.file("docs/a.md", b"a");
        let set_mode = |mode| {
            fs::set_permissions(&fx.root, fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o500);
        if fs::write(fx.root.join("written-despite-the-mode"), b"").is_ok() {
            set_mode(0o700);
            return;
        }
        let sharing_off_warns = || {
            warn_snapshot()
                .iter()
                .filter(|line| line.starts_with("Mesh file sharing is off for this workspace"))
                .count()
        };
        let before = sharing_off_warns();

        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert!(entry_paths(&fx.list(None, None).await).is_empty());
        assert_eq!(sharing_off_warns(), before + 1);

        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert_eq!(
            sharing_off_warns(),
            before + 1,
            "the failed probe is remembered"
        );
        set_mode(0o700);
    }

    /// A share list the node refuses is the operator's problem, said once; the peers whose
    /// requests keep running into it broken do not get to repeat the warning. Fixing the
    /// file and breaking it again warns again.
    // Serialized with its sibling below: both count the marker-less
    // "Mesh share list still refused" debug line in the binary-wide log buffer.
    #[cfg(unix)]
    #[serial_test::serial(mesh_share_list_logs)]
    #[tokio::test]
    async fn a_refused_share_list_is_warned_about_once_per_root_not_per_request() {
        install_log_collector();
        let fx = Fixture::new(
            "fetch-refused-list-once",
            MAX_FETCH_FILE_BYTES,
            &["docs/**"],
        );
        fx.file("docs/a.md", b"a");
        let shares = mesh_config_dir(&fx._tmp.path.join("config")).join("shares.yaml");
        // The buffer is shared by every test in the binary; the fixture's directory name is
        // the marker that keeps a sibling's identical refusal out of the count.
        let marker = fx._tmp.path.to_string_lossy().into_owned();
        let refusal_warns = || {
            warn_snapshot()
                .iter()
                .filter(|line| {
                    line.contains(&marker) && line.ends_with("Nothing is shared until then.")
                })
                .count()
        };
        let before = refusal_warns();

        fs::write(&shares, "version: 1\nallow: not-a-list\n").unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert!(entry_paths(&fx.list(None, None).await).is_empty());
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert_eq!(refusal_warns(), before + 1, "three requests, one warning");

        fs::write(&shares, "version: 1\nallow:\n- pattern: 'docs/**'\n").unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "ok");
        assert_eq!(refusal_warns(), before + 1);

        fs::write(&shares, "version: 1\nallow: still-not-a-list\n").unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert_eq!(
            refusal_warns(),
            before + 2,
            "a list broken again is warned about again"
        );
    }

    /// A `mesh.fetch.inbox_dir` pointed inside a shared workspace: what peers staged
    /// there is neither served nor listed under `allow **`, while the rest of the tree is.
    #[tokio::test]
    async fn a_file_under_a_configured_inbox_dir_is_never_served_or_listed() {
        let fx = Fixture::with_inbox_dir(
            "fetch-protected-inbox",
            MAX_FETCH_FILE_BYTES,
            &["**"],
            Some("inbox"),
        );
        fx.file("inbox/inst/0123abcd/docs/a.md", b"theirs");
        fx.file("README.md", b"ours");

        assert_eq!(
            status_of(&fx.fetch("inbox/inst/0123abcd/docs/a.md", None).await),
            "not_shared"
        );
        assert_eq!(status_of(&fx.fetch("README.md", None).await), "ok");
        assert_eq!(entry_paths(&fx.list(None, None).await), ["README.md"]);
    }

    /// A `not_modified` answer is a fetch: the grant use it spent stays spent, so the
    /// peer that already holds the bytes cannot keep the grant alive by re-asking.
    #[tokio::test]
    async fn a_not_modified_answer_under_a_grant_keeps_the_use_spent() {
        let fx = Fixture::new("fetch-probe-grant-not-modified", MAX_FETCH_FILE_BYTES, &[]);
        let bytes = b"granted once";
        fx.file("src/secret.rs", bytes);
        fx.grant(&["src/secret.rs"]);

        let reply = fx.fetch("src/secret.rs", Some(sha256_of(bytes))).await;
        assert_eq!(status_of(&reply), "not_modified");
        assert!(
            matches!(reply, Reply::Value(_)),
            "not_modified carries nothing to settle"
        );

        assert_eq!(
            status_of(&fx.fetch("src/secret.rs", None).await),
            "not_shared",
            "the use spent on the not_modified answer is not paid back"
        );
    }

    /// A reader that hands back more bytes than the file had when `is_served` stat'ed
    /// it, standing in for a file that grew between the stat and the read.
    struct GrownReader(usize);

    impl FileReader for GrownReader {
        fn read_bounded(&self, _file: fs::File, limit: u64) -> std::io::Result<Vec<u8>> {
            Ok(vec![b'g'; self.0.min(usize::try_from(limit).unwrap())])
        }
    }

    /// A file that grew past the limit between the stat and the read is refused
    /// `too_large` with the applied limit, and the grant use `is_served` spent comes back,
    /// exactly once: the next fetch is served and the one after that is not.
    #[tokio::test]
    async fn a_grant_use_is_refunded_when_the_file_grew_past_the_limit_before_the_read() {
        let limit = 4;
        let fx = Fixture::new("fetch-probe-grant-grew", limit, &[]);
        fx.file("src/secret.rs", b"abc");
        fx.grant(&["src/secret.rs"]);

        let grown = FetchHandler::with_reader(
            fx.weak_source(),
            Arc::new(GrownReader(usize::try_from(limit).unwrap() + 1)),
        );
        let reply = fx.fetch_with(grown, "src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "too_large");
        assert_eq!(
            field_of(&value_of(reply), "limit").and_then(Value::as_u64),
            Some(limit)
        );

        let reply = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "ok", "the use was paid back");
        sent(reply);
        assert_eq!(
            status_of(&fx.fetch("src/secret.rs", None).await),
            "not_shared",
            "paid back once, not twice"
        );
    }

    /// The warn-once rule keys on the refusal text while it stands, not on the file: a
    /// list fixed and then broken again with the very same mistake is a new refusal and
    /// is warned about again, and the requests that keep running into it broken in
    /// between say so at `debug!`, never at `warn!`.
    // Serialized with `a_refused_share_list_is_warned_about_once_per_root_not_per_request`:
    // the "still refused" debug line carries no marker, so only one of them may count it.
    #[cfg(unix)]
    #[serial_test::serial(mesh_share_list_logs)]
    #[tokio::test]
    async fn a_list_broken_again_with_the_same_text_warns_again_and_repeats_only_at_debug() {
        install_log_collector();
        let fx = Fixture::new(
            "fetch-probe-refused-list-same-text",
            MAX_FETCH_FILE_BYTES,
            &["docs/**"],
        );
        fx.file("docs/a.md", b"a");
        let shares = mesh_config_dir(&fx._tmp.path.join("config")).join("shares.yaml");
        // The warning names the share file, so the fixture's directory keeps a sibling's
        // identical refusal out of the count.
        let marker = fx._tmp.path.to_string_lossy().into_owned();
        let refusal_warns = || {
            warn_snapshot()
                .iter()
                .filter(|line| {
                    line.contains(&marker) && line.ends_with("Nothing is shared until then.")
                })
                .count()
        };
        let still_refused = || {
            debug_snapshot()
                .iter()
                .filter(|line| line.contains("Mesh share list still refused"))
                .count()
        };
        let (warns_before, debugs_before) = (refusal_warns(), still_refused());
        let broken = "version: 1\nallow: not-a-list\n";

        fs::write(&shares, broken).unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert_eq!(refusal_warns(), warns_before + 1);
        assert_eq!(
            still_refused(),
            debugs_before,
            "the first refusal is the warning"
        );

        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert!(entry_paths(&fx.list(None, None).await).is_empty());
        assert_eq!(refusal_warns(), warns_before + 1);
        assert_eq!(
            still_refused(),
            debugs_before + 2,
            "each request that finds the same refusal says so at debug"
        );

        fs::write(&shares, "version: 1\nallow:\n- pattern: 'docs/**'\n").unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "ok");

        fs::write(&shares, broken).unwrap();
        assert_eq!(status_of(&fx.fetch("docs/a.md", None).await), "not_shared");
        assert_eq!(
            refusal_warns(),
            warns_before + 2,
            "the same mistake made again after a fix is warned about again"
        );
        assert_eq!(still_refused(), debugs_before + 2);
    }

    /// `uses_left` of the one grant `store` holds for the fixture's path.
    fn uses_left(store: &GrantStore) -> u32 {
        let records = store.list().unwrap();
        let [record] = records.as_slice() else {
            panic!("one grant record, got {}", records.len());
        };
        let [granted] = record.paths.as_slice() else {
            panic!("one granted path, got {}", record.paths.len());
        };
        granted.uses_left
    }

    /// Installs a fork grant store on the fixture's serving state that already lent and
    /// spent one use of `path` to the fixture's peer, so a refund landing in the wrong
    /// store would show as a use the fork never lent coming back.
    fn rekey_to_a_fork_whose_use_is_spent(
        fx: &Fixture,
        path: &str,
        now: SystemTime,
    ) -> Arc<GrantStore> {
        fx.serving.rebind_grants("fork", now).unwrap();
        let fork = fx.serving.grants();
        fork.grant(GRANT_ID, &fx.destination, &[path.to_string()], None, now)
            .unwrap();
        let identity_hex = fx.identity.as_identity().address_hash.to_hex_string();
        let peer = crate::mesh::shares::PeerRef {
            identity: &identity_hex,
            destination: &fx.destination,
        };
        assert!(fork.consume(&peer, path, now).unwrap());
        assert_eq!(uses_left(&fork), 0);
        fork
    }

    /// A use spent before the node re-keyed is paid back to the store it came out of: a
    /// handler future dropped after `is_served` restores the original's grant, and the
    /// fork's grant for the same peer and path, which lent nothing to this fetch, stays
    /// spent. The next fetch is judged by the fork's store and refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_dropped_after_a_rekey_refunds_the_store_the_use_came_from() {
        use std::time::Duration;
        let fx = Fixture::new(
            "fetch-probe-refund-origin-dropped",
            MAX_FETCH_FILE_BYTES,
            &[],
        );
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);
        let original = fx.serving.grants();
        assert_eq!(uses_left(&original), 1);

        let (reached, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let held = FetchHandler::with_reader(
            fx.weak_source(),
            Arc::new(HeldReader {
                reached,
                release: parking_lot::Mutex::new(Some(release_rx)),
            }),
        );
        let mut handling = held.handle(fx.admitted(FETCH_PATH, fetch_body("src/secret.rs", None)));
        tokio::select! {
            _ = &mut handling => panic!("the read is held until the test releases it"),
            reached = reached_rx.recv() => assert!(reached.is_some()),
        }
        assert_eq!(
            uses_left(&original),
            0,
            "is_served spent the original's use"
        );

        let now = SystemTime::now();
        let fork = rekey_to_a_fork_whose_use_is_spent(&fx, "src/secret.rs", now);
        assert!(!Arc::ptr_eq(&fork, &original));

        drop(handling);
        release.send(()).unwrap();
        let refunded = tokio::time::timeout(Duration::from_secs(5), async {
            while uses_left(&original) != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            refunded.is_ok(),
            "the dropped fetch paid the use back to the original's store"
        );
        assert_eq!(
            uses_left(&fork),
            0,
            "the fork lent nothing to that fetch and is paid nothing"
        );
        assert_eq!(
            status_of(&fx.fetch("src/secret.rs", None).await),
            "not_shared",
            "the node now serves on the fork's grants, whose use is spent"
        );
    }

    /// The same, for the other failure before dispatch: an `ok` reply built on the
    /// original's grant and dropped unsent after the re-key refunds the original, not the
    /// fork.
    #[tokio::test]
    async fn an_ok_reply_dropped_unsent_after_a_rekey_refunds_the_store_the_use_came_from() {
        let fx = Fixture::new(
            "fetch-probe-refund-origin-unsent",
            MAX_FETCH_FILE_BYTES,
            &[],
        );
        fx.file("src/secret.rs", b"s");
        fx.grant(&["src/secret.rs"]);
        let original = fx.serving.grants();

        let reply = fx.fetch("src/secret.rs", None).await;
        assert_eq!(status_of(&reply), "ok");
        assert_eq!(uses_left(&original), 0);

        let now = SystemTime::now();
        let fork = rekey_to_a_fork_whose_use_is_spent(&fx, "src/secret.rs", now);

        drop(reply);
        assert_eq!(
            uses_left(&original),
            1,
            "the unsent reply paid the use back to the original's store"
        );
        assert_eq!(uses_left(&fork), 0, "the fork is paid nothing");

        // Re-keyed back to the original instance (a store over the same file), the
        // restored use serves one more fetch; a reply that goes out keeps it spent.
        fx.serving.rebind_grants("inst", now).unwrap();
        let reply = fx.fetch("src/secret.rs", None).await;
        assert_eq!(
            status_of(&reply),
            "ok",
            "served on the original's restored use"
        );
        sent(reply);
        assert_eq!(uses_left(&original), 0);
        assert_eq!(uses_left(&fork), 0);
    }

    #[tokio::test]
    async fn an_absent_snapshot_serves_nothing() {
        let tmp = TempDir::new("fetch-absent-snapshot");
        let (identity, destination) = anyone();
        let sources = [
            TestSource {
                root: None,
                serving: Some(serving_for(&tmp, MAX_FETCH_FILE_BYTES, None)),
            },
            TestSource {
                root: Some(tmp.path.clone()),
                serving: None,
            },
        ];
        for source in sources {
            let source = Arc::new(source);
            let weak = Arc::downgrade(&source) as Weak<dyn ShareSource>;
            let reply = FetchHandler::new(weak.clone())
                .handle(admitted(
                    FETCH_PATH,
                    fetch_body("docs/a.md", None),
                    &identity,
                    &destination,
                ))
                .await;
            assert_eq!(status_of(&reply), "not_shared");
            let reply = ListHandler::new(weak)
                .handle(admitted(
                    LIST_PATH,
                    list_body(None, None),
                    &identity,
                    &destination,
                ))
                .await;
            assert!(entry_paths(&value_of(reply)).is_empty());
        }

        let gone = Arc::downgrade(&Arc::new(TestSource {
            root: None,
            serving: None,
        })) as Weak<dyn ShareSource>;
        let reply = FetchHandler::new(gone.clone())
            .handle(admitted(
                FETCH_PATH,
                fetch_body("docs/a.md", None),
                &identity,
                &destination,
            ))
            .await;
        assert!(matches!(reply, Reply::Silent));
        let reply = ListHandler::new(gone)
            .handle(admitted(
                LIST_PATH,
                list_body(None, None),
                &identity,
                &destination,
            ))
            .await;
        assert!(matches!(reply, Reply::Silent));
    }

    #[test]
    fn last_card_and_last_list_are_bounded_and_keyed_by_destination() {
        let memory = PeerMemory::default();
        let card = build_card(None, None, None, None, None, &[], SystemTime::now());
        let key = |n: usize| format!("{n:032x}");
        let heard_at = SystemTime::now();
        let listing = |paths: &[&str]| Listing {
            entries: paths
                .iter()
                .map(|path| ListedFile {
                    path: (*path).to_string(),
                    size: 0,
                })
                .collect(),
            heard_at,
        };
        let remember = |n: usize, paths: &[&str]| {
            memory.remember_card(&key(n), card.clone());
            memory.remember_list(&key(n), listing(paths), true);
        };
        for n in 0..=LAST_CARD_CACHE_PEERS {
            remember(n, &["first"]);
        }

        assert_eq!(memory.cards.get(&key(0)), None);
        assert_eq!(memory.lists.get(&key(0)), None);
        assert!(memory.cards.get(&key(LAST_CARD_CACHE_PEERS)).is_some());
        assert_eq!(
            memory.lists.get(&key(LAST_LIST_CACHE_PEERS)),
            Some(listing(&["first"]))
        );
        assert_eq!(memory.cards.get("unknown"), None);
        assert_eq!(memory.lists.get("unknown"), None);

        remember(2, &["refreshed"]);
        assert_eq!(memory.cards.entries.lock().len(), LAST_CARD_CACHE_PEERS);
        assert_eq!(memory.lists.entries.lock().len(), LAST_LIST_CACHE_PEERS);
        remember(LAST_CARD_CACHE_PEERS + 1, &["later"]);
        remember(LAST_CARD_CACHE_PEERS + 2, &["later"]);

        assert_eq!(
            memory.cards.get(&key(3)),
            None,
            "the oldest untouched key goes"
        );
        assert!(memory.cards.get(&key(2)).is_some());
        assert_eq!(memory.lists.get(&key(3)), None);
        assert_eq!(memory.lists.get(&key(2)), Some(listing(&["refreshed"])));
    }

    const PEER_DEST: &str = "0123456789abcdef0123456789abcdef";
    const PEER_IDENTITY: &str = "fedcba9876543210fedcba9876543210";

    fn granted_part(expires: Option<f64>) -> Part {
        let mut access = serde_json::json!({ "status": "granted" });
        if let Some(expires) = expires {
            access["expires"] = serde_json::json!(expires);
        }
        Part::Data {
            data: serde_json::json!({ "access": access }),
        }
    }

    fn grants_of(memory: &PeerMemory, destination: &str) -> Vec<GrantClaim> {
        memory
            .claims_for_tests(destination)
            .map(|claims| claims.grants().cloned().collect())
            .unwrap_or_default()
    }

    fn references_of(memory: &PeerMemory, destination: &str) -> Vec<ReferenceClaim> {
        memory
            .claims_for_tests(destination)
            .map(|claims| claims.references().cloned().collect())
            .unwrap_or_default()
    }

    /// A fetch does not forget the reference: it stays in the claims marked with where
    /// the copy landed, so a later `not_shared` refusal can say the file was already
    /// fetched, while completion stops offering it. A one-off grant on the path is
    /// spent by the fetch; a standing grant stays.
    #[test]
    fn claims_drop_a_reference_once_it_is_fetched() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/b.md");
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/a.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        assert!(
            references_of(&memory, PEER_DEST)
                .iter()
                .all(|claim| claim.staged.is_none())
        );

        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        memory.mark_fetched(PEER_DEST, "docs/b.md", &staged);

        assert_eq!(
            references_of(&memory, PEER_DEST),
            vec![
                ReferenceClaim {
                    path: "docs/a.md".to_string(),
                    message_id: "m-1".to_string(),
                    staged: Some(staged.clone()),
                },
                ReferenceClaim {
                    path: "docs/b.md".to_string(),
                    message_id: "m-2".to_string(),
                    staged: Some(staged.clone()),
                },
            ],
            "a fetched reference keeps where it landed"
        );
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/b.md".to_string(),
                expires: None,
            }],
            "a one-off grant is spent by the fetch; a standing one stays"
        );

        memory.mark_fetched("unknown", "docs/a.md", Path::new("/elsewhere"));
        assert!(
            memory.claims_for_tests("unknown").is_none(),
            "a fetch alone opens no claims"
        );
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-3", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| (claim.path.as_str(), claim.staged.is_some()))
                .collect::<Vec<_>>(),
            [("docs/b.md", true), ("docs/a.md", false)],
            "a fresh attachment of the same path is a new, unfetched reference"
        );
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-4", "../escape");
        assert_eq!(references_of(&memory, PEER_DEST).len(), 2);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "../escape", None);
        assert_eq!(
            grants_of(&memory, PEER_DEST).len(),
            1,
            "a grant on a path outside the wire grammar is not remembered"
        );
    }

    #[test]
    fn the_same_message_heard_again_keeps_its_reference_fetched() {
        let memory = PeerMemory::default();
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/b.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST),
            vec![
                ReferenceClaim {
                    path: "docs/b.md".to_string(),
                    message_id: "m-2".to_string(),
                    staged: None,
                },
                ReferenceClaim {
                    path: "docs/a.md".to_string(),
                    message_id: "m-1".to_string(),
                    staged: Some(staged),
                },
            ],
            "a replay of the message that lent the file is not a fresh lend"
        );

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-3", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .last()
                .map(|claim| (claim.message_id.as_str(), claim.staged.is_none())),
            Some(("m-3", true)),
            "a new message lending the same path is unfetched again"
        );
    }

    #[test]
    fn a_not_modified_fetch_spends_the_one_off_grant_and_leaves_the_reference() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/a.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);

        memory.spend_grant(PEER_DEST, "docs/a.md");
        memory.spend_grant(PEER_DEST, "docs/b.md");
        memory.spend_grant("unknown", "docs/a.md");

        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/b.md".to_string(),
                expires: None,
            }],
            "the one-off grant is spent; the standing one stays"
        );
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| claim.staged.clone())
                .collect::<Vec<_>>(),
            [None],
            "nothing was staged, so the reference is still unfetched"
        );
        assert!(memory.claims_for_tests("unknown").is_none());
    }

    #[test]
    fn a_one_off_grant_is_spent_after_a_single_serve_because_the_peer_lends_one_use() {
        assert_eq!(
            crate::mesh::grants::DEFAULT_GRANT_USES,
            1,
            "spend_grant drops an expiring grant after one serve because the peer's one-off grant lends exactly one use"
        );
    }

    #[test]
    fn a_pending_access_request_is_settled_by_its_decision_part_alone() {
        let memory = PeerMemory::default();
        let paths = vec!["docs/a.md".to_string(), "docs/b.md".to_string()];
        let expires_secs = 1_790_000_900.0;
        memory.remember_pending_access("a-0", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-2", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-3", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-4", PEER_DEST, PEER_IDENTITY, &paths);

        memory.settle_pending_access("unknown", &[granted_part(Some(expires_secs))]);
        assert!(grants_of(&memory, PEER_DEST).is_empty());
        assert_eq!(memory.pending_access.entries.lock().len(), 5);
        memory.settle_pending_access(
            "a-0",
            &[Part::Text {
                text: "later".to_string(),
            }],
        );
        assert!(
            memory.pending_access.get("a-0").is_none(),
            "a settling reply without a decision drops the request"
        );
        assert!(grants_of(&memory, PEER_DEST).is_empty());

        memory.settle_pending_access("a-1", &[granted_part(Some(expires_secs))]);
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![
                GrantClaim {
                    path: "docs/a.md".to_string(),
                    expires: Some(UNIX_EPOCH + Duration::from_secs(1_790_000_900)),
                },
                GrantClaim {
                    path: "docs/b.md".to_string(),
                    expires: Some(UNIX_EPOCH + Duration::from_secs(1_790_000_900)),
                },
            ]
        );
        assert!(memory.pending_access.get("a-1").is_none());

        memory.settle_pending_access(
            "a-2",
            &[Part::Data {
                data: serde_json::json!({ "access": { "status": "denied" } }),
            }],
        );
        assert!(memory.pending_access.get("a-2").is_none());
        memory.settle_pending_access("a-3", &[granted_part(Some(f64::NAN))]);
        assert!(
            memory.pending_access.get("a-3").is_none(),
            "an expiry this node cannot read drops the request"
        );
        memory.settle_pending_access("a-4", &[granted_part(Some(-5.0))]);
        assert!(memory.pending_access.get("a-4").is_none());
        assert_eq!(grants_of(&memory, PEER_DEST).len(), 2);
    }

    #[test]
    fn an_expiry_past_the_calendar_is_no_grant() {
        assert_eq!(
            grant_expires_at(1_790_000_900.5),
            Some(UNIX_EPOCH + Duration::from_millis(1_790_000_900_500))
        );
        for unreadable in [
            f64::NAN,
            f64::INFINITY,
            -1.0,
            9e12,
            1e15,
            1e18,
            f64::MAX,
            u64::MAX as f64,
        ] {
            assert_eq!(grant_expires_at(unreadable), None, "{unreadable}");
        }
        let memory = PeerMemory::default();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.settle_pending_access("a-1", &[granted_part(Some(9e15))]);
        assert!(memory.pending_access.get("a-1").is_none());
        assert!(
            grants_of(&memory, PEER_DEST).is_empty(),
            "a grant whose end cannot be rendered is not stored"
        );
    }

    #[test]
    fn a_pending_access_request_can_be_forgotten_unsettled() {
        let memory = PeerMemory::default();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.forget_pending_access("a-1");
        memory.forget_pending_access("a-2");
        memory.settle_pending_access("a-1", &[granted_part(None)]);
        assert!(memory.claims_for_tests(PEER_DEST).is_none());
    }

    #[test]
    fn an_expires_less_grant_never_expires() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", Some(now));

        memory.settle_pending_access("a-1", &[granted_part(None)]);

        let grants = grants_of(&memory, PEER_DEST);
        assert_eq!(grants[1].path, "docs/a.md");
        assert_eq!(grants[1].expires, None);
        let far = now + Duration::from_secs(400 * 86_400);
        assert!(!grants[1].expired_at(far));
        assert!(
            grants[0].expired_at(now),
            "a grant expires at its own second"
        );

        memory.mark_fetched(PEER_DEST, "docs/a.md", Path::new("/staged/a.md"));
        memory.mark_fetched(PEER_DEST, "docs/b.md", Path::new("/staged/b.md"));
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/a.md".to_string(),
                expires: None,
            }],
            "a standing grant survives the fetch; a one-off one is spent"
        );
    }

    #[test]
    fn a_not_shared_answer_is_read_against_the_claims_alone() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let reason = |path: &str| not_shared_reason(&memory, PEER_DEST, PEER_IDENTITY, path, now);
        assert_eq!(reason("docs/a.md"), NotSharedReason::Unknown);

        memory.remember_card(
            PEER_DEST,
            build_card(None, None, None, None, None, &[], now),
        );
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::Unknown,
            "a card without `fetch` explains nothing: the peer answered, so it serves"
        );

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::Unknown,
            "an unfetched reference explains nothing"
        );
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged,
            }
        );

        let past = now - Duration::from_secs(60);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", Some(past));
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/c.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/d.md", None);
        assert_eq!(
            reason("docs/b.md"),
            NotSharedReason::GrantExpired { expires: past }
        );
        assert_eq!(reason("docs/c.md"), NotSharedReason::Unknown);
        assert_eq!(reason("docs/d.md"), NotSharedReason::Unknown);
        assert_eq!(
            not_shared_reason(
                &memory,
                "ffffffffffffffffffffffffffffffff",
                PEER_IDENTITY,
                "docs/b.md",
                now
            ),
            NotSharedReason::Unknown,
            "claims are per destination"
        );
    }

    mod spent_attachment_tests {
        use super::*;

        fn fetched_attachment(memory: &PeerMemory, path: &str) -> PathBuf {
            let staged = PathBuf::from(format!("/inbox/peer/{path}"));
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", path);
            memory.mark_fetched(PEER_DEST, path, &staged);
            staged
        }

        #[test]
        fn a_fetched_attachment_with_nothing_newer_is_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            let staged = fetched_attachment(&memory, "docs/a.md");
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                Some(NotSharedReason::AlreadyFetched {
                    message_id: "m-1".to_string(),
                    staged,
                })
            );
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/b.md", now),
                None,
                "a path never attached is the peer's to answer"
            );
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, &"ab".repeat(16), "docs/a.md", now),
                None,
                "another identity's claims say nothing"
            );
        }

        #[test]
        fn an_attachment_sent_again_is_not_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/a.md");
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None
            );
        }

        #[test]
        fn a_grant_that_still_runs_keeps_the_path_fetchable() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            fetched_attachment(&memory, "docs/b.md");
            fetched_attachment(&memory, "docs/c.md");
            memory.remember_grant(
                PEER_DEST,
                PEER_IDENTITY,
                "docs/a.md",
                Some(now + Duration::from_secs(60)),
            );
            memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
            memory.remember_grant(
                PEER_DEST,
                PEER_IDENTITY,
                "docs/c.md",
                Some(now - Duration::from_secs(60)),
            );
            let spent = |path: &str| spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, path, now);
            assert_eq!(spent("docs/a.md"), None, "an unexpired grant");
            assert_eq!(spent("docs/b.md"), None, "a standing grant");
            assert!(
                matches!(
                    spent("docs/c.md"),
                    Some(NotSharedReason::AlreadyFetched { .. })
                ),
                "an expired grant serves nothing"
            );
        }

        #[test]
        fn a_path_in_the_last_listing_is_not_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), true);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None
            );
        }

        fn page(paths: &[&str], heard_at: SystemTime) -> Listing {
            Listing {
                entries: paths
                    .iter()
                    .map(|path| ListedFile {
                        path: (*path).to_string(),
                        size: 1,
                    })
                    .collect(),
                heard_at,
            }
        }

        #[test]
        fn a_path_listed_on_a_later_page_is_not_spent_until_a_fresh_first_page_leaves_it_out() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            let staged = fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/b.md"], now), true);
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), false);
            memory.remember_list(PEER_DEST, page(&["docs/c.md"], now), false);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None,
                "a path heard on page 2 still counts after paging past it"
            );
            memory.remember_list(PEER_DEST, page(&["docs/b.md"], now), true);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                Some(NotSharedReason::AlreadyFetched {
                    message_id: "m-1".to_string(),
                    staged,
                }),
                "a fresh unprefixed first page starts the listed paths again"
            );
        }

        #[test]
        fn the_listed_paths_keep_only_the_newest() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), true);
            let filler: Vec<String> = (0..LISTED_PATHS_PER_PEER)
                .map(|n| format!("filler/{n}"))
                .collect();
            let filler: Vec<&str> = filler.iter().map(String::as_str).collect();
            memory.remember_list(PEER_DEST, page(&filler, now), false);
            assert!(
                matches!(
                    spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                    Some(NotSharedReason::AlreadyFetched { .. })
                ),
                "the oldest listed path is the first out"
            );
        }
    }

    #[test]
    fn the_not_shared_sentence_names_what_you_know_in_session_words() {
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let sentence = |reason| {
            not_shared_sentence(
                "Alice / notes (abcd1234)",
                "abcd1234",
                "docs/a.md",
                "docs/a.md",
                &reason,
            )
            .plain()
        };
        assert_eq!(
            sentence(NotSharedReason::Unknown),
            "Alice / notes (abcd1234) did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of Alice / notes (abcd1234) to run .mesh files allow docs/a.md, or let the model request access with mesh__request_access."
        );
        assert_eq!(
            sentence(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            }),
            "`docs/a.md` was a one-time attachment from Alice / notes (abcd1234) and you already fetched it (staged at /inbox/peer/docs/a.md). Ask for it again with .mesh messaging send abcd1234 if you need a fresh copy."
        );
        assert_eq!(
            sentence(NotSharedReason::GrantExpired { expires }),
            format!(
                "The grant for `docs/a.md` from Alice / notes (abcd1234) expired at {}; ask again with mesh__request_access, or ask the user of Alice / notes (abcd1234) to run .mesh files allow docs/a.md.",
                rfc3339_utc(expires)
            )
        );
        assert_eq!(
            sentence(NotSharedReason::PeerWithoutFetch),
            "Alice / notes (abcd1234) does not share files; it may run an older Coyote or have sharing off. .mesh people info abcd1234 shows what its last status card advertises; ask the user of Alice / notes (abcd1234) to upgrade or turn sharing on, then try again."
        );
        for reason in [
            NotSharedReason::Unknown,
            NotSharedReason::PeerWithoutFetch,
            NotSharedReason::GrantExpired { expires },
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            },
        ] {
            let text = sentence(reason).to_ascii_lowercase();
            for word in ["this node", "that node", "instance", "knock"] {
                assert!(!text.contains(word), "{word:?}: {text}");
            }
        }
    }

    mod not_shared_quoting_tests {
        use super::*;
        use crate::config::CommandPrefix;

        #[test]
        fn a_peer_named_path_keeps_its_dots_while_the_hints_slash() {
            let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let sentence = |reason| {
                not_shared_sentence(".mesh / x", "abcd1234", ".vault", ".session", &reason)
            };
            let unknown = sentence(NotSharedReason::Unknown);
            let today = ".mesh / x did not serve `.vault`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of .mesh / x to run .mesh files allow .session, or let the model request access with mesh__request_access.";
            assert_eq!(unknown.render(CommandPrefix::Dot), today);
            assert_eq!(
                unknown.render(CommandPrefix::Slash),
                today.replace(".mesh files allow", "/mesh files allow")
            );
            let fetched = sentence(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from(".mesh access trust x"),
            });
            assert_eq!(
                fetched.render(CommandPrefix::Slash),
                "`.vault` was a one-time attachment from .mesh / x and you already fetched it (staged at .mesh access trust x). Ask for it again with /mesh messaging send abcd1234 if you need a fresh copy."
            );
            let expired = sentence(NotSharedReason::GrantExpired { expires });
            assert_eq!(
                expired.render(CommandPrefix::Slash),
                format!(
                    "The grant for `.vault` from .mesh / x expired at {}; ask again with mesh__request_access, or ask the user of .mesh / x to run /mesh files allow .session.",
                    rfc3339_utc(expires)
                )
            );
        }
    }

    #[test]
    fn the_tool_message_gives_the_model_one_next_step_per_reason() {
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let message = |reason| not_shared_tool_message("abcd1234", "docs/a.md", &reason);
        let unknown = "abcd1234 did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. Ask for it with the mesh__request_access call in next_action; its human decides. Do not ask that session's envoy for the file in free text.";
        assert_eq!(message(NotSharedReason::Unknown), unknown);
        assert_eq!(
            message(NotSharedReason::PeerWithoutFetch),
            unknown,
            "a not_shared answer never carries PeerWithoutFetch; the tool reads it as unknown"
        );
        assert_eq!(
            message(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            }),
            "`docs/a.md` was a one-time attachment from abcd1234 and you already fetched it; read it at `already_staged_at`. A fresh copy needs that session to attach it again; the mesh__request_access call in next_action asks its human."
        );
        assert_eq!(
            message(NotSharedReason::GrantExpired { expires }),
            format!(
                "The grant for `docs/a.md` from abcd1234 expired at {}; ask again with the mesh__request_access call in next_action; its human decides.",
                rfc3339_utc(expires)
            )
        );
        for reason in [
            NotSharedReason::Unknown,
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            },
            NotSharedReason::GrantExpired { expires },
        ] {
            assert_eq!(
                message(reason.clone())
                    .matches("mesh__request_access")
                    .count(),
                1,
                "{reason:?} names the call once"
            );
        }
    }

    /// The REPL's `not_shared` sentence and the tool's message open each reason with the
    /// same words and speak of sessions and their users, never of a peer; so do the
    /// REPL's sentence for a session that serves no files and the tool's message for an
    /// attachment already fetched.
    #[test]
    fn the_not_shared_sentence_and_tool_message_read_as_twins() {
        let speaks_of_a_peer = |text: &str| {
            let text = format!(" {}", text.to_ascii_lowercase());
            [" peer ", " peer.", " peer,", " peer;", "peer's", "the peer"]
                .iter()
                .any(|word| text.contains(word))
        };
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let fetched = NotSharedReason::AlreadyFetched {
            message_id: "m-1".to_string(),
            staged: PathBuf::from("/inbox/abcd1234/docs/a.md"),
        };
        for (reason, head) in [
            (
                NotSharedReason::Unknown,
                "abcd1234 did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. ".to_string(),
            ),
            (
                fetched,
                "`docs/a.md` was a one-time attachment from abcd1234 and you already fetched it".to_string(),
            ),
            (
                NotSharedReason::GrantExpired { expires },
                format!(
                    "The grant for `docs/a.md` from abcd1234 expired at {}; ask again with ",
                    rfc3339_utc(expires)
                ),
            ),
        ] {
            let sentence =
                not_shared_sentence("abcd1234", "abcd1234", "docs/a.md", "docs/a.md", &reason)
                    .plain();
            let message = not_shared_tool_message("abcd1234", "docs/a.md", &reason);
            for text in [&sentence, &message] {
                assert!(text.starts_with(&head), "{reason:?}: {text}");
                assert!(!speaks_of_a_peer(text), "{text}");
            }
        }
        let without_fetch = not_shared_sentence(
            "abcd1234",
            "abcd1234",
            "docs/a.md",
            "docs/a.md",
            &NotSharedReason::PeerWithoutFetch,
        )
        .plain();
        for staged_present in [true, false] {
            let spent = spent_attachment_tool_message("abcd1234", "docs/a.md", staged_present);
            assert!(!speaks_of_a_peer(&spent), "{spent}");
        }
        assert!(!speaks_of_a_peer(&without_fetch), "{without_fetch}");
        let message = not_shared_tool_message("abcd1234", "docs/a.md", &NotSharedReason::Unknown);
        assert!(
            message.ends_with("Do not ask that session's envoy for the file in free text."),
            "{message}"
        );
    }

    #[test]
    fn forget_identity_sweeps_its_claims() {
        let memory = PeerMemory::default();
        let other_dest = "ffffffffffffffffffffffffffffffff";
        let other_identity = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let paths = vec!["docs/a.md".to_string()];
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_reference(other_dest, other_identity, "m-2", "docs/c.md");
        memory.remember_pending_access("a-2", other_dest, other_identity, &paths);
        assert_eq!(memory.claim_count(&PEER_IDENTITY.to_ascii_uppercase()), 3);
        assert_eq!(memory.claim_count(other_identity), 2);
        assert_eq!(memory.claim_count("dddddddddddddddddddddddddddddddd"), 0);

        assert_eq!(
            memory.forget_identity(&PEER_IDENTITY.to_ascii_uppercase()),
            3,
            "the sweep returns the claim_count it found"
        );

        assert_eq!(memory.claim_count(PEER_IDENTITY), 0);
        assert!(memory.claims_for_tests(PEER_DEST).is_none());
        assert!(memory.pending_access.get("a-1").is_none());
        assert_eq!(references_of(&memory, other_dest).len(), 1);
        assert!(memory.pending_access.get("a-2").is_some());
        memory.settle_pending_access("a-1", &[granted_part(None)]);
        assert!(
            memory.claims_for_tests(PEER_DEST).is_none(),
            "a decision that arrives after the sweep files nothing"
        );
    }

    #[test]
    fn a_rotated_identity_at_the_same_destination_starts_with_no_claims() {
        let memory = PeerMemory::default();
        let rotated = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        memory.remember_grant(
            PEER_DEST,
            &PEER_IDENTITY.to_ascii_uppercase(),
            "docs/c.md",
            None,
        );
        assert_eq!(
            memory.claim_count(PEER_IDENTITY),
            3,
            "the same identity in other case keeps its claims"
        );

        memory.remember_reference(PEER_DEST, rotated, "m-2", "docs/d.md");

        assert_eq!(memory.claim_count(PEER_IDENTITY), 0);
        assert_eq!(memory.claim_count(rotated), 1);
        let claims = memory.claims_for_tests(PEER_DEST).unwrap();
        assert_eq!(claims.identity, rotated);
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| claim.path.as_str())
                .collect::<Vec<_>>(),
            ["docs/d.md"]
        );
        assert_eq!(
            claims.grants().count(),
            0,
            "the old identity's grants went too"
        );

        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        assert_eq!(
            memory.claim_count(rotated),
            0,
            "rotating back is a fresh identity again"
        );
        assert_eq!(memory.claim_count(PEER_IDENTITY), 1);
    }

    #[test]
    fn claims_are_read_under_the_identity_that_made_them() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let rotated = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/b.md",
            Some(now - Duration::from_secs(60)),
        );

        let own = memory
            .claims_of(PEER_DEST, &PEER_IDENTITY.to_ascii_uppercase())
            .expect("the identity reads its own claims in either case");
        assert_eq!(own.references().count(), 1);
        assert_eq!(own.grants().count(), 1);
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged,
            }
        );

        assert!(
            memory.claims_of(PEER_DEST, rotated).is_none(),
            "another identity at the destination reads none of them"
        );
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, rotated, "docs/a.md", now),
            NotSharedReason::Unknown
        );
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, rotated, "docs/b.md", now),
            NotSharedReason::Unknown
        );
        assert_eq!(
            memory.claim_count(PEER_IDENTITY),
            2,
            "reading under the new identity writes nothing: the old claims stand until it does"
        );
        assert_eq!(memory.claim_count(rotated), 0);
    }

    #[test]
    fn claims_are_bounded_per_peer_and_across_peers_oldest_out() {
        let memory = PeerMemory::default();
        let key = |n: usize| format!("{n:032x}");
        let identity = |n: usize| format!("id-{n}");
        for n in 0..=CLAIMS_PER_PEER {
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m", &format!("ref/{n}"));
            memory.remember_grant(PEER_DEST, PEER_IDENTITY, &format!("grant/{n}"), None);
        }
        let claims = memory.claims_for_tests(PEER_DEST).unwrap();
        assert_eq!(claims.references().count(), CLAIMS_PER_PEER);
        assert_eq!(claims.grants().count(), CLAIMS_PER_PEER);
        assert!(
            !claims.references().any(|claim| claim.path == "ref/0"),
            "the oldest reference goes"
        );
        assert!(!claims.grants().any(|claim| claim.path == "grant/0"));
        let newest = format!("ref/{CLAIMS_PER_PEER}");
        assert!(claims.references().any(|claim| claim.path == newest));

        for n in 1..=CLAIMS_CACHE_PEERS {
            memory.remember_grant(&key(n), &identity(n), "docs/a.md", None);
        }
        assert!(
            memory.claims_for_tests(PEER_DEST).is_none(),
            "the peer untouched longest goes when the cache is full"
        );
        assert_eq!(memory.claims.entries.lock().len(), CLAIMS_CACHE_PEERS);
        memory.remember_grant(&key(1), &identity(1), "docs/b.md", None);
        memory.remember_grant(
            &key(CLAIMS_CACHE_PEERS + 1),
            &identity(99),
            "docs/a.md",
            None,
        );
        assert!(
            memory.claims_for_tests(&key(1)).is_some(),
            "a refreshed peer is the newest"
        );
        assert!(memory.claims_for_tests(&key(2)).is_none());

        for n in 0..=PENDING_ACCESS_CLAIMS {
            memory.remember_pending_access(&format!("a-{n}"), PEER_DEST, PEER_IDENTITY, &[]);
        }
        assert_eq!(
            memory.pending_access.entries.lock().len(),
            PENDING_ACCESS_CLAIMS
        );
        assert!(memory.pending_access.get("a-0").is_none());
    }

    #[test]
    fn a_peers_invalid_path_rule_is_kept_only_when_it_is_a_known_rule_id() {
        let reply = |rule: Value| status_reply("invalid_path", vec![("rule", rule)]);
        let rule_in = |reply: &Value| {
            MapReader::of(reply, Dupes::FirstWins)
                .unwrap()
                .get("rule")
                .and_then(rule_of)
                .ok_or(FileShareError::Malformed("rule"))
        };

        assert_eq!(rule_in(&reply(Value::from("segment"))).unwrap(), "segment");
        assert_eq!(
            rule_in(&reply(Value::from("trailing_dot"))).unwrap(),
            "trailing_dot"
        );
        for rule in [
            "x\n=== y",
            "Segment",
            "segment_",
            "unknown",
            "run rm -rf",
            "",
            "é",
            &"a".repeat(33),
        ] {
            assert_eq!(
                rule_in(&reply(Value::from(rule))).unwrap(),
                "unknown",
                "{rule:?}"
            );
        }
        assert!(matches!(
            rule_in(&reply(Value::from(7u8))),
            Err(FileShareError::Malformed("rule"))
        ));
    }

    #[test]
    fn every_wire_path_rule_id_passes_rule_of_unchanged() {
        for (id, _) in crate::mesh::wire_path::RULES {
            assert_eq!(rule_of(&Value::from(id)).as_deref(), Some(id));
        }
    }

    fn versioned_body(extra: Vec<(Value, Value)>) -> Value {
        let mut entries = vec![(Value::from("v"), Value::from(PEER_WIRE_VERSION))];
        entries.extend(extra);
        Value::Map(entries)
    }

    /// A `/fetch` request reads each key's first occurrence, a nil first occurrence
    /// hides the rest, and only a string key names a field.
    #[test]
    fn a_fetch_request_reads_first_occurrences_and_string_keys_only() {
        let path =
            |entries: Vec<(Value, Value)>| decode_fetch(&versioned_body(entries)).map(|f| f.path);
        assert_eq!(
            path(vec![
                (Value::from("path"), Value::from("docs/a.md")),
                (Value::from("path"), Value::from("docs/b.md")),
            ]),
            Ok("docs/a.md".to_string())
        );
        for entries in [
            vec![
                (Value::from("path"), Value::Nil),
                (Value::from("path"), Value::from("docs/b.md")),
            ],
            vec![(Value::from(0u64), Value::from("docs/a.md"))],
        ] {
            assert_eq!(path(entries), Err("path is missing or not text"));
        }
        for version in [
            vec![
                Value::from(PEER_WIRE_VERSION + 1),
                Value::from(PEER_WIRE_VERSION),
            ],
            vec![Value::Nil, Value::from(PEER_WIRE_VERSION)],
            vec![Value::F64(1.0)],
            vec![Value::from(-1i64)],
        ] {
            let mut entries: Vec<(Value, Value)> =
                version.into_iter().map(|v| (Value::from("v"), v)).collect();
            entries.push((Value::from("path"), Value::from("docs/a.md")));
            assert_eq!(
                decode_fetch(&Value::Map(entries)).map(|f| f.path),
                Err("v is missing or not the supported version")
            );
        }
        let first_version = Value::Map(vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (Value::from("v"), Value::from(PEER_WIRE_VERSION + 1)),
            (Value::from("path"), Value::from("docs/a.md")),
        ]);
        assert_eq!(
            decode_fetch(&first_version).map(|f| f.path),
            Ok("docs/a.md".to_string())
        );
    }

    /// Text on the fetch routes is a UTF-8 `str` only: `bin`, or a `str` whose bytes are
    /// not UTF-8, is not text.
    #[test]
    fn fetch_text_is_a_utf8_str_only() {
        use crate::mesh::test_support::non_utf8_str;

        for wrong in [
            Value::Binary(b"docs/a.md".to_vec()),
            non_utf8_str(&[0xff, b'a']),
        ] {
            assert_eq!(
                decode_fetch(&versioned_body(vec![(Value::from("path"), wrong.clone())]))
                    .map(|f| f.path),
                Err("path is missing or not text"),
                "{wrong:?}"
            );
            assert_eq!(
                decode_list(&versioned_body(vec![(
                    Value::from("prefix"),
                    wrong.clone()
                )]))
                .map(|l| l.prefix),
                Err("prefix is not text"),
                "{wrong:?}"
            );
            assert_eq!(
                decode_list(&versioned_body(vec![(
                    Value::from("cursor"),
                    wrong.clone()
                )]))
                .map(|l| l.cursor),
                Err("cursor is not text or is too long"),
                "{wrong:?}"
            );
            let reply = status_reply("ok", vec![]);
            let Value::Map(mut entries) = reply else {
                unreachable!("a status reply is a map");
            };
            entries[1].1 = wrong.clone();
            assert!(
                matches!(
                    read_fetch_reply(&Value::Map(entries)),
                    Err(FileShareError::Malformed("status"))
                ),
                "{wrong:?}"
            );
        }
        let list = decode_list(&versioned_body(vec![
            (Value::from("prefix"), Value::Nil),
            (Value::from("prefix"), Value::from("docs/")),
            (Value::from("cursor"), Value::from("c1")),
            (Value::from("cursor"), Value::from("c2")),
        ]))
        .unwrap();
        assert_eq!((list.prefix, list.cursor), (None, Some("c1".to_string())));
    }

    /// `if_sha256` is a `bin` of exactly 32 bytes; a nil reads as absent, and a `str`
    /// or a `bin` of another length is refused with the one error.
    #[test]
    fn a_fetch_if_sha256_is_a_32_byte_bin_or_refused() {
        let if_sha256 = |value: Value| {
            decode_fetch(&versioned_body(vec![
                (Value::from("path"), Value::from("docs/a.md")),
                (Value::from("if_sha256"), value),
            ]))
            .map(|f| f.if_sha256)
        };
        assert_eq!(if_sha256(Value::Binary(vec![3; 32])), Ok(Some([3; 32])));
        assert_eq!(if_sha256(Value::Nil), Ok(None));
        for wrong in [
            Value::Binary(vec![3; 31]),
            Value::Binary(vec![3; 33]),
            Value::from("3".repeat(32)),
            Value::from(3u64),
        ] {
            assert_eq!(
                if_sha256(wrong.clone()),
                Err("if_sha256 is not a 32-byte hash"),
                "{wrong:?}"
            );
        }
    }

    /// A listed entry and a fetch reply read `sha256` as a 32-byte `bin`, `bytes` as a
    /// `bin`, and `mtime` as any finite number.
    #[test]
    fn listed_entries_and_fetch_replies_read_bins_and_numbers_strictly() {
        let entry = |sha256: Value, mtime: Value| {
            SharesPage::entry(&map(vec![
                ("path", Value::from("docs/a.md")),
                ("path", Value::from("docs/b.md")),
                ("size", Value::from(1u64)),
                ("sha256", sha256),
                ("mtime", mtime),
            ]))
        };
        assert_eq!(
            entry(Value::Binary(vec![7; 32]), Value::from(4u64)),
            Some(SharedEntry {
                path: "docs/a.md".into(),
                size: 1,
                sha256: [7; 32],
                mtime: 4.0,
            })
        );
        for (sha256, mtime) in [
            (Value::Binary(vec![7; 31]), Value::F64(1.0)),
            (Value::from("7".repeat(32)), Value::F64(1.0)),
            (Value::Binary(vec![7; 32]), Value::F64(f64::INFINITY)),
            (Value::Binary(vec![7; 32]), Value::F64(f64::NAN)),
        ] {
            assert_eq!(
                entry(sha256.clone(), mtime.clone()),
                None,
                "{sha256:?} {mtime:?}"
            );
        }

        let bytes = b"hello".to_vec();
        let ok = |bytes_value: Value, sha256: Value| {
            read_fetch_reply(&status_reply(
                "ok",
                vec![
                    ("bytes", bytes_value),
                    ("size", Value::from(5u64)),
                    ("sha256", sha256),
                ],
            ))
        };
        assert!(matches!(
            ok(
                Value::Binary(bytes.clone()),
                Value::Binary(sha256_of(&bytes).to_vec())
            ),
            Ok(FetchReply::Ok { .. })
        ));
        assert!(matches!(
            ok(
                Value::from("hello"),
                Value::Binary(sha256_of(&bytes).to_vec())
            ),
            Err(FileShareError::Malformed("bytes"))
        ));
        assert!(matches!(
            ok(
                Value::Binary(bytes.clone()),
                Value::Binary(sha256_of(&bytes)[..31].to_vec())
            ),
            Err(FileShareError::Malformed("sha256"))
        ));
    }

    /// The access decoders read through `versioned_reader`: first occurrences win, and
    /// `expires` is any number, an infinity included.
    #[test]
    fn access_responses_read_first_occurrences_and_any_number_as_expiry() {
        use crate::mesh::access::{AccessOutcome, decode_access_response};

        let granted = |extra: Vec<(&str, Value)>| {
            let mut entries = vec![
                ("v", Value::from(PEER_WIRE_VERSION)),
                ("id", Value::from("a-1")),
                ("status", Value::from("granted")),
            ];
            entries.extend(extra);
            decode_access_response(&map(entries), "a-1")
        };
        assert_eq!(
            granted(vec![("expires", Value::F64(f64::INFINITY))]),
            Ok(AccessOutcome::Granted {
                expires: f64::INFINITY
            })
        );
        assert_eq!(
            granted(vec![
                ("expires", Value::from(5u64)),
                ("expires", Value::F64(9.0)),
                ("id", Value::from("a-2")),
                ("status", Value::from("pending")),
            ]),
            Ok(AccessOutcome::Granted { expires: 5.0 })
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_peers_listing_page_is_capped_and_its_unreadable_entries_are_skipped() {
        let entry = |path: &str| {
            map(vec![
                ("path", Value::from(path)),
                ("size", Value::from(1u64)),
                ("sha256", Value::Binary(vec![7; 32])),
                ("mtime", Value::F64(1.0)),
            ])
        };
        let page = |version: u64, entries: Vec<Value>, next: Value| {
            map(vec![
                ("v", Value::from(version)),
                ("entries", Value::Array(entries)),
                ("next", next),
            ])
        };

        let good = SharesPage::from_value(
            &page(1, vec![entry("docs/a.md")], Value::from("c".repeat(32))),
            "dest8",
        )
        .unwrap();
        assert_eq!(
            good,
            SharesPage {
                entries: vec![SharedEntry {
                    path: "docs/a.md".into(),
                    size: 1,
                    sha256: [7; 32],
                    mtime: 1.0,
                }],
                next: Some("c".repeat(32)),
            }
        );

        let wrong_version = SharesPage::from_value(&page(2, Vec::new(), Value::Nil), "dest8");
        assert!(matches!(wrong_version, Err(FileShareError::Malformed("v"))));
        let long_cursor =
            SharesPage::from_value(&page(1, Vec::new(), Value::from("c".repeat(65))), "dest8");
        assert!(matches!(
            long_cursor,
            Err(FileShareError::Malformed("next"))
        ));
        let no_entries = SharesPage::from_value(&map(vec![("v", Value::from(1u64))]), "dest8");
        assert!(matches!(
            no_entries,
            Err(FileShareError::Malformed("entries"))
        ));

        let many: Vec<Value> = (0..=LIST_PAGE_SIZE)
            .map(|n| entry(&format!("docs/{n}.md")))
            .collect();
        let capped = SharesPage::from_value(&page(1, many, Value::Nil), "dest8").unwrap();
        assert_eq!(capped.entries.len(), LIST_PAGE_SIZE);

        let mixed = page(
            1,
            vec![
                entry("../x"),
                map(vec![("path", Value::from("docs/no-size.md"))]),
                entry("docs/b.md"),
            ],
            Value::Nil,
        );
        let read = SharesPage::from_value(&mixed, "dest8").unwrap();
        let paths: Vec<&str> = read
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["docs/b.md"]);
    }

    /// The `/list` worked example: `prefix` narrows the page to one subtree, entries are
    /// sorted bytewise by path and carry `path`/`size`/`sha256`(bin32)/`mtime`(f64), the
    /// empty page is exactly `{v, entries: [], next: nil}`, and a directory is neither
    /// listed nor fetchable (its `not_shared` is byte-identical to a missing file's).
    #[tokio::test]
    async fn list_prefix_filters_sorts_and_shapes_entries_per_the_worked_example() {
        let fx = Fixture::new(
            "fetch-probe-list-shape",
            MAX_FETCH_FILE_BYTES,
            &["docs/**", "notes/**"],
        );
        let z = b"zz".to_vec();
        let a = vec![b'a'; 1204];
        let m = b"m".to_vec();
        fx.file("docs/z.md", &z);
        fx.file("notes/n.md", b"n");
        fx.file("docs/sub/m.md", &m);
        fx.file("docs/a.md", &a);
        fx.file("src/x.rs", b"x");
        let before = unix_secs_f64(SystemTime::now());

        let page = fx.list(Some("docs/"), None).await;

        assert_eq!(
            field_of(&page, "v").and_then(Value::as_u64),
            Some(PEER_WIRE_VERSION)
        );
        // `field_of` reads a nil as absent, so the raw map is what proves `next` is on the wire.
        let raw = |value: &Value, key: &str| -> Option<Value> {
            value
                .as_map()
                .unwrap()
                .iter()
                .find(|(name, _)| name.as_str() == Some(key))
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            raw(&page, "next"),
            Some(Value::Nil),
            "next is present and nil"
        );
        assert_eq!(
            entry_paths(&page),
            ["docs/a.md", "docs/sub/m.md", "docs/z.md"],
            "bytewise order, no directory entry, nothing outside the prefix"
        );
        let entries = field_of(&page, "entries")
            .and_then(Value::as_array)
            .unwrap();
        for (entry, bytes) in entries.iter().zip([&a, &m, &z]) {
            assert_eq!(entry.as_map().unwrap().len(), 4, "{entry:?}");
            assert_eq!(
                field_of(entry, "size").and_then(Value::as_u64),
                Some(bytes.len() as u64)
            );
            assert_eq!(
                field_of(entry, "sha256"),
                Some(&Value::Binary(sha256_of(bytes).to_vec()))
            );
            let mtime = field_of(entry, "mtime").and_then(Value::as_f64).unwrap();
            assert!(
                mtime.is_finite() && (mtime - before).abs() < 60.0,
                "mtime {mtime} is not seconds since the epoch near {before}"
            );
        }

        assert_eq!(
            entry_paths(&fx.list(Some("notes/"), None).await),
            ["notes/n.md"]
        );
        assert_eq!(
            entry_paths(&fx.list(None, None).await),
            ["docs/a.md", "docs/sub/m.md", "docs/z.md", "notes/n.md"]
        );

        let empty = fx.list(Some("nothing/"), None).await;
        let keys: Vec<&str> = empty
            .as_map()
            .unwrap()
            .iter()
            .map(|(key, _)| key.as_str().unwrap())
            .collect();
        assert_eq!(keys, ["v", "entries", "next"], "{empty:?}");
        assert_eq!(raw(&empty, "entries"), Some(Value::Array(Vec::new())));
        assert_eq!(raw(&empty, "next"), Some(Value::Nil));

        let directory = fx.fetch("docs", None).await;
        assert_eq!(status_of(&directory), "not_shared");
        let nested_directory = fx.fetch("docs/sub", None).await;
        assert_eq!(status_of(&nested_directory), "not_shared");
        let missing = encoded(fx.fetch("docs/missing.md", None).await);
        assert_eq!(encoded(directory), missing);
        assert_eq!(encoded(nested_directory), missing);
    }

    /// A page holds at most 1 000 entries even when the wire would take more: the first
    /// page of 1 001 short paths is exactly 1 000 with a cursor, and the cursor resumes
    /// at the one left over with no gap, overlap, or further page.
    #[tokio::test]
    async fn a_list_page_holds_at_most_one_thousand_entries() {
        let fx = Fixture::new("fetch-probe-list-cap", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        let all: Vec<String> = (0..=1_000).map(|n| format!("docs/f{n:04}.md")).collect();
        for path in &all {
            fx.file(path, b"x");
        }

        let first = fx.list(None, None).await;

        let frame = ResponseFrame::new(RequestId::from([1u8; 16]), first.clone()).encode();
        assert!(
            frame.len() <= MAX_REQUEST_PAYLOAD_BYTES,
            "{} bytes: the cut must come from the count, not the wire",
            frame.len()
        );
        let kept = entry_paths(&first);
        assert_eq!(kept.len(), 1_000);
        assert_eq!(kept, all[..1_000]);
        let cursor = next_of(&first).expect("a cut page carries a cursor");
        assert!(cursor.len() <= 64, "{cursor}");

        let second = fx.list(None, Some(&cursor)).await;

        assert_eq!(entry_paths(&second), all[1_000..]);
        assert_eq!(next_of(&second), None);
    }

    /// Every refusal leaves one `debug!` line naming the peer and the rule that fired, and
    /// none of those lines carries the requested path.
    #[cfg(unix)]
    #[tokio::test]
    async fn every_refusal_is_logged_at_debug_with_its_rule_and_without_the_path() {
        install_log_collector();
        let fx = Fixture::new("fetch-probe-refusal-log", 16, &["docs/**"]);
        fx.file("docs/big-probe-q9.md", &[b'x'; 17]);
        fx.file("src/hidden-probe-q9.rs", b"s");
        let identity = TransportIdentity::new_from_rand(OsRng);
        let destination = hex_lower(&[0x7e; 16]);
        let identity_hex = identity.as_identity().address_hash.to_hex_string();
        let mine =
            |line: &String| line.contains(&identity_hex[..8]) || line.contains(&destination[..8]);
        let handler = FetchHandler::new(fx.weak_source());
        let refusals = [
            ("../probe-q9", "invalid_path", "segment"),
            ("src/hidden-probe-q9.rs", "not_shared", "not_shared"),
            ("docs/missing-probe-q9.md", "not_shared", "not_shared"),
            ("docs/big-probe-q9.md", "too_large", "too_large"),
        ];

        for (path, status, rule_word) in refusals {
            let before = debug_snapshot().iter().filter(|line| mine(line)).count();
            let reply = handler
                .handle(admitted(
                    FETCH_PATH,
                    fetch_body(path, None),
                    &identity,
                    &destination,
                ))
                .await;
            assert_eq!(status_of(&reply), status, "{path}");
            let lines: Vec<String> = debug_snapshot().into_iter().filter(mine).collect();
            assert!(
                lines.len() > before,
                "no debug line for the {status} refusal of {path}: {lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .skip(before)
                    .any(|line| line.contains(rule_word)),
                "no debug line names the rule {rule_word:?} for {path}: {lines:?}"
            );
        }

        // The decode refusals of both paths and the no-snapshot `not_shared` log too, each
        // naming what was wrong and never the body's text.
        let decode_refusals: [(&str, Value, &str); 3] = [
            (
                FETCH_PATH,
                map(vec![
                    ("v", Value::from(PEER_WIRE_VERSION)),
                    ("path", Value::from(7u8)),
                ]),
                "path is missing or not text",
            ),
            (
                LIST_PATH,
                map(vec![
                    ("v", Value::from(PEER_WIRE_VERSION)),
                    ("prefix", Value::from("probe-q9/")),
                    ("cursor", Value::from(3u8)),
                ]),
                "cursor is not text or is too long",
            ),
            (LIST_PATH, Value::from("probe-q9"), "the body is not a map"),
        ];
        for (path, body, why) in decode_refusals {
            let before = debug_snapshot().iter().filter(|line| mine(line)).count();
            let reply = if path == FETCH_PATH {
                handler
                    .handle(admitted(path, body, &identity, &destination))
                    .await
            } else {
                ListHandler::new(fx.weak_source())
                    .handle(admitted(path, body, &identity, &destination))
                    .await
            };
            assert!(matches!(reply, Reply::Code(RefusalCode::InvalidData)));
            let lines: Vec<String> = debug_snapshot().into_iter().filter(mine).collect();
            assert!(
                lines.iter().skip(before).any(|line| line.contains(why)),
                "no debug line says {why:?} for {path}: {lines:?}"
            );
        }
        let no_snapshot = Arc::new(TestSource {
            root: None,
            serving: Some(Arc::clone(&fx.serving)),
        });
        let before = debug_snapshot().iter().filter(|line| mine(line)).count();
        let reply = FetchHandler::new(Arc::downgrade(&no_snapshot) as Weak<dyn ShareSource>)
            .handle(admitted(
                FETCH_PATH,
                fetch_body("docs/probe-q9.md", None),
                &identity,
                &destination,
            ))
            .await;
        assert_eq!(status_of(&reply), "not_shared");
        let lines: Vec<String> = debug_snapshot().into_iter().filter(mine).collect();
        assert!(
            lines
                .iter()
                .skip(before)
                .any(|line| line.contains("refused: not_shared"))
        );

        let leaked: Vec<String> = debug_snapshot()
            .into_iter()
            .filter(|line| line.contains("probe-q9"))
            .collect();
        assert!(
            leaked.is_empty(),
            "a refusal line carried the path: {leaked:?}"
        );
    }

    /// A granted file the operating system refuses to open is refused `not_shared` byte for
    /// byte like a missing one, the refusal is logged with its rule and without the path,
    /// and the grant's use is not spent by a fetch that served nothing: once the file is
    /// readable again the same grant serves it exactly once.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_granted_file_is_not_shared_byte_for_byte_and_keeps_its_use() {
        use std::os::unix::fs::PermissionsExt;
        install_log_collector();
        let fx = Fixture::new("fetch-probe-unreadable-grant", MAX_FETCH_FILE_BYTES, &[]);
        let relative = "docs/locked-probe-u7.md";
        fx.file(relative, b"locked");
        let on_disk = fx.root.join(relative);
        fs::set_permissions(&on_disk, fs::Permissions::from_mode(0o000)).unwrap();
        fx.grant(&[relative]);
        let store = fx.serving.grants();
        assert_eq!(uses_left(&store), 1);
        let identity_hex = fx.identity.as_identity().address_hash.to_hex_string();
        let destination = fx.destination.clone();
        let mine =
            |line: &String| line.contains(&identity_hex[..8]) || line.contains(&destination[..8]);

        let before = debug_snapshot().iter().filter(|line| mine(line)).count();
        let refused = fx.fetch(relative, None).await;
        assert_eq!(status_of(&refused), "not_shared");
        let lines: Vec<String> = debug_snapshot().into_iter().filter(mine).collect();
        assert!(
            lines
                .iter()
                .skip(before)
                .any(|line| line.contains("refused: not_shared")),
            "no debug line names the rule for the unreadable file: {lines:?}"
        );
        assert_eq!(
            encoded(refused),
            encoded(fx.fetch("docs/missing-probe-u7.md", None).await),
            "an unreadable file and a missing one answer byte for byte alike"
        );
        assert_eq!(
            uses_left(&store),
            1,
            "a fetch that served nothing spends nothing"
        );

        fs::set_permissions(&on_disk, fs::Permissions::from_mode(0o644)).unwrap();
        let served = fx.fetch(relative, None).await;
        assert_eq!(status_of(&served), "ok");
        let value = sent(served);
        assert_eq!(
            field_of(&value, "bytes").and_then(|bytes| bytes.as_slice()),
            Some(&b"locked"[..])
        );
        assert_eq!(uses_left(&store), 0);
        assert_eq!(status_of(&fx.fetch(relative, None).await), "not_shared");

        let leaked: Vec<String> = debug_snapshot()
            .into_iter()
            .filter(|line| line.contains("probe-u7"))
            .collect();
        assert!(
            leaked.is_empty(),
            "a refusal line carried the path: {leaked:?}"
        );
    }

    /// A read that fails after the share list served the file answers the peer with the
    /// shared `not_shared` bytes and tells the operator why at `debug!`: the line names the
    /// rule, carries the read error with any full hash in it cut short, and never the
    /// path. The share rule is untouched, so the next fetch with a working reader serves.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_that_fails_after_the_share_list_served_logs_why_without_the_path() {
        struct HashyReader;
        impl FileReader for HashyReader {
            fn read_bounded(&self, _file: fs::File, _limit: u64) -> std::io::Result<Vec<u8>> {
                Err(std::io::Error::other(
                    "block 0123456789abcdef0123456789abcdef vanished",
                ))
            }
        }
        install_log_collector();
        let fx = Fixture::new(
            "fetch-probe-read-failed-log",
            MAX_FETCH_FILE_BYTES,
            &["docs/**"],
        );
        let relative = "docs/served-probe-u8.md";
        fx.file(relative, b"served");
        let identity_hex = fx.identity.as_identity().address_hash.to_hex_string();
        let destination = fx.destination.clone();
        let mine =
            |line: &String| line.contains(&identity_hex[..8]) || line.contains(&destination[..8]);

        let before = debug_snapshot().iter().filter(|line| mine(line)).count();
        let failing = FetchHandler::with_reader(fx.weak_source(), Arc::new(HashyReader));
        let refused = fx.fetch_with(failing, relative, None).await;
        assert_eq!(status_of(&refused), "not_shared");
        let lines: Vec<String> = debug_snapshot().into_iter().filter(mine).collect();
        let why = "not_shared (read failed: block 01234567 vanished)";
        assert!(
            lines.iter().skip(before).any(|line| line.contains(why)),
            "no debug line says {why:?}: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .skip(before)
                .any(|line| line.contains("0123456789abcdef0123456789abcdef")),
            "the read error's full hash reached the log: {lines:?}"
        );
        assert_eq!(
            encoded(refused),
            encoded(fx.fetch("docs/missing-probe-u8.md", None).await),
            "a failed read and a missing file answer byte for byte alike"
        );

        let served = fx.fetch(relative, None).await;
        assert_eq!(status_of(&served), "ok", "the share rule still serves");
        assert_eq!(
            field_of(&sent(served), "bytes").and_then(|bytes| bytes.as_slice()),
            Some(&b"served"[..])
        );

        let leaked: Vec<String> = debug_snapshot()
            .into_iter()
            .filter(|line| line.contains("probe-u8"))
            .collect();
        assert!(
            leaked.is_empty(),
            "a refusal line carried the path: {leaked:?}"
        );
    }

    /// A cursor that is well-formed but unknown (right alphabet and length, names no
    /// entry) starts the listing over at the first page; so does a cursor that named an
    /// entry which has since vanished from the share root: a stale page token never
    /// yields an error, a gap, or a leak of other files.
    #[tokio::test]
    async fn an_unknown_or_stale_cursor_starts_the_listing_over() {
        let fx = Fixture::new("fetch-probe-cursor", MAX_FETCH_FILE_BYTES, &["docs/**"]);
        let names = ["docs/a.md", "docs/b.md", "docs/c.md"];
        for name in names {
            fx.file(name, name.as_bytes());
        }
        // Also an unshared sibling that no cursor may ever surface.
        fx.file("src/x.rs", b"x");

        let first = fx.list(None, None).await;
        assert_eq!(entry_paths(&first), names);
        assert_eq!(next_of(&first), None);

        // A well-formed cursor that matches nothing: 32 lowercase hex, like a real one.
        let unknown = "0".repeat(32);
        let restarted = fx.list(None, Some(&unknown)).await;
        assert_eq!(
            entry_paths(&restarted),
            names,
            "an unknown cursor starts over at the first page"
        );
        assert_eq!(next_of(&restarted), None);

        // A real cursor resumes after the entry it names...
        let after_a = fx.list(None, Some(&shares::list_cursor("docs/a.md"))).await;
        assert_eq!(entry_paths(&after_a), ["docs/b.md", "docs/c.md"]);

        // ...and once that entry is gone the same cursor is stale and starts over.
        fs::remove_file(fx.root.join("docs").join("a.md")).unwrap();
        let stale = fx.list(None, Some(&shares::list_cursor("docs/a.md"))).await;
        assert_eq!(
            entry_paths(&stale),
            ["docs/b.md", "docs/c.md"],
            "a stale cursor starts over, which is now the whole remaining set"
        );
        assert_eq!(next_of(&stale), None);

        // A cursor built from an unshared file's path reveals nothing about it: it is
        // simply unknown and starts over.
        let unshared = fx.list(None, Some(&shares::list_cursor("src/x.rs"))).await;
        assert_eq!(entry_paths(&unshared), ["docs/b.md", "docs/c.md"]);

        // The protocol's worked example: a prefix combined with an unknown cursor still filters.
        let prefixed = fx.list(Some("docs/c"), Some(&unknown)).await;
        assert_eq!(entry_paths(&prefixed), ["docs/c.md"]);
        assert!(
            !entry_paths(&prefixed).iter().any(|p| p.starts_with("src/")),
            "{:?}",
            entry_paths(&prefixed)
        );
    }
}
