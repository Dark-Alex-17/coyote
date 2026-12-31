//! The files a worker has published to its requesters: one row per file a reply carried
//! or named, the grant that lets the requesting destination fetch it, and when that grant
//! lapses. The file is shared between processes, so every change re-reads it under
//! `artifacts.lock` and writes it back before the lock is released.

use crate::config::mesh_config::MAX_INLINE_FILE_TOTAL;
use crate::config::paths;
use crate::mesh::fsio::read_capped_nofollow;
use crate::mesh::grants::GrantStore;
use crate::mesh::inbox::write_staged;
use crate::mesh::message::{MAX_PARTS, MAX_PARTS_BYTES, PartLimits, RawPart};
use crate::mesh::schema::Remedy;
use crate::mesh::shares::BuiltinDeny;
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::{Artifact, WorkArea, confine_in};
use crate::mesh::work::constants::{
    WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY, WORK_ARTIFACT_MAX_PER_TASK,
};
use crate::mesh::work::fields::unix_secs;
use crate::mesh::work::store::VersionedDoc;
use crate::mesh::{decode_hex, hex_lower, mesh_cache_dir, redact_hashes};
use crate::utils::fs::{EXCLUSIVE_LOCK_WAIT, ExclusiveLock, create_private_dir_all};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime};

const NOUN: &str = "work artifact index";

/// Rows go when their grants lapse, so the index stays far below this; it bounds a
/// runaway or hostile file.
pub(crate) const WORK_ARTIFACTS_MAX_BYTES: u64 = 16 * 1024 * 1024;

const ARTIFACTS_DOC: VersionedDoc<ArtifactIndexFile> =
    VersionedDoc::new(NOUN, NOUN, Remedy::Cache, WORK_ARTIFACTS_MAX_BYTES);

/// What a file part adds to the encoded `parts` array beside its name, reference and
/// inline bytes: its keys, size, hash and their headers, rounded up.
const PART_OVERHEAD_BYTES: u64 = 128;

/// Opens the list of granted files a reply has no part for.
const LISTED_LEAD: &str = "More files are ready to fetch by path:";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactIndexFile {
    pub artifacts: Vec<ArtifactRow>,
}

/// One published file. `path` is its wire path under the work root, so its first segment
/// is the requester's identity. A file that went inline has no grant; its row is kept so
/// publishing the task again rebuilds the same part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactRow {
    pub task: String,
    /// The requesting destination, the only one the grant lets fetch the file.
    pub destination: String,
    pub path: String,
    pub bytes: u64,
    /// Lower-hex.
    pub sha256: String,
    pub grant_id: Option<String>,
    /// Unix seconds.
    pub expires_at: u64,
    /// Whether this file is the manifest listing the task's rows marked `in_manifest`. It
    /// sits at the root of the identity's area rather than in a session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manifest: bool,
    /// Whether the reply names this file only in its manifest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_manifest: bool,
    /// How many of the task's outputs its reply withheld; set on the task's last row only.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub withheld: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl ArtifactRow {
    fn identity(&self) -> &str {
        self.path.split('/').next().unwrap_or_default()
    }
}

/// A file offered for publishing, named relative to the session dir. `held` carries bytes
/// that live in memory rather than in the session dir; such a file only goes inline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offered {
    pub name: WirePath,
    pub bytes: u64,
    pub held: Option<Vec<u8>>,
}

impl Offered {
    pub(crate) fn file(artifact: &Artifact) -> Self {
        Self {
            name: artifact.path.clone(),
            bytes: artifact.bytes,
            held: None,
        }
    }

    pub(crate) fn held(name: WirePath, bytes: Vec<u8>) -> Self {
        Self {
            name,
            bytes: bytes.len() as u64,
            held: Some(bytes),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placement {
    Inline,
    Reference,
    /// Granted and named in the reply's content, with no part of its own.
    Listed,
    /// Granted and named in the manifest file the reply's content names.
    Manifest,
    /// Neither carried nor named: a deny covers it, it is past the per-task cap, or the
    /// manifest had no room left for it. The reply's content counts it.
    Withheld,
    Left,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// One per offered file, in offer order.
    pub placements: Vec<Placement>,
    pub listed: Vec<WirePath>,
    /// Set when any file is placed `Manifest`.
    pub manifest: Option<Manifest>,
    /// How many files are placed `Withheld`, plus the publication's `skipped` outputs.
    pub withheld: usize,
}

/// The file, named `name` at the root of the identity's area and `path` on the wire,
/// that lists the `count` granted files a reply carries no part for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Manifest {
    pub name: WirePath,
    pub path: WirePath,
    pub count: usize,
}

/// How many names past the first the manifest tries before the publish gives up.
const MANIFEST_NAME_TRIES: usize = 100;

/// Where each of `offered` goes, in order: inline while it fits the inline caps, else a
/// reference part while the reply has room for one, else listed by path. When that
/// listing would not fit `listing_budget` characters, every file without a part goes in
/// a manifest instead, the manifest takes a part of its own, displacing the last file
/// part into itself if the parts are full, and the lines past `max_file_bytes` are
/// withheld. A file a built-in deny names, or past `WORK_ARTIFACT_MAX_PER_TASK`, is
/// withheld; one in a reserved directory, or with no wire path under the work root, is
/// left out. `taken` holds the wire paths the index already has rows for, which the
/// manifest's name avoids.
fn plan(
    publication: &Publication<'_>,
    offered: &[Offered],
    taken: &HashSet<String>,
) -> Result<Plan> {
    let area = publication.area;
    let deny = BuiltinDeny::new(&paths::workspace_config_dirs(), true);
    let mut room = PartRoom::new(publication.limits);
    let mut plan = Plan::default();
    let mut paths = Vec::with_capacity(offered.len());
    let mut counted = 0;
    for offer in offered {
        let path = area
            .share_path(&offer.name)
            .ok()
            .filter(|_| !WorkArea::is_reserved(&offer.name.to_relative_path()));
        let placement = match &path {
            None => Placement::Left,
            Some(path) if deny.names(path.as_str()) || counted == WORK_ARTIFACT_MAX_PER_TASK => {
                Placement::Withheld
            }
            Some(_) if room.take_inline(&offer.name, offer.bytes) => Placement::Inline,
            Some(_) if offer.held.is_some() => Placement::Left,
            Some(path) if room.take_reference(&offer.name, path) => Placement::Reference,
            Some(path) => {
                plan.listed.push(path.clone());
                Placement::Listed
            }
        };
        if !matches!(placement, Placement::Left | Placement::Withheld) {
            counted += 1;
        }
        plan.placements.push(placement);
        paths.push(path);
    }
    plan.withheld = count(&plan.placements, Placement::Withheld) + publication.skipped;
    let tail = content_tail(&plan.listed, None, plan.withheld);
    if tail.chars().count() <= publication.listing_budget {
        return Ok(plan);
    }
    plan.listed.clear();
    for placement in &mut plan.placements {
        if *placement == Placement::Listed {
            *placement = Placement::Manifest;
        }
    }
    let name = manifest_name(area, publication.task, offered, taken)?;
    let mut manifest = Manifest {
        path: area.identity_share_path(&name)?,
        name,
        count: 0,
    };
    loop {
        let bytes = withhold_past(&mut plan.placements, &paths, publication.max_file_bytes);
        if count(&plan.placements, Placement::Manifest) == 0
            || fits_a_part(
                publication.limits,
                offered,
                &plan.placements,
                &paths,
                &manifest,
                bytes,
            )
        {
            break;
        }
        let Some(last) = (0..offered.len()).rev().find(|at| {
            plan.placements[*at] == Placement::Reference
                || (plan.placements[*at] == Placement::Inline && offered[*at].held.is_none())
        }) else {
            break;
        };
        plan.placements[last] = Placement::Manifest;
    }
    plan.withheld = count(&plan.placements, Placement::Withheld) + publication.skipped;
    manifest.count = count(&plan.placements, Placement::Manifest);
    if manifest.count > 0 {
        plan.manifest = Some(manifest);
    }
    Ok(plan)
}

fn count(placements: &[Placement], wanted: Placement) -> usize {
    placements
        .iter()
        .filter(|placement| **placement == wanted)
        .count()
}

/// Withholds the `Manifest` placements whose lines would take the manifest past
/// `max_bytes`, and returns the size of the manifest the rest make.
fn withhold_past(placements: &mut [Placement], paths: &[Option<WirePath>], max_bytes: u64) -> u64 {
    let mut bytes = 0u64;
    for (placement, path) in placements.iter_mut().zip(paths) {
        if *placement != Placement::Manifest {
            continue;
        }
        let line = path
            .as_ref()
            .map_or(0, |path| path.as_str().len() as u64 + 1);
        if bytes.saturating_add(line) <= max_bytes {
            bytes += line;
        } else {
            *placement = Placement::Withheld;
        }
    }
    bytes
}

/// Whether the parts `placements` give `offered` leave room for `manifest`, `bytes`
/// long, inline or by reference.
fn fits_a_part(
    limits: &PartLimits,
    offered: &[Offered],
    placements: &[Placement],
    paths: &[Option<WirePath>],
    manifest: &Manifest,
    bytes: u64,
) -> bool {
    let mut room = PartRoom::new(limits);
    for ((offer, placement), offer_path) in offered.iter().zip(placements).zip(paths) {
        match (placement, offer_path) {
            (Placement::Inline, _) => {
                room.take_inline(&offer.name, offer.bytes);
            }
            (Placement::Reference, Some(offer_path)) => {
                room.take_reference(&offer.name, offer_path);
            }
            _ => {}
        }
    }
    room.take_inline(&manifest.name, bytes) || room.take_reference(&manifest.name, &manifest.path)
}

/// `artifacts-<task>.txt` at the root of the identity's area, each `:` of the task id
/// spelled `_`, or with `-<n>` before `.txt` for the least n that names no file there,
/// no row in `taken` and no offered file, so nothing is overwritten and no two parts
/// share a name.
fn manifest_name(
    area: &WorkArea,
    task: &str,
    offered: &[Offered],
    taken: &HashSet<String>,
) -> Result<WirePath> {
    let task = WorkerTaskId::parse(&task.replace(':', "_"))?;
    for n in 0..=MANIFEST_NAME_TRIES {
        let name = match n {
            0 => format!("artifacts-{}.txt", task.as_str()),
            n => format!("artifacts-{}-{n}.txt", task.as_str()),
        };
        let name = WirePath::parse(&name)?;
        let used = taken.contains(area.identity_share_path(&name)?.as_str())
            || offered.iter().any(|offer| offer.name == name);
        let free = fs::symlink_metadata(area.identity_root().join(name.to_relative_path()))
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        if !used && free {
            return Ok(name);
        }
    }
    bail!("The work area already holds every file the artifact manifest could go to")
}

/// The sentence a reply's content names `listed` by, empty when there are none.
pub(crate) fn listing(listed: &[WirePath]) -> String {
    if listed.is_empty() {
        return String::new();
    }
    let paths: Vec<&str> = listed.iter().map(WirePath::as_str).collect();
    format!("{LISTED_LEAD} {}", paths.join(", "))
}

/// What a reply's content ends with for its files that have no part: the `listing(..)`
/// of `listed`, a sentence naming `manifest` and its count when there is one, and a
/// sentence counting the `withheld` files when there are any.
pub(crate) fn content_tail(
    listed: &[WirePath],
    manifest: Option<&Manifest>,
    withheld: usize,
) -> String {
    let manifest = manifest.map(|manifest| match manifest.count {
        1 => format!(
            "1 more file is listed by path in {}.",
            manifest.path.as_str()
        ),
        count => format!(
            "{count} more files are listed by path in {}.",
            manifest.path.as_str()
        ),
    });
    let withheld = match withheld {
        0 => None,
        1 => Some("1 output was withheld.".to_string()),
        count => Some(format!("{count} outputs were withheld.")),
    };
    let sentences: Vec<String> = manifest.into_iter().chain(withheld).collect();
    let listing = listing(listed);
    match (listing.is_empty(), sentences.is_empty()) {
        (true, _) => sentences.join(" "),
        (false, true) => listing,
        (false, false) => format!("{listing}. {}", sentences.join(" ")),
    }
}

/// What one reply has left for file parts, as `OutboundPeer::with_parts` counts it.
struct PartRoom {
    inline_cap: u64,
    parts: usize,
    inline: u64,
    encoded: u64,
}

impl PartRoom {
    fn new(limits: &PartLimits) -> Self {
        Self {
            inline_cap: limits.inline_max_bytes,
            parts: 0,
            inline: 0,
            encoded: 0,
        }
    }

    fn take_inline(&mut self, name: &WirePath, bytes: u64) -> bool {
        let inline = self.inline.saturating_add(bytes);
        let encoded = self
            .encoded
            .saturating_add(PART_OVERHEAD_BYTES + name.as_str().len() as u64)
            .saturating_add(bytes);
        if bytes > self.inline_cap || inline > MAX_INLINE_FILE_TOTAL || !self.take(encoded) {
            return false;
        }
        self.inline = inline;
        true
    }

    fn take_reference(&mut self, name: &WirePath, path: &WirePath) -> bool {
        let encoded = self.encoded.saturating_add(
            PART_OVERHEAD_BYTES + (name.as_str().len() + path.as_str().len()) as u64,
        );
        self.take(encoded)
    }

    fn take(&mut self, encoded: u64) -> bool {
        let fits = self.parts < MAX_PARTS && encoded <= MAX_PARTS_BYTES as u64;
        if fits {
            self.parts += 1;
            self.encoded = encoded;
        }
        fits
    }
}

/// The parts one reply carries, the granted files it only names, by wire path, the
/// manifest listing the granted files it has no part for, and how many files it withheld.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Published {
    pub parts: Vec<RawPart>,
    pub listed: Vec<WirePath>,
    pub manifest: Option<Manifest>,
    pub withheld: usize,
}

/// One task's files and who they go to.
pub(crate) struct Publication<'a> {
    pub task: &'a str,
    /// The requesting destination, the only one the grants let fetch.
    pub destination: &'a str,
    pub area: &'a WorkArea,
    pub limits: &'a PartLimits,
    /// How long the grants last and the rows are kept.
    pub retention: Duration,
    /// How many fetches each grant allows.
    pub grant_uses: u32,
    pub listing_budget: usize,
    /// The largest file this node serves, which a manifest stays within.
    pub max_file_bytes: u64,
    /// Matched outputs the collection left out, which the reply counts as withheld.
    pub skipped: usize,
    pub now: SystemTime,
    pub gate: &'a PublishGate,
}

const GATE_OPEN: u8 = 0;
const GATE_CANCELLED: u8 = 1;
const GATE_COMMITTING: u8 = 2;

/// Lets a caller that stopped waiting call a publish off. The publish checks it under
/// the index lock and writes nothing once it is cancelled; once the publish is
/// committing it can no longer be cancelled, and its rows and grants stand.
#[derive(Debug, Default)]
pub(crate) struct PublishGate(AtomicU8);

impl PublishGate {
    /// False when the publish is already committing, so it will finish.
    pub(crate) fn cancel(&self) -> bool {
        self.0
            .compare_exchange(
                GATE_OPEN,
                GATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == GATE_CANCELLED
    }

    /// False when the gate was cancelled first.
    fn commit(&self) -> bool {
        match self.0.compare_exchange(
            GATE_OPEN,
            GATE_COMMITTING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(held) => held == GATE_COMMITTING,
        }
    }
}

#[derive(Debug, Default)]
struct Evicted {
    rows: Vec<ArtifactRow>,
    /// How many of `rows`, and how many bytes, went for the byte cap rather than their
    /// age, by identity.
    over_cap: BTreeMap<String, (usize, u64)>,
    /// Paths of `rows` no remaining row names, whose files may go with them.
    unnamed: HashSet<String>,
}

impl Evicted {
    fn push_over_cap(&mut self, row: ArtifactRow) {
        let (count, bytes) = self.over_cap.entry(row.identity().to_string()).or_default();
        *count += 1;
        *bytes = bytes.saturating_add(row.bytes);
        self.rows.push(row);
    }
}

/// The rows of one requester identity that went for the byte cap rather than their age.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EarlyEviction {
    /// As the rows' paths spell it, so unchecked.
    pub identity: String,
    pub count: usize,
    pub bytes: u64,
}

/// Told, after an eviction in which rows went for the byte cap, what went per identity.
pub(crate) type EvictionObserver = Box<dyn Fn(&[EarlyEviction]) + Send + Sync>;

impl ArtifactIndexFile {
    /// Drops the rows whose grants lapsed by `now`, then each identity's oldest rows while
    /// its rows add up past `cap` bytes, sparing the rows of task `keep`.
    /// A task's manifest row comes after the rows it lists and lapses with them, so it
    /// never goes while one of them stays.
    fn evict(&mut self, now: u64, cap: u64, keep: Option<&str>) -> Evicted {
        let (expired, mut kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.artifacts)
            .into_iter()
            .partition(|row| row.expires_at <= now);
        let mut evicted = Evicted {
            rows: expired,
            ..Evicted::default()
        };
        let mut listed: HashMap<String, usize> = HashMap::new();
        let mut manifest_bytes: HashMap<String, u64> = HashMap::new();
        for row in &kept {
            if row.in_manifest {
                *listed.entry(row.task.clone()).or_default() += 1;
            }
            if row.manifest {
                let bytes = manifest_bytes.entry(row.task.clone()).or_default();
                *bytes = bytes.saturating_add(row.bytes);
            }
        }
        let mut totals: HashMap<String, u64> = HashMap::new();
        for row in kept
            .iter()
            .filter(|row| !row.manifest || listed.contains_key(&row.task))
        {
            let total = totals.entry(row.identity().to_string()).or_default();
            *total = total.saturating_add(row.bytes);
        }
        let mut capped_tasks: HashSet<String> = HashSet::new();
        // Rows are appended as they are published, so an identity's first rows are its
        // oldest. A manifest row is left to the second pass, so it never goes while a row
        // it lists stays; its bytes leave the total with the last row it lists.
        kept.retain(|row| {
            let total = totals.entry(row.identity().to_string()).or_default();
            let over = !row.manifest && *total > cap && keep != Some(row.task.as_str());
            if over {
                *total -= row.bytes;
                capped_tasks.insert(row.task.clone());
                evicted.push_over_cap(row.clone());
                if row.in_manifest
                    && let Some(count) = listed.get_mut(&row.task)
                {
                    *count -= 1;
                    if *count == 0 {
                        listed.remove(&row.task);
                        let bytes = manifest_bytes.get(&row.task).copied().unwrap_or(0);
                        *total = total.saturating_sub(bytes);
                    }
                }
            }
            !over
        });
        kept.retain(|row| {
            let orphaned = row.manifest && !listed.contains_key(&row.task);
            if orphaned {
                if capped_tasks.contains(&row.task) {
                    evicted.push_over_cap(row.clone());
                } else {
                    evicted.rows.push(row.clone());
                }
            }
            !orphaned
        });
        let named: HashSet<&str> = kept.iter().map(|row| row.path.as_str()).collect();
        evicted.unnamed = evicted
            .rows
            .iter()
            .filter(|row| !named.contains(row.path.as_str()))
            .map(|row| row.path.clone())
            .collect();
        self.artifacts = kept;
        evicted
    }
}

pub(crate) struct ArtifactIndex {
    dir: PathBuf,
    work_root: PathBuf,
    byte_cap: u64,
    observer: Option<EvictionObserver>,
}

impl ArtifactIndex {
    /// The index in `<mesh cache dir>/work`, for the files under `work_root`, the share
    /// root its rows' paths are relative to.
    pub(crate) fn new(cache_dir: &Path, work_root: &Path) -> Self {
        Self {
            dir: mesh_cache_dir(cache_dir).join("work"),
            work_root: work_root.to_path_buf(),
            byte_cap: WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY,
            observer: None,
        }
    }

    pub(crate) fn with_observer(mut self, observer: EvictionObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_byte_cap(mut self, byte_cap: u64) -> Self {
        self.byte_cap = byte_cap;
        self
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join("artifacts.json")
    }

    /// Beside the file rather than on it: the file is replaced by rename, which would
    /// leave a lock on the old one.
    fn lock_path(&self) -> PathBuf {
        self.dir.join("artifacts.lock")
    }

    /// Whether `task` has rows, so publishing it again only rebuilds its parts.
    pub(crate) fn holds(&self, task: &str) -> Result<bool> {
        Ok(self.load()?.artifacts.iter().any(|row| row.task == task))
    }

    /// Where a first publish of `publication` would place `offered`, as `plan` decides.
    pub(crate) fn plan(&self, publication: &Publication<'_>, offered: &[Offered]) -> Result<Plan> {
        plan(publication, offered, &taken(&self.load()?))
    }

    /// The parts for `publication`'s task. The first call places `offered` by `plan`,
    /// writes the manifest when the plan has one, grants it and each file that is not
    /// inline to the requesting destination for `publication.grant_uses` fetches until the
    /// retention ends, and records a row per file; a file that vanished or became a link
    /// is skipped. A call for a task that already has rows grants nothing and rebuilds
    /// the parts from its rows, taking the bytes of a held file from `offered`. Either
    /// way the rows past their retention and the requester's oldest rows past the byte
    /// cap go, other than this task's.
    /// This task's own rows still go once their retention ends, so a reply resent after
    /// that carries none of those files; that is logged as a warning with only a count.
    /// When the index cannot be written, or `publication.gate` is cancelled before the
    /// write, the grants this call made are revoked, the manifest it wrote is removed and
    /// the index is left as it was.
    pub(crate) fn publish(
        &self,
        publication: &Publication<'_>,
        offered: &[Offered],
        grants: &GrantStore,
    ) -> Result<Published> {
        let task = publication.task;
        let gate = publication.gate;
        let mut made = Made::default();
        let committed = self.commit(|doc| {
            if gate.is_cancelled() {
                bail!("The publish was cancelled");
            }
            let mut unrecorded = 0;
            if !doc.artifacts.iter().any(|row| row.task == task) {
                let taken = taken(doc);
                let (rows, withheld) =
                    self.new_rows(publication, offered, &taken, grants, &mut made)?;
                unrecorded = withheld;
                doc.artifacts.extend(rows);
            }
            let evicted = doc.evict(unix_secs(publication.now), self.byte_cap, Some(task));
            let rows: Vec<ArtifactRow> = doc
                .artifacts
                .iter()
                .filter(|row| row.task == task)
                .cloned()
                .collect();
            if !gate.commit() {
                bail!("The publish was cancelled");
            }
            Ok((rows, evicted, unrecorded))
        });
        let (rows, evicted, unrecorded) = match committed {
            Ok(committed) => committed,
            Err(err) => {
                made.take_back(grants, publication.destination);
                return Err(err);
            }
        };
        let lapsed = evicted.rows.iter().filter(|row| row.task == task).count();
        if lapsed > 0 {
            warn!("{lapsed} work artifacts of a reply expired before the reply was resent");
        }
        self.retire(evicted, grants);
        let mut published = self.assemble(&rows, offered, publication.limits)?;
        published.withheld += unrecorded;
        Ok(published)
    }

    /// Drops the rows whose grants lapsed by `now` and each identity's oldest rows past
    /// the byte cap, revoking their grants and removing their files. Returns how many
    /// rows went.
    pub(crate) fn evict_over_cap(&self, grants: &GrantStore, now: SystemTime) -> Result<usize> {
        let evicted = self.commit(|doc| Ok(doc.evict(unix_secs(now), self.byte_cap, None)))?;
        Ok(self.retire(evicted, grants))
    }

    /// The requester identities the rows belong to, as their paths spell them.
    pub(crate) fn identities(&self) -> Result<BTreeSet<String>> {
        Ok(self
            .load()?
            .artifacts
            .iter()
            .map(|row| row.identity().to_string())
            .collect())
    }

    /// Revokes the grants of every requester in `identities`, compared ignoring case,
    /// and drops their rows. A row goes only once its grant is revoked, so a grant that
    /// could not be revoked keeps its row for the next try and the call fails after the
    /// rest are done. Their files stay for the requester's work dir removal to take.
    /// Returns how many rows went; with none to drop the index is not written.
    pub(crate) fn end_grants_of(
        &self,
        identities: &BTreeSet<String>,
        grants: &GrantStore,
    ) -> Result<usize> {
        let owned = |row: &ArtifactRow| {
            identities
                .iter()
                .any(|identity| identity.eq_ignore_ascii_case(row.identity()))
        };
        if !self.load()?.artifacts.iter().any(owned) {
            return Ok(0);
        }
        let (ended, failed, first_failure) = self.commit(|doc| {
            let (mut ended, mut failed, mut first_failure) = (0, 0, None);
            doc.artifacts.retain(|row| {
                if !owned(row) {
                    return true;
                }
                let Some(id) = &row.grant_id else {
                    ended += 1;
                    return false;
                };
                match grants.revoke(id, &row.destination) {
                    Ok(_) => {
                        ended += 1;
                        false
                    }
                    Err(err) => {
                        failed += 1;
                        first_failure.get_or_insert(err);
                        true
                    }
                }
            });
            Ok((ended, failed, first_failure))
        })?;
        debug!(
            "Removed {ended} work artifacts whose requester's work grant ended; {failed} kept for another try"
        );
        match first_failure {
            Some(err) => Err(err.context(format!(
                "{failed} work artifact grants could not be revoked"
            ))),
            None => Ok(ended),
        }
    }

    /// Notes each grant and the manifest on `made` as soon as it is made, so a later
    /// failure can take them back. Returns the rows and the withheld count when there
    /// is no row to record it on; such a task has no rows, so a resend plans it again
    /// and withholds the same outputs.
    fn new_rows(
        &self,
        publication: &Publication<'_>,
        offered: &[Offered],
        taken: &HashSet<String>,
        grants: &GrantStore,
        made: &mut Made,
    ) -> Result<(Vec<ArtifactRow>, usize)> {
        let plan = plan(publication, offered, taken)?;
        let expires_at = unix_secs(publication.now).saturating_add(publication.retention.as_secs());
        let row = |path: &WirePath, bytes: &[u8], grant_id: Option<String>| ArtifactRow {
            task: publication.task.to_string(),
            destination: publication.destination.to_string(),
            path: path.as_str().to_string(),
            bytes: bytes.len() as u64,
            sha256: hex_lower(&Sha256::digest(bytes)),
            grant_id,
            expires_at,
            manifest: false,
            in_manifest: false,
            withheld: 0,
        };
        let mut rows = Vec::new();
        for (offer, placement) in offered.iter().zip(plan.placements) {
            if matches!(placement, Placement::Left | Placement::Withheld) {
                continue;
            }
            let path = publication.area.share_path(&offer.name)?;
            let bytes = match &offer.held {
                Some(held) => held.clone(),
                None => match self.read_published(path.as_str(), offer.bytes) {
                    Some(bytes) => bytes,
                    None => continue,
                },
            };
            let grant_id = if placement == Placement::Inline {
                None
            } else {
                Some(grant(publication, &path, grants, made)?)
            };
            rows.push(ArtifactRow {
                in_manifest: placement == Placement::Manifest,
                ..row(&path, &bytes, grant_id)
            });
        }
        let mut lines = HashSet::new();
        let bytes: String = rows
            .iter()
            .filter(|row| row.in_manifest && lines.insert(row.path.as_str()))
            .map(|row| format!("{}\n", row.path))
            .collect();
        if let Some(manifest) = plan.manifest
            && !bytes.is_empty()
        {
            let bytes = bytes.into_bytes();
            let file = publication
                .area
                .identity_root()
                .join(manifest.name.to_relative_path());
            write_staged(&file, &bytes)
                .with_context(|| format!("Failed to write '{}'", file.display()))?;
            made.manifest = Some(file);
            let grant_id = grant(publication, &manifest.path, grants, made)?;
            rows.push(ArtifactRow {
                manifest: true,
                ..row(&manifest.path, &bytes, Some(grant_id))
            });
        }
        match rows.last_mut() {
            Some(last) => {
                last.withheld = plan.withheld;
                Ok((rows, 0))
            }
            None => Ok((rows, plan.withheld)),
        }
    }

    /// The parts `rows` make, placed as `plan` placed them: an inline row is a part when
    /// its bytes still hash as recorded, a row in the manifest has no part, the manifest
    /// is a part inline when it fits and still hashes as recorded, else by reference
    /// while the reply has room, and any other granted row is a reference part while the
    /// reply has room, else listed.
    fn assemble(
        &self,
        rows: &[ArtifactRow],
        offered: &[Offered],
        limits: &PartLimits,
    ) -> Result<Published> {
        let mut room = PartRoom::new(limits);
        let mut published = Published::default();
        let mut in_manifest = HashSet::new();
        for row in rows {
            let (path, name, sha256) = self.parse_row(row).with_context(|| {
                format!(
                    "Mesh {NOUN} '{}' holds a row it cannot use",
                    self.path().display()
                )
            })?;
            published.withheld += row.withheld;
            match &row.grant_id {
                None => {
                    let bytes = offered
                        .iter()
                        .find(|offer| offer.name == name)
                        .and_then(|offer| offer.held.clone())
                        .or_else(|| self.read_published(&row.path, row.bytes));
                    match bytes {
                        Some(bytes)
                            if Sha256::digest(&bytes).as_slice() == sha256
                                && room.take_inline(&name, row.bytes) =>
                        {
                            published.parts.push(RawPart::File {
                                name: name.as_str().to_string(),
                                size: row.bytes,
                                sha256,
                                bytes: Some(bytes),
                                reference: None,
                            });
                        }
                        _ => debug!("A published work artifact changed since it went out"),
                    }
                }
                Some(_) if row.in_manifest => {
                    in_manifest.insert(path);
                }
                Some(_) if row.manifest => {
                    let bytes = self
                        .read_published(&row.path, row.bytes)
                        .filter(|bytes| Sha256::digest(bytes).as_slice() == sha256)
                        .filter(|_| room.take_inline(&name, row.bytes));
                    if bytes.is_some() || room.take_reference(&name, &path) {
                        let reference = bytes.is_none().then(|| path.as_str().to_string());
                        published.parts.push(RawPart::File {
                            name: name.as_str().to_string(),
                            size: row.bytes,
                            sha256,
                            bytes,
                            reference,
                        });
                    }
                    published.manifest = Some(Manifest {
                        name,
                        path,
                        count: 0,
                    });
                }
                Some(_) if room.take_reference(&name, &path) => {
                    published.parts.push(RawPart::File {
                        name: name.as_str().to_string(),
                        size: row.bytes,
                        sha256,
                        bytes: None,
                        reference: Some(path.as_str().to_string()),
                    });
                }
                Some(_) => published.listed.push(path),
            }
        }
        if let Some(manifest) = &mut published.manifest {
            manifest.count = in_manifest.len();
        }
        Ok(published)
    }

    /// The row's wire path, its name under the session dir, or under the identity's
    /// area for the manifest, and its hash.
    fn parse_row(&self, row: &ArtifactRow) -> Result<(WirePath, WirePath, [u8; 32])> {
        let path = WirePath::parse(&row.path)?;
        let rest: Vec<&str> = path
            .segments()
            .skip(if row.manifest { 1 } else { 2 })
            .collect();
        let name = WirePath::parse(&rest.join("/"))?;
        let sha256 = decode_hex(&row.sha256)
            .and_then(|bytes| bytes.try_into().ok())
            .context("its sha256 is not 32 bytes of hex")?;
        Ok((path, name, sha256))
    }

    /// Revokes the grants of `evicted`, removes the files no remaining row names and tells
    /// the observer what went for the byte cap. Returns how many rows went.
    fn retire(&self, evicted: Evicted, grants: &GrantStore) -> usize {
        for row in &evicted.rows {
            if let Some(id) = &row.grant_id {
                revoke_logged(grants, id, &row.destination);
            }
            if evicted.unnamed.contains(&row.path) {
                self.remove_published(row);
            }
        }
        let early: Vec<EarlyEviction> = evicted
            .over_cap
            .into_iter()
            .map(|(identity, (count, bytes))| EarlyEviction {
                identity,
                count,
                bytes,
            })
            .collect();
        let over_cap: usize = early.iter().map(|early| early.count).sum();
        let expired = evicted.rows.len() - over_cap;
        if expired > 0 {
            debug!("Removed {expired} work artifacts whose retention ended");
        }
        if over_cap > 0 {
            warn!(
                "Removed {} work artifacts early to keep a requester within {} bytes of artifacts",
                over_cap, self.byte_cap
            );
            if let Some(observer) = &self.observer {
                observer(&early);
            }
        }
        evicted.rows.len()
    }

    /// Removes `row`'s file only while it holds the bytes that were published, so a file
    /// a later run wrote under the same name stays.
    fn remove_published(&self, row: &ArtifactRow) {
        let Some(bytes) = self.read_published(&row.path, row.bytes) else {
            return;
        };
        if hex_lower(&Sha256::digest(&bytes)) != row.sha256 {
            return;
        }
        let Ok(path) = WirePath::parse(&row.path) else {
            return;
        };
        if let Err(err) = fs::remove_file(self.work_root.join(path.to_relative_path())) {
            debug!(
                "A work artifact was not removed: {}",
                redact_hashes(&err.kind().to_string())
            );
        }
    }

    /// The file at wire path `path` under the work root, when no component of it is a
    /// link and it holds at most `cap` bytes.
    fn read_published(&self, path: &str, cap: u64) -> Option<Vec<u8>> {
        let path = confine_in(&self.work_root, path).ok()?;
        match read_capped_nofollow(&self.work_root.join(path.to_relative_path()), cap) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                debug!(
                    "A work artifact was not read: {}",
                    redact_hashes(&err.to_string())
                );
                None
            }
        }
    }

    /// Re-reads the file under the lock, applies `change` and writes the result. Nothing
    /// is written when the file cannot be read or `change` fails.
    fn commit<R>(&self, change: impl FnOnce(&mut ArtifactIndexFile) -> Result<R>) -> Result<R> {
        create_private_dir_all(&self.dir)
            .with_context(|| format!("Failed to create '{}'", self.dir.display()))?;
        let _lock = ExclusiveLock::acquire(&self.lock_path(), NOUN, EXCLUSIVE_LOCK_WAIT)?;
        let mut doc = self.load()?;
        let changed = change(&mut doc)?;
        ARTIFACTS_DOC.save(&self.path(), &doc)?;
        Ok(changed)
    }

    /// Readers take no lock: the file is replaced by rename, so a read sees one whole
    /// version.
    fn load(&self) -> Result<ArtifactIndexFile> {
        Ok(ARTIFACTS_DOC
            .load_fail_closed(&self.path())?
            .unwrap_or_default())
    }
}

/// The wire paths `doc` has rows for.
fn taken(doc: &ArtifactIndexFile) -> HashSet<String> {
    doc.artifacts.iter().map(|row| row.path.clone()).collect()
}

/// The same task and path always name the same grant, so granting again replaces it
/// rather than adding one.
fn grant_id(task: &str, path: &WirePath) -> String {
    let digest = Sha256::new()
        .chain_update(task)
        .chain_update([0])
        .chain_update(path.as_str())
        .finalize();
    format!("work-artifact-{}", &hex_lower(&digest)[..32])
}

/// Grants wire path `path` to `publication`'s destination and notes the grant on `made`.
fn grant(
    publication: &Publication<'_>,
    path: &WirePath,
    grants: &GrantStore,
    made: &mut Made,
) -> Result<String> {
    let id = grant_id(publication.task, path);
    grants.grant(
        &id,
        publication.destination,
        &[path.as_str().to_string()],
        Some(publication.retention),
        publication.grant_uses,
        publication.now,
    )?;
    made.grants.push(id.clone());
    Ok(id)
}

/// What a first publish has granted and written so far.
#[derive(Default)]
struct Made {
    grants: Vec<String>,
    manifest: Option<PathBuf>,
}

impl Made {
    fn take_back(&self, grants: &GrantStore, destination: &str) {
        for id in &self.grants {
            revoke_logged(grants, id, destination);
        }
        if let Some(manifest) = &self.manifest
            && let Err(err) = fs::remove_file(manifest)
        {
            debug!(
                "A work artifact manifest was not removed: {}",
                redact_hashes(&err.kind().to_string())
            );
        }
    }
}

fn revoke_logged(grants: &GrantStore, id: &str, destination: &str) {
    if let Err(err) = grants.revoke(id, destination) {
        warn!(
            "A work artifact's grant could not be revoked: {}",
            redact_hashes(&format!("{err:#}"))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{
        DEFAULT_INLINE_MAX_BYTES, MAX_FETCH_FILE_BYTES, WorkerConfig,
    };
    use crate::mesh::rfc3339_utc;
    use crate::mesh::test_support::work::{served_on_grant, work_root_share_set};
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::isolation::WorkSessionKey;
    use std::sync::{Arc, Mutex};

    const NOW: u64 = 1_700_000_000;
    const RETENTION: Duration = Duration::from_secs(7 * 86_400);
    const GRANT_USES: u32 = 3;
    const LISTING_BUDGET: usize = 4_000;
    /// An inline cap no test file fits under, so every file goes by reference.
    const NO_INLINE: PartLimits = PartLimits {
        inline_max_bytes: 1,
    };

    struct Fixture {
        tmp: TempDir,
        identity: String,
        destination: String,
        area: WorkArea,
        index: ArtifactIndex,
        grants: GrantStore,
        limits: PartLimits,
        max_file_bytes: u64,
        skipped: usize,
        gate: PublishGate,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
            let identity_hash = parse_hash(&identity).unwrap();
            let session = WorkSessionKey::new(
                &identity_hash,
                &parse_hash(&destination).unwrap(),
                "thread-one",
            );
            let cache_dir = tmp.path.join("cache");
            let work_root = WorkerConfig::default().work_root_in(&cache_dir);
            let area = WorkArea::new(&work_root, &identity_hash, &session);
            fs::create_dir_all(area.session_dir()).unwrap();
            Self {
                index: ArtifactIndex::new(&cache_dir, &work_root),
                grants: GrantStore::new(&cache_dir, "inst"),
                limits: PartLimits::default(),
                max_file_bytes: MAX_FETCH_FILE_BYTES,
                skipped: 0,
                gate: PublishGate::default(),
                tmp,
                identity,
                destination,
                area,
            }
        }

        fn work_root(&self) -> PathBuf {
            WorkerConfig::default().work_root_in(&self.tmp.path.join("cache"))
        }

        fn session_file(&self, relative: &str) -> PathBuf {
            self.area.session_dir().join(relative)
        }

        fn write(&self, relative: &str, bytes: &[u8]) {
            let path = self.session_file(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn collected(&self) -> Vec<Offered> {
            self.area
                .collect_outputs(["**"], MAX_FETCH_FILE_BYTES)
                .unwrap()
                .artifacts
                .iter()
                .map(Offered::file)
                .collect()
        }

        fn offer(&self, names: &[&str]) -> Vec<Offered> {
            names
                .iter()
                .map(|name| Offered {
                    name: WirePath::parse(name).unwrap(),
                    bytes: fs::metadata(self.session_file(name)).unwrap().len(),
                    held: None,
                })
                .collect()
        }

        fn publication<'a>(&'a self, task: &'a str) -> Publication<'a> {
            Publication {
                task,
                destination: &self.destination,
                area: &self.area,
                limits: &self.limits,
                retention: RETENTION,
                grant_uses: GRANT_USES,
                listing_budget: LISTING_BUDGET,
                max_file_bytes: self.max_file_bytes,
                skipped: self.skipped,
                now: t_epoch(NOW),
                gate: &self.gate,
            }
        }

        fn publish(&self, task: &str, offered: &[Offered]) -> Result<Published> {
            self.index
                .publish(&self.publication(task), offered, &self.grants)
        }

        fn rows(&self) -> Vec<ArtifactRow> {
            ARTIFACTS_DOC
                .load_fail_closed(&self.index.path())
                .unwrap()
                .unwrap_or_default()
                .artifacts
        }

        fn grant_ids(&self) -> Vec<String> {
            self.grants
                .list()
                .unwrap()
                .into_iter()
                .map(|record| record.id)
                .collect()
        }

        fn share_path(&self, relative: &str) -> String {
            self.area
                .share_path(&WirePath::parse(relative).unwrap())
                .unwrap()
                .as_str()
                .to_string()
        }

        fn identity_file(&self, name: &str) -> PathBuf {
            self.area.identity_root().join(name)
        }

        fn identity_path(&self, name: &str) -> String {
            format!("{}/{name}", self.identity)
        }
    }

    fn names(published: &Published) -> Vec<&str> {
        published
            .parts
            .iter()
            .map(|part| match part {
                RawPart::File { name, .. } => name.as_str(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn reference(part: &RawPart) -> &str {
        match part {
            RawPart::File {
                reference: Some(reference),
                ..
            } => reference,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn small_files_go_inline_and_the_rest_by_granted_reference_the_same_every_time() {
        let fx = Fixture::new("artifacts-round-trip");
        let big = vec![b'x'; DEFAULT_INLINE_MAX_BYTES as usize + 1];
        fx.write("out/big.bin", &big);
        fx.write("out/small.txt", b"hello");

        let first = fx.publish("t1", &fx.collected()).unwrap();
        let granted = fx.grants.list().unwrap();
        fx.write("out/later.txt", b"written after the first publish");
        let again = fx.publish("t1", &fx.collected()).unwrap();

        assert_eq!(
            first.parts,
            [
                RawPart::File {
                    name: "out/big.bin".to_string(),
                    size: big.len() as u64,
                    sha256: Sha256::digest(&big).into(),
                    bytes: None,
                    reference: Some(fx.share_path("out/big.bin")),
                },
                RawPart::File {
                    name: "out/small.txt".to_string(),
                    size: 5,
                    sha256: Sha256::digest(b"hello").into(),
                    bytes: Some(b"hello".to_vec()),
                    reference: None,
                },
            ]
        );
        assert!(first.listed.is_empty());
        assert_eq!(again, first);
        assert_eq!(fx.grants.list().unwrap(), granted);
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].peer, fx.destination);
        assert_eq!(granted[0].paths[0].path, fx.share_path("out/big.bin"));
        assert_eq!(granted[0].paths[0].uses, 3);
        assert_eq!(granted[0].expires, rfc3339_utc(t_epoch(NOW) + RETENTION));
        let rows = fx.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].grant_id.as_deref(), Some(granted[0].id.as_str()));
        assert_eq!(rows[0].expires_at, NOW + RETENTION.as_secs());
        assert_eq!(rows[1].grant_id, None);
    }

    #[test]
    fn the_grant_lets_only_the_requesting_destination_fetch() {
        let mut fx = Fixture::new("artifacts-requester-only");
        fx.limits = NO_INLINE;
        fx.write("out/result.txt", b"result");
        let published = fx.publish("t1", &fx.collected()).unwrap();
        let path = reference(&published.parts[0]);
        let set = work_root_share_set(&fx.tmp.path.join("config"), &fx.tmp.path.join("cache"));
        let now = t_epoch(NOW + 60);

        let other_destination = fake_hash(0x3c);
        assert!(!served_on_grant(
            &set,
            &fx.grants,
            &fx.identity,
            &other_destination,
            path,
            now
        ));
        let other_identity = fake_hash(0x4d);
        assert!(!served_on_grant(
            &set,
            &fx.grants,
            &other_identity,
            &fx.destination,
            path,
            now
        ));
        assert!(served_on_grant(
            &set,
            &fx.grants,
            &fx.identity,
            &fx.destination,
            path,
            now
        ));
    }

    #[test]
    fn files_under_reserved_dirs_are_never_published() {
        let fx = Fixture::new("artifacts-reserved");
        fx.write("kept.txt", b"kept");
        fx.write(".coyote-work/t/outcome.json", b"{}");
        fx.write("inputs/t/in.txt", b"input");
        let mut offered = fx.collected();
        offered.extend(fx.offer(&["inputs/t/in.txt", ".coyote-work/t/outcome.json"]));
        offered.push(Offered::held(
            WirePath::parse("inputs/held.txt").unwrap(),
            b"held".to_vec(),
        ));

        let published = fx.publish("t1", &offered).unwrap();

        assert_eq!(names(&published), ["kept.txt"]);
        assert_eq!(fx.rows().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_output_is_not_published() {
        use std::os::unix::fs::symlink;

        let mut fx = Fixture::new("artifacts-symlink");
        fx.limits = NO_INLINE;
        let outside = fx.tmp.path.join("outside.txt");
        fs::write(&outside, b"secret").unwrap();
        symlink(&outside, fx.session_file("leak.txt")).unwrap();
        fx.write("swapped.txt", b"real");
        let offered = fx.collected();
        assert_eq!(offered.len(), 1, "{offered:?}");
        fs::remove_file(fx.session_file("swapped.txt")).unwrap();
        symlink(&outside, fx.session_file("swapped.txt")).unwrap();

        let published = fx.publish("t1", &offered).unwrap();

        assert_eq!(published, Published::default());
        assert!(fx.rows().is_empty());
        assert!(fx.grant_ids().is_empty());
    }

    #[test]
    fn files_past_the_last_part_are_granted_and_listed() {
        let fx = Fixture::new("artifacts-listed");
        let files: Vec<String> = (0..MAX_PARTS + 2).map(|n| format!("f{n:02}.txt")).collect();
        for name in &files {
            fx.write(name, b"x");
        }

        let published = fx.publish("t1", &fx.collected()).unwrap();

        assert_eq!(published.parts.len(), MAX_PARTS);
        let listed: Vec<&str> = published.listed.iter().map(WirePath::as_str).collect();
        assert_eq!(
            listed,
            [
                fx.share_path(&files[MAX_PARTS]),
                fx.share_path(&files[MAX_PARTS + 1])
            ]
        );
        assert_eq!(fx.grant_ids().len(), 2);
        assert_eq!(fx.publish("t1", &fx.collected()).unwrap(), published);
        assert_eq!(
            listing(&published.listed),
            format!("{LISTED_LEAD} {}, {}", listed[0], listed[1])
        );
    }

    /// The lines of manifest `name`, once its format is checked: UTF-8 with no byte order
    /// mark, every line LF-ended, no CR, no empty line and no path twice.
    fn manifest_lines(fx: &Fixture, name: &str) -> Vec<String> {
        let text = fs::read_to_string(fx.identity_file(name)).unwrap();
        assert!(text.ends_with('\n'), "{text:?}");
        assert!(
            !text.contains('\r') && !text.starts_with('\u{feff}'),
            "{text:?}"
        );
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        assert!(lines.iter().all(|line| !line.is_empty()), "{text:?}");
        assert_eq!(lines.iter().collect::<HashSet<_>>().len(), lines.len());
        lines
    }

    /// More files than one reply can name in its content.
    fn many_files(fx: &Fixture) -> Vec<Offered> {
        for n in 0..80 {
            fx.write(&format!("out/f{n:03}.txt"), b"xx");
        }
        fx.collected()
    }

    fn wire_paths(fx: &Fixture, offered: &[Offered]) -> Vec<String> {
        offered
            .iter()
            .map(|offer| fx.share_path(offer.name.as_str()))
            .collect()
    }

    #[test]
    fn past_the_content_listing_every_file_without_a_part_goes_in_a_granted_manifest() {
        let mut fx = Fixture::new("artifacts-manifest");
        fx.limits = NO_INLINE;
        let offered = many_files(&fx);

        let published = fx.publish("t1", &offered).unwrap();

        let manifest = published.manifest.clone().unwrap();
        assert_eq!(manifest.path.as_str(), fx.identity_path("artifacts-t1.txt"));
        assert!(published.listed.is_empty());
        let every = wire_paths(&fx, &offered);
        let lines = manifest_lines(&fx, "artifacts-t1.txt");
        assert_eq!(lines, every[MAX_PARTS - 1..]);
        assert_eq!(manifest.count, lines.len());
        assert_eq!(published.parts.len(), MAX_PARTS);
        let references: Vec<&str> = published.parts.iter().map(reference).collect();
        assert_eq!(references[..MAX_PARTS - 1], every[..MAX_PARTS - 1]);
        assert_eq!(references[MAX_PARTS - 1], manifest.path.as_str());
        assert_eq!(names(&published)[MAX_PARTS - 1], "artifacts-t1.txt");
        assert_eq!(
            content_tail(&published.listed, Some(&manifest), published.withheld),
            format!(
                "{} more files are listed by path in {}.",
                lines.len(),
                manifest.path.as_str()
            )
        );
        assert_eq!(fx.grant_ids().len(), every.len() + 1);
        assert_eq!(fx.publish("t1", &fx.collected()).unwrap(), published);

        let set = work_root_share_set(&fx.tmp.path.join("config"), &fx.tmp.path.join("cache"));
        for path in lines
            .iter()
            .map(String::as_str)
            .chain([manifest.path.as_str()])
        {
            assert!(
                served_on_grant(
                    &set,
                    &fx.grants,
                    &fx.identity,
                    &fx.destination,
                    path,
                    t_epoch(NOW + 60)
                ),
                "{path}"
            );
        }
        assert!(!served_on_grant(
            &set,
            &fx.grants,
            &fake_hash(0x4d),
            &fx.destination,
            manifest.path.as_str(),
            t_epoch(NOW + 60)
        ));
    }

    #[test]
    fn a_manifest_that_fits_inline_goes_inline_in_the_slot_of_the_last_file_part() {
        let fx = Fixture::new("artifacts-manifest-inline");
        let offered = many_files(&fx);

        let published = fx.publish("t1", &offered).unwrap();

        let every = wire_paths(&fx, &offered);
        let lines = manifest_lines(&fx, "artifacts-t1.txt");
        assert_eq!(lines, every[MAX_PARTS - 1..]);
        let first: Vec<&str> = offered[..MAX_PARTS - 1]
            .iter()
            .map(|offer| offer.name.as_str())
            .collect();
        assert_eq!(names(&published)[..MAX_PARTS - 1], first);
        let bytes = fs::read(fx.identity_file("artifacts-t1.txt")).unwrap();
        assert_eq!(
            published.parts.last(),
            Some(&RawPart::File {
                name: "artifacts-t1.txt".to_string(),
                size: bytes.len() as u64,
                sha256: Sha256::digest(&bytes).into(),
                bytes: Some(bytes.clone()),
                reference: None,
            })
        );
        assert_eq!(fx.grant_ids().len(), lines.len() + 1);
        assert_eq!(fx.publish("t1", &fx.collected()).unwrap(), published);
    }

    #[test]
    fn a_taken_manifest_name_gets_the_least_free_number_and_is_left_alone() {
        let mut fx = Fixture::new("artifacts-manifest-taken");
        fx.limits = NO_INLINE;
        fs::write(fx.identity_file("artifacts-t1.txt"), b"one").unwrap();
        fs::write(fx.identity_file("artifacts-t1-1.txt"), b"two").unwrap();
        let offered = many_files(&fx);

        let published = fx.publish("t1", &offered).unwrap();

        assert_eq!(
            published.manifest.unwrap().path.as_str(),
            fx.identity_path("artifacts-t1-2.txt")
        );
        assert_eq!(
            fs::read(fx.identity_file("artifacts-t1.txt")).unwrap(),
            b"one"
        );
        assert_eq!(
            fs::read(fx.identity_file("artifacts-t1-1.txt")).unwrap(),
            b"two"
        );
        assert_eq!(
            manifest_lines(&fx, "artifacts-t1-2.txt"),
            wire_paths(&fx, &offered)[MAX_PARTS - 1..]
        );
    }

    #[test]
    fn a_colon_in_the_task_id_is_spelled_underscore_and_a_name_a_row_holds_is_skipped() {
        let mut fx = Fixture::new("artifacts-manifest-row-taken");
        fx.limits = NO_INLINE;
        let offered = many_files(&fx);
        let first = fx.publish("t_1", &offered).unwrap();
        assert_eq!(
            first.manifest.unwrap().path.as_str(),
            fx.identity_path("artifacts-t_1.txt")
        );
        fs::remove_file(fx.identity_file("artifacts-t_1.txt")).unwrap();

        let second = fx.publish("t:1", &offered).unwrap();

        assert_eq!(
            second.manifest.unwrap().path.as_str(),
            fx.identity_path("artifacts-t_1-1.txt")
        );
        assert!(!fx.identity_file("artifacts-t_1.txt").exists());
    }

    #[test]
    fn manifest_lines_past_the_serving_limit_are_withheld_ungranted_and_counted() {
        let mut fx = Fixture::new("artifacts-manifest-limit");
        fx.limits = NO_INLINE;
        let offered = many_files(&fx);
        let every = wire_paths(&fx, &offered);
        let line = every[0].len() as u64 + 1;
        fx.max_file_bytes = 10 * line + line / 2;

        let published = fx.publish("t1", &offered).unwrap();

        let lines = manifest_lines(&fx, "artifacts-t1.txt");
        assert_eq!(lines, every[MAX_PARTS - 1..MAX_PARTS + 9]);
        assert!(
            fs::metadata(fx.identity_file("artifacts-t1.txt"))
                .unwrap()
                .len()
                <= fx.max_file_bytes
        );
        assert_eq!(published.withheld, every.len() - (MAX_PARTS - 1) - 10);
        assert_eq!(fx.grant_ids().len(), MAX_PARTS - 1 + 10 + 1);
        let tail = content_tail(
            &published.listed,
            published.manifest.as_ref(),
            published.withheld,
        );
        assert!(
            tail.ends_with(&format!(
                "in {}. {} outputs were withheld.",
                fx.identity_path("artifacts-t1.txt"),
                published.withheld
            )),
            "{tail}"
        );
        assert_eq!(fx.publish("t1", &fx.collected()).unwrap(), published);
    }

    #[test]
    fn outputs_a_builtin_deny_names_are_withheld_and_counted_in_any_case() {
        let mut fx = Fixture::new("artifacts-deny");
        fx.limits = NO_INLINE;
        let names_written = [
            "out/ok.txt",
            "out/.env",
            "out/SERVER.PEM",
            "out/id_ed25519",
            "out/server.key",
            "out/.git/config",
        ];
        for name in names_written {
            fx.write(name, b"secret");
        }
        let offered = fx.offer(&names_written);

        let published = fx.publish("t1", &offered).unwrap();

        assert_eq!(names(&published), ["out/ok.txt"]);
        assert!(published.listed.is_empty());
        assert_eq!(published.withheld, 5);
        assert_eq!(fx.rows().len(), 1);
        assert_eq!(fx.rows()[0].withheld, 5);
        assert_eq!(fx.grant_ids().len(), 1);
        assert_eq!(
            content_tail(&published.listed, None, published.withheld),
            "5 outputs were withheld."
        );
        assert!(!fx.identity_file("artifacts-t1.txt").exists());
        assert_eq!(fx.publish("t1", &offered).unwrap(), published);
    }

    #[test]
    fn a_denied_output_among_files_that_force_the_manifest_is_withheld_and_counted() {
        let mut fx = Fixture::new("artifacts-deny-manifest");
        fx.limits = NO_INLINE;
        fx.write("out/server.key", b"secret");
        fx.write("out/.git/config", b"secret");
        let offered = many_files(&fx);
        let denied = [
            fx.share_path("out/server.key"),
            fx.share_path("out/.git/config"),
        ];

        let published = fx.publish("t1", &offered).unwrap();

        let lines = manifest_lines(&fx, "artifacts-t1.txt");
        assert_eq!(lines.len(), offered.len() - 2 - (MAX_PARTS - 1));
        assert!(lines.iter().all(|line| !denied.contains(line)), "{lines:?}");
        assert!(
            names(&published)
                .iter()
                .all(|name| !name.ends_with("server.key") && !name.ends_with("config")),
            "{:?}",
            names(&published)
        );
        assert_eq!(published.withheld, 2);
        let tail = content_tail(
            &published.listed,
            published.manifest.as_ref(),
            published.withheld,
        );
        assert!(
            tail.ends_with(&format!(
                "in {}. 2 outputs were withheld.",
                fx.identity_path("artifacts-t1.txt")
            )),
            "{tail}"
        );
    }

    #[test]
    fn outputs_the_collection_skipped_are_counted_withheld_and_kept_for_a_resend() {
        let mut fx = Fixture::new("artifacts-skipped");
        fx.limits = NO_INLINE;
        fx.skipped = 2;
        fx.write("out/ok.txt", b"12345678");
        let offered = fx.offer(&["out/ok.txt"]);

        let published = fx.publish("t1", &offered).unwrap();

        assert_eq!(names(&published), ["out/ok.txt"]);
        assert_eq!(published.withheld, 2);
        assert_eq!(fx.rows()[0].withheld, 2);
        fx.skipped = 0;
        assert_eq!(fx.publish("t1", &offered).unwrap(), published);
    }

    #[test]
    fn files_past_the_per_task_cap_are_withheld() {
        let mut fx = Fixture::new("artifacts-task-cap");
        fx.limits = NO_INLINE;
        let offered: Vec<Offered> = (0..=WORK_ARTIFACT_MAX_PER_TASK)
            .map(|n| Offered {
                name: WirePath::parse(&format!("out/f{n:04}.txt")).unwrap(),
                bytes: 2,
                held: None,
            })
            .collect();

        let plan = plan(&fx.publication("t1"), &offered, &HashSet::new()).unwrap();

        assert_eq!(plan.withheld, 1);
        assert_eq!(plan.placements.last(), Some(&Placement::Withheld));
        let manifest = plan.manifest.unwrap();
        assert_eq!(manifest.count + MAX_PARTS - 1, WORK_ARTIFACT_MAX_PER_TASK);
    }

    #[test]
    fn a_manifest_row_stays_while_a_row_it_lists_does_and_goes_with_the_last() {
        let mut fx = Fixture::new("artifacts-manifest-evict");
        fx.limits = NO_INLINE;
        let offered = many_files(&fx);
        fx.publish("t1", &offered).unwrap();
        let manifest = fx.rows().into_iter().find(|row| row.manifest).unwrap();
        let files: u64 = 2 * offered.len() as u64;
        let cache = fx.tmp.path.join("cache");
        fx.write("late.txt", b"12345678");
        fx.index = ArtifactIndex::new(&cache, &fx.work_root())
            .with_byte_cap(manifest.bytes + files / 2 + 8);

        fx.publish("t2", &fx.offer(&["late.txt"])).unwrap();

        let rows = fx.rows();
        let listed = rows.iter().filter(|row| row.in_manifest).count();
        assert!(
            listed > 0 && listed < offered.len() - (MAX_PARTS - 1),
            "{listed}"
        );
        assert!(rows.iter().any(|row| row.manifest));
        assert!(fx.identity_file("artifacts-t1.txt").exists());

        fx.index = ArtifactIndex::new(&cache, &fx.work_root()).with_byte_cap(manifest.bytes - 1);
        fx.index.evict_over_cap(&fx.grants, t_epoch(NOW)).unwrap();

        let rows = fx.rows();
        assert!(
            !rows.is_empty() && rows.iter().all(|row| row.task == "t2"),
            "{rows:?}"
        );
        assert!(fx.session_file("late.txt").exists());
        assert!(!fx.identity_file("artifacts-t1.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_manifest_written_for_an_index_that_cannot_be_written_is_removed() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new("artifacts-manifest-save-fails");
        fx.limits = NO_INLINE;
        fx.publish("t0", &[]).unwrap();
        let offered = many_files(&fx);
        let dir = fx.index.path().parent().unwrap().to_path_buf();
        let writable = fs::metadata(&dir).unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();

        let published = fx.publish("t1", &offered);

        fs::set_permissions(&dir, writable).unwrap();
        assert!(published.is_err());
        assert!(fx.grant_ids().is_empty());
        assert!(!fx.identity_file("artifacts-t1.txt").exists());
    }

    type Recorded = Arc<Mutex<Vec<Vec<EarlyEviction>>>>;

    fn recording(fx: &mut Fixture) -> Recorded {
        let recorded = Recorded::default();
        let sink = Arc::clone(&recorded);
        fx.index = ArtifactIndex::new(&fx.tmp.path.join("cache"), &fx.work_root())
            .with_byte_cap(10)
            .with_observer(Box::new(move |evictions: &[EarlyEviction]| {
                sink.lock().unwrap().push(evictions.to_vec());
            }));
        recorded
    }

    #[test]
    fn an_early_eviction_tells_the_observer_once_with_the_count_and_bytes_per_identity() {
        let mut fx = capped("artifacts-cap-observed");
        let recorded = recording(&mut fx);
        for name in ["a.txt", "b.txt", "c.txt"] {
            fx.write(name, b"123456");
        }
        fx.publish("t1", &fx.offer(&["a.txt", "b.txt", "c.txt"]))
            .unwrap();
        assert!(recorded.lock().unwrap().is_empty());

        fx.index.evict_over_cap(&fx.grants, t_epoch(NOW)).unwrap();

        let early = EarlyEviction {
            identity: fx.identity.clone(),
            count: 2,
            bytes: 12,
        };
        assert_eq!(*recorded.lock().unwrap(), [vec![early]]);

        fx.write("d.txt", b"123456");
        fx.publish("t2", &fx.offer(&["d.txt"])).unwrap();
        let early = EarlyEviction {
            identity: fx.identity.clone(),
            count: 1,
            bytes: 6,
        };
        assert_eq!(recorded.lock().unwrap().last(), Some(&vec![early]));
    }

    #[test]
    fn rows_that_only_lapsed_tell_the_observer_nothing() {
        let mut fx = capped("artifacts-lapsed-unobserved");
        let recorded = recording(&mut fx);
        fx.write("a.txt", b"123");
        fx.publish("t1", &fx.offer(&["a.txt"])).unwrap();

        let lapse = NOW + RETENTION.as_secs();
        assert_eq!(
            fx.index.evict_over_cap(&fx.grants, t_epoch(lapse)).unwrap(),
            1
        );

        assert!(recorded.lock().unwrap().is_empty());
    }

    #[test]
    fn over_the_byte_cap_the_oldest_rows_go_with_their_grants_and_files() {
        let mut fx = Fixture::new("artifacts-cap");
        fx.limits = NO_INLINE;
        fx.index =
            ArtifactIndex::new(&fx.tmp.path.join("cache"), &fx.work_root()).with_byte_cap(10);
        fx.write("first.txt", b"12345678");
        fx.write("second.txt", b"abcdefgh");
        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        let second = fx.publish("t2", &fx.offer(&["second.txt"])).unwrap();

        let rows = fx.rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].task, "t2");
        assert_eq!(fx.grant_ids(), [rows[0].grant_id.clone().unwrap()]);
        assert!(!fx.session_file("first.txt").exists());
        assert!(fx.session_file("second.txt").exists());
        assert_eq!(names(&second), ["second.txt"]);
    }

    fn capped(tag: &str) -> Fixture {
        let mut fx = Fixture::new(tag);
        fx.limits = NO_INLINE;
        fx.index =
            ArtifactIndex::new(&fx.tmp.path.join("cache"), &fx.work_root()).with_byte_cap(10);
        fx
    }

    #[test]
    fn a_task_alone_over_the_byte_cap_keeps_its_rows_until_the_next_sweep() {
        let fx = capped("artifacts-cap-own-sweep");
        fx.write("big.txt", b"123456789012");

        let published = fx.publish("t1", &fx.offer(&["big.txt"])).unwrap();

        assert_eq!(names(&published), ["big.txt"]);
        assert_eq!(fx.rows().len(), 1);
        assert_eq!(fx.grant_ids().len(), 1);
        assert_eq!(
            fx.index.evict_over_cap(&fx.grants, t_epoch(NOW)).unwrap(),
            1
        );
        assert!(fx.rows().is_empty());
        assert!(fx.grant_ids().is_empty());
        assert!(!fx.session_file("big.txt").exists());
    }

    #[test]
    fn a_task_alone_over_the_byte_cap_goes_when_another_task_is_published() {
        let fx = capped("artifacts-cap-own-next");
        fx.write("big.txt", b"123456789012");
        fx.write("small.txt", b"ab");
        fx.publish("t1", &fx.offer(&["big.txt"])).unwrap();

        fx.publish("t2", &fx.offer(&["small.txt"])).unwrap();

        let rows = fx.rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].task, "t2");
        assert_eq!(fx.grant_ids(), [rows[0].grant_id.clone().unwrap()]);
        assert!(!fx.session_file("big.txt").exists());
    }

    #[test]
    fn one_requester_over_the_byte_cap_leaves_another_requesters_rows() {
        let fx = capped("artifacts-cap-per-identity");
        let other = parse_hash(&fake_hash(0x5e)).unwrap();
        let session =
            WorkSessionKey::new(&other, &parse_hash(&fx.destination).unwrap(), "thread-one");
        let other_area = WorkArea::new(&fx.work_root(), &other, &session);
        fs::create_dir_all(other_area.session_dir()).unwrap();
        fs::write(other_area.session_dir().join("theirs.txt"), b"12345678").unwrap();
        let other_offer = [Offered {
            name: WirePath::parse("theirs.txt").unwrap(),
            bytes: 8,
            held: None,
        }];
        let other_publication = Publication {
            area: &other_area,
            ..fx.publication("theirs")
        };
        fx.index
            .publish(&other_publication, &other_offer, &fx.grants)
            .unwrap();
        fx.write("first.txt", b"12345678");
        fx.write("second.txt", b"abcdefgh");

        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        fx.publish("t2", &fx.offer(&["second.txt"])).unwrap();
        fx.index.evict_over_cap(&fx.grants, t_epoch(NOW)).unwrap();

        let tasks: Vec<String> = fx.rows().into_iter().map(|row| row.task).collect();
        assert_eq!(tasks, ["theirs", "t2"]);
        assert_eq!(fx.grant_ids().len(), 2);
        assert!(other_area.session_dir().join("theirs.txt").exists());
        assert!(!fx.session_file("first.txt").exists());
    }

    #[test]
    fn ending_a_requesters_grants_leaves_another_requesters_rows() {
        let mut fx = Fixture::new("artifacts-end-grants");
        fx.limits = NO_INLINE;
        let other = parse_hash(&fake_hash(0x5e)).unwrap();
        let session =
            WorkSessionKey::new(&other, &parse_hash(&fx.destination).unwrap(), "thread-one");
        let other_area = WorkArea::new(&fx.work_root(), &other, &session);
        fs::create_dir_all(other_area.session_dir()).unwrap();
        fs::write(other_area.session_dir().join("theirs.txt"), b"theirs").unwrap();
        let other_offer = [Offered {
            name: WirePath::parse("theirs.txt").unwrap(),
            bytes: 6,
            held: None,
        }];
        let other_publication = Publication {
            area: &other_area,
            ..fx.publication("theirs")
        };
        fx.index
            .publish(&other_publication, &other_offer, &fx.grants)
            .unwrap();
        fx.write("first.txt", b"first");
        fx.write("second.txt", b"second");
        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        fx.publish("t2", &fx.offer(&["second.txt"])).unwrap();
        assert_eq!(fx.grant_ids().len(), 3);
        let ended = BTreeSet::from([fx.identity.to_ascii_uppercase()]);

        assert_eq!(fx.index.end_grants_of(&ended, &fx.grants).unwrap(), 2);

        let rows = fx.rows();
        let tasks: Vec<&str> = rows.iter().map(|row| row.task.as_str()).collect();
        assert_eq!(tasks, ["theirs"]);
        assert_eq!(fx.grant_ids(), [rows[0].grant_id.clone().unwrap()]);
        assert!(fx.session_file("first.txt").exists());
        assert!(fx.session_file("second.txt").exists());
        assert_eq!(
            fx.index.identities().unwrap(),
            BTreeSet::from([other.to_hex_string()])
        );

        fs::remove_file(fx.index.lock_path()).unwrap();
        assert_eq!(fx.index.end_grants_of(&ended, &fx.grants).unwrap(), 0);
        assert!(!fx.index.lock_path().exists());

        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        assert_eq!(fx.grant_ids().len(), 2);
        assert!(fx.index.holds("t1").unwrap());
    }

    #[test]
    fn a_grant_that_cannot_be_revoked_keeps_its_row_until_a_later_call_revokes_it() {
        let mut fx = Fixture::new("artifacts-end-grants-unrevokable");
        fx.limits = NO_INLINE;
        fx.write("first.txt", b"first");
        fx.write("second.txt", b"second");
        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        fx.publish("t2", &fx.offer(&["second.txt"])).unwrap();
        let held = fs::read(fx.grants.path()).unwrap();
        fs::write(fx.grants.path(), b"not a grant\n").unwrap();
        let ended = BTreeSet::from([fx.identity.clone()]);

        assert!(fx.index.end_grants_of(&ended, &fx.grants).is_err());
        assert_eq!(fx.rows().len(), 2);

        fs::write(fx.grants.path(), held).unwrap();
        assert_eq!(fx.index.end_grants_of(&ended, &fx.grants).unwrap(), 2);
        assert!(fx.rows().is_empty());
        assert!(fx.grant_ids().is_empty());
    }

    #[test]
    fn two_index_handles_on_one_file_keep_each_others_rows_and_grants() {
        let mut fx = Fixture::new("artifacts-two-writers");
        fx.limits = NO_INLINE;
        let cache_dir = fx.tmp.path.join("cache");
        let second_index = ArtifactIndex::new(&cache_dir, &fx.work_root());
        let second_grants = GrantStore::new(&cache_dir, "inst");
        fx.write("one.txt", b"one");
        fx.write("two.txt", b"two");

        fx.publish("t1", &fx.offer(&["one.txt"])).unwrap();
        second_index
            .publish(
                &fx.publication("t2"),
                &fx.offer(&["two.txt"]),
                &second_grants,
            )
            .unwrap();

        let rows = fx.rows();
        let tasks: Vec<&str> = rows.iter().map(|row| row.task.as_str()).collect();
        assert_eq!(tasks, ["t1", "t2"]);
        let mut row_grants: Vec<String> =
            rows.iter().filter_map(|row| row.grant_id.clone()).collect();
        let mut live = fx.grant_ids();
        row_grants.sort();
        live.sort();
        assert_eq!(live, row_grants);
        assert_eq!(live.len(), 2);
        assert!(fx.index.holds("t2").unwrap());
        assert!(second_index.holds("t1").unwrap());
    }

    #[test]
    fn rows_past_their_retention_go_with_their_grants_and_files() {
        let mut fx = Fixture::new("artifacts-expiry");
        fx.limits = NO_INLINE;
        fx.write("first.txt", b"12345678");
        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        let lapse = NOW + RETENTION.as_secs();

        assert_eq!(
            fx.index
                .evict_over_cap(&fx.grants, t_epoch(lapse - 1))
                .unwrap(),
            0
        );
        assert_eq!(fx.grant_ids().len(), 1);
        assert_eq!(
            fx.index.evict_over_cap(&fx.grants, t_epoch(lapse)).unwrap(),
            1
        );

        assert!(fx.rows().is_empty());
        assert!(fx.grant_ids().is_empty());
        assert!(!fx.session_file("first.txt").exists());
    }

    #[test]
    fn eviction_keeps_a_file_rewritten_since_it_was_published() {
        let mut fx = Fixture::new("artifacts-rewritten");
        fx.limits = NO_INLINE;
        fx.write("first.txt", b"12345678");
        fx.publish("t1", &fx.offer(&["first.txt"])).unwrap();
        fx.write("first.txt", b"rewritten");

        let lapse = NOW + RETENTION.as_secs();
        assert_eq!(
            fx.index.evict_over_cap(&fx.grants, t_epoch(lapse)).unwrap(),
            1
        );

        assert_eq!(
            fs::read(fx.session_file("first.txt")).unwrap(),
            b"rewritten"
        );
    }

    fn assert_fails_closed(fx: &Fixture) {
        let before = fs::symlink_metadata(fx.index.path()).unwrap();
        assert!(fx.index.holds("t1").is_err());
        let err = fx.publish("t1", &fx.collected()).unwrap_err();
        assert!(format!("{err:#}").contains(NOUN), "{err:#}");
        assert!(fx.grant_ids().is_empty());
        let after = fs::symlink_metadata(fx.index.path()).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.file_type(), before.file_type());
    }

    #[test]
    fn an_unreadable_index_fails_closed_and_grants_nothing() {
        for content in [&b"not json"[..], br#"{"v": 2, "artifacts": []}"#] {
            let mut fx = Fixture::new("artifacts-unreadable");
            fx.limits = NO_INLINE;
            fx.write("out.txt", b"out");
            fs::create_dir_all(fx.index.path().parent().unwrap()).unwrap();
            fs::write(fx.index.path(), content).unwrap();

            assert_fails_closed(&fx);
            assert_eq!(fs::read(fx.index.path()).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_index_fails_closed_and_grants_nothing() {
        let mut fx = Fixture::new("artifacts-index-symlink");
        fx.limits = NO_INLINE;
        fx.write("out.txt", b"out");
        let target = fx.tmp.path.join("elsewhere.json");
        fs::write(&target, br#"{"v": 1, "artifacts": []}"#).unwrap();
        fs::create_dir_all(fx.index.path().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, fx.index.path()).unwrap();

        assert_fails_closed(&fx);
        assert_eq!(fs::read(&target).unwrap(), br#"{"v": 1, "artifacts": []}"#);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_index_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let fx = Fixture::new("artifacts-owner-only");
        fx.write("out.txt", b"out");

        fx.publish("t1", &fx.collected()).unwrap();

        let mode = fs::metadata(fx.index.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn grants_made_for_an_index_that_cannot_be_written_are_revoked() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new("artifacts-save-fails");
        fx.limits = NO_INLINE;
        fx.publish("t0", &[]).unwrap();
        fx.write("a.txt", b"a");
        fx.write("b.txt", b"b");
        let dir = fx.index.path().parent().unwrap().to_path_buf();
        let writable = fs::metadata(&dir).unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();

        let published = fx.publish("t1", &fx.collected());

        fs::set_permissions(&dir, writable).unwrap();
        let err = published.unwrap_err();
        assert!(format!("{err:#}").contains("artifacts.json"), "{err:#}");
        assert!(fx.grant_ids().is_empty());
        assert!(fx.rows().is_empty());
    }

    #[test]
    fn a_cancelled_publish_writes_no_rows_and_leaves_no_grants() {
        let mut fx = Fixture::new("artifacts-cancelled");
        fx.limits = NO_INLINE;
        fx.write("a.txt", b"result");
        assert!(fx.gate.cancel());

        let err = fx.publish("t1", &fx.collected()).unwrap_err();

        assert_eq!(err.to_string(), "The publish was cancelled");
        assert!(fx.grant_ids().is_empty());
        assert!(!fx.index.path().exists());
    }

    #[test]
    fn a_publish_that_committed_cannot_be_cancelled() {
        let mut fx = Fixture::new("artifacts-committed");
        fx.limits = NO_INLINE;
        fx.write("a.txt", b"result");

        fx.publish("t1", &fx.collected()).unwrap();

        assert!(!fx.gate.cancel());
        assert_eq!(fx.rows().len(), 1);
        assert_eq!(fx.grant_ids().len(), 1);
    }
}
