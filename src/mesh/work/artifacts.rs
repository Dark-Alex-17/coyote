//! The files a worker has published to its requesters: one row per file a reply carried
//! or named, the grant that lets the requesting destination fetch it, and when that grant
//! lapses. The file is shared between processes, so every change re-reads it under
//! `artifacts.lock` and writes it back before the lock is released.

use crate::config::mesh_config::MAX_INLINE_FILE_TOTAL;
use crate::mesh::fsio::read_capped_nofollow;
use crate::mesh::grants::GrantStore;
use crate::mesh::message::{MAX_PARTS, MAX_PARTS_BYTES, PartLimits, RawPart};
use crate::mesh::schema::Remedy;
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::{Artifact, WorkArea, confine_in};
use crate::mesh::work::constants::{
    WORK_ARTIFACT_GRANT_USES, WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY,
};
use crate::mesh::work::store::VersionedDoc;
use crate::mesh::{decode_hex, hex_lower, mesh_cache_dir, redact_hashes};
use crate::utils::fs::{EXCLUSIVE_LOCK_WAIT, ExclusiveLock, create_private_dir_all};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NOUN: &str = "work artifact index";

/// Rows go when their grants lapse, so the index stays far below this; it bounds a
/// runaway or hostile file.
pub(crate) const WORK_ARTIFACTS_MAX_BYTES: u64 = 16 * 1024 * 1024;

const ARTIFACTS_DOC: VersionedDoc<ArtifactIndexFile> =
    VersionedDoc::new(NOUN, NOUN, Remedy::Cache, WORK_ARTIFACTS_MAX_BYTES);

const ARTIFACT_GRANT_USES: u32 = WORK_ARTIFACT_GRANT_USES as u32;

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
    Left,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// One per offered file, in offer order.
    pub placements: Vec<Placement>,
    pub listed: Vec<WirePath>,
}

/// Where each of `offered` goes, in order: inline while it fits the inline caps, else a
/// reference part while the reply has room for one, else listed by path while
/// `listing(..)` stays within `listing_budget` characters, else left out. A file in a
/// reserved directory, or with no wire path under the work root, is left out.
pub(crate) fn plan(
    area: &WorkArea,
    offered: &[Offered],
    limits: &PartLimits,
    listing_budget: usize,
) -> Plan {
    let mut room = PartRoom::new(limits);
    let mut plan = Plan::default();
    for offer in offered {
        let path = area
            .share_path(&offer.name)
            .ok()
            .filter(|_| !WorkArea::is_reserved(&offer.name.to_relative_path()));
        let placement = match path {
            None => Placement::Left,
            Some(_) if room.take_inline(&offer.name, offer.bytes) => Placement::Inline,
            Some(_) if offer.held.is_some() => Placement::Left,
            Some(path) if room.take_reference(&offer.name, &path) => Placement::Reference,
            Some(path) => {
                plan.listed.push(path);
                if listing(&plan.listed).chars().count() <= listing_budget {
                    Placement::Listed
                } else {
                    plan.listed.pop();
                    Placement::Left
                }
            }
        };
        plan.placements.push(placement);
    }
    plan
}

/// The sentence a reply's content names `listed` by, empty when there are none.
pub(crate) fn listing(listed: &[WirePath]) -> String {
    if listed.is_empty() {
        return String::new();
    }
    let paths: Vec<&str> = listed.iter().map(WirePath::as_str).collect();
    format!("{LISTED_LEAD} {}", paths.join(", "))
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

/// The parts one reply carries, and the granted files it only names, by wire path.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Published {
    pub parts: Vec<RawPart>,
    pub listed: Vec<WirePath>,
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
    pub listing_budget: usize,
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
    /// How many of `rows` went for the byte cap rather than their age.
    over_cap: usize,
    /// Paths of `rows` no remaining row names, whose files may go with them.
    unnamed: HashSet<String>,
}

impl ArtifactIndexFile {
    /// Drops the rows whose grants lapsed by `now`, then each identity's oldest rows while
    /// its rows add up past `cap` bytes, sparing the rows of task `keep`.
    fn evict(&mut self, now: u64, cap: u64, keep: Option<&str>) -> Evicted {
        let (expired, mut kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.artifacts)
            .into_iter()
            .partition(|row| row.expires_at <= now);
        let mut evicted = Evicted {
            rows: expired,
            ..Evicted::default()
        };
        let mut totals: HashMap<String, u64> = HashMap::new();
        for row in &kept {
            let total = totals.entry(row.identity().to_string()).or_default();
            *total = total.saturating_add(row.bytes);
        }
        // Rows are appended as they are published, so an identity's first rows are its
        // oldest.
        kept.retain(|row| {
            let total = totals.entry(row.identity().to_string()).or_default();
            let over = *total > cap && keep != Some(row.task.as_str());
            if over {
                *total -= row.bytes;
                evicted.rows.push(row.clone());
                evicted.over_cap += 1;
            }
            !over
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
}

impl ArtifactIndex {
    /// The index in `<mesh cache dir>/work`, for the files under `work_root`, the share
    /// root its rows' paths are relative to.
    pub(crate) fn new(cache_dir: &Path, work_root: &Path) -> Self {
        Self {
            dir: mesh_cache_dir(cache_dir).join("work"),
            work_root: work_root.to_path_buf(),
            byte_cap: WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY,
        }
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

    /// The parts for `publication`'s task. The first call places `offered` by `plan`,
    /// grants each file that is not inline to the requesting destination for
    /// `WORK_ARTIFACT_GRANT_USES` fetches until the retention ends, and records a row per
    /// file; a file that vanished or became a link is skipped. A call for a task that
    /// already has rows grants nothing and rebuilds the parts from its rows, taking the
    /// bytes of a held file from `offered`. Either way the rows past their retention and
    /// the requester's oldest rows past the byte cap go, other than this task's.
    /// This task's own rows still go once their retention ends, so a reply resent after
    /// that carries none of those files; that is logged as a warning with only a count.
    /// When the index cannot be written, or `publication.gate` is cancelled before the
    /// write, the grants this call made are revoked and the index is left as it was.
    pub(crate) fn publish(
        &self,
        publication: &Publication<'_>,
        offered: &[Offered],
        grants: &GrantStore,
    ) -> Result<Published> {
        let task = publication.task;
        let gate = publication.gate;
        let mut granted = Vec::new();
        let committed = self.commit(|doc| {
            if gate.is_cancelled() {
                bail!("The publish was cancelled");
            }
            if !doc.artifacts.iter().any(|row| row.task == task) {
                let rows = self.new_rows(publication, offered, grants, &mut granted)?;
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
            Ok((rows, evicted))
        });
        let (rows, evicted) = match committed {
            Ok(committed) => committed,
            Err(err) => {
                for id in &granted {
                    revoke_logged(grants, id, publication.destination);
                }
                return Err(err);
            }
        };
        let lapsed = evicted.rows.iter().filter(|row| row.task == task).count();
        if lapsed > 0 {
            warn!("{lapsed} work artifacts of a reply expired before the reply was resent");
        }
        self.retire(evicted, grants);
        self.assemble(&rows, offered, publication.limits)
    }

    /// Drops the rows whose grants lapsed by `now` and each identity's oldest rows past
    /// the byte cap, revoking their grants and removing their files. Returns how many
    /// rows went.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the worker does not sweep its artifacts on a timer yet"
        )
    )]
    pub(crate) fn evict_over_cap(&self, grants: &GrantStore, now: SystemTime) -> Result<usize> {
        let evicted = self.commit(|doc| Ok(doc.evict(unix_secs(now), self.byte_cap, None)))?;
        Ok(self.retire(evicted, grants))
    }

    /// Pushes the id of each grant it makes onto `granted` as soon as it is made, so a
    /// later failure can take them back.
    fn new_rows(
        &self,
        publication: &Publication<'_>,
        offered: &[Offered],
        grants: &GrantStore,
        granted: &mut Vec<String>,
    ) -> Result<Vec<ArtifactRow>> {
        let plan = plan(
            publication.area,
            offered,
            publication.limits,
            publication.listing_budget,
        );
        let expires_at = unix_secs(publication.now).saturating_add(publication.retention.as_secs());
        let mut rows = Vec::new();
        for (offer, placement) in offered.iter().zip(plan.placements) {
            if placement == Placement::Left {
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
                let id = grant_id(publication.task, &path);
                grants.grant(
                    &id,
                    publication.destination,
                    &[path.as_str().to_string()],
                    Some(publication.retention),
                    ARTIFACT_GRANT_USES,
                    publication.now,
                )?;
                granted.push(id.clone());
                Some(id)
            };
            rows.push(ArtifactRow {
                task: publication.task.to_string(),
                destination: publication.destination.to_string(),
                path: path.as_str().to_string(),
                bytes: bytes.len() as u64,
                sha256: hex_lower(&Sha256::digest(&bytes)),
                grant_id,
                expires_at,
            });
        }
        Ok(rows)
    }

    /// The parts `rows` make, placed as `plan` placed them: an inline row is a part when
    /// its bytes still hash as recorded, and a granted row is a reference part while the
    /// reply has room, else listed.
    fn assemble(
        &self,
        rows: &[ArtifactRow],
        offered: &[Offered],
        limits: &PartLimits,
    ) -> Result<Published> {
        let mut room = PartRoom::new(limits);
        let mut published = Published::default();
        for row in rows {
            let (path, name, sha256) = self.parse_row(row).with_context(|| {
                format!(
                    "Mesh {NOUN} '{}' holds a row it cannot use",
                    self.path().display()
                )
            })?;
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
        Ok(published)
    }

    /// The row's wire path, its name under the session dir and its hash.
    fn parse_row(&self, row: &ArtifactRow) -> Result<(WirePath, WirePath, [u8; 32])> {
        let path = WirePath::parse(&row.path)?;
        let rest: Vec<&str> = path.segments().skip(2).collect();
        let name = WirePath::parse(&rest.join("/"))?;
        let sha256 = decode_hex(&row.sha256)
            .and_then(|bytes| bytes.try_into().ok())
            .context("its sha256 is not 32 bytes of hex")?;
        Ok((path, name, sha256))
    }

    /// Revokes the grants of `evicted` and removes the files no remaining row names.
    /// Returns how many rows went.
    fn retire(&self, evicted: Evicted, grants: &GrantStore) -> usize {
        for row in &evicted.rows {
            if let Some(id) = &row.grant_id {
                revoke_logged(grants, id, &row.destination);
            }
            if evicted.unnamed.contains(&row.path) {
                self.remove_published(row);
            }
        }
        let expired = evicted.rows.len() - evicted.over_cap;
        if expired > 0 {
            debug!("Removed {expired} work artifacts whose retention ended");
        }
        if evicted.over_cap > 0 {
            warn!(
                "Removed {} work artifacts early to keep a requester within {} bytes of artifacts",
                evicted.over_cap, self.byte_cap
            );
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

fn revoke_logged(grants: &GrantStore, id: &str, destination: &str) {
    if let Err(err) = grants.revoke(id, destination) {
        warn!(
            "A work artifact's grant could not be revoked: {}",
            redact_hashes(&format!("{err:#}"))
        );
    }
}

fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MAX_FETCH_FILE_BYTES};
    use crate::mesh::rfc3339_utc;
    use crate::mesh::test_support::work::{served_on_grant, work_root_share_set};
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};

    const NOW: u64 = 1_700_000_000;
    const RETENTION: Duration = Duration::from_secs(7 * 86_400);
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
                IsolationKind::Box,
            );
            let work_root = tmp.path.join("work");
            let area = WorkArea::new(&work_root, &identity_hash, &session);
            fs::create_dir_all(area.session_dir()).unwrap();
            let cache_dir = tmp.path.join("cache");
            Self {
                index: ArtifactIndex::new(&cache_dir, &work_root),
                grants: GrantStore::new(&cache_dir, "inst"),
                limits: PartLimits::default(),
                gate: PublishGate::default(),
                tmp,
                identity,
                destination,
                area,
            }
        }

        fn work_root(&self) -> PathBuf {
            self.tmp.path.join("work")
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
                listing_budget: LISTING_BUDGET,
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
        let set = work_root_share_set(&fx.tmp.path.join("config"), &fx.work_root());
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
        let session = WorkSessionKey::new(
            &other,
            &parse_hash(&fx.destination).unwrap(),
            "thread-one",
            IsolationKind::Box,
        );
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
