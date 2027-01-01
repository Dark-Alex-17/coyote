//! Who a lent artifact is readable by: one record per (artifact, peer) in
//! `<cache_dir>/mesh/artifact-grants-<instance_id>.jsonl`, naming the peer by destination
//! hash and expiring `mesh.artifacts.lend_days` after the lend. A lend lets one peer read
//! an artifact whether or not `mesh.artifacts.share` is on. Every read parses the whole
//! file and refuses it on the first bad line, as the grant store does, and the file is
//! cache, so the remedy is to move it aside.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "artifact serving and model tools land later")
)]

use crate::artifacts::ArtifactId;
use crate::mesh::jsonl::{JsonlStore, LockWait, StoreOptions, StoreRecord};
use crate::mesh::message::{PEER_ID_MAX_CHARS, is_wire_id};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::shares::PeerRef;
use crate::mesh::trust::same_hash;
use crate::mesh::{canonical_hash, rfc3339_utc};
use crate::mesh::{mesh_cache_dir, parse_rfc3339};

use anyhow::{Result, bail};
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub(crate) const ARTIFACT_GRANT_RECORD_VERSION: u64 = 1;

/// One line of `artifact-grants-<instance_id>.jsonl`. It rejects fields it does not know,
/// so any change to the layout, a field added included, bumps
/// `ARTIFACT_GRANT_RECORD_VERSION` and a reader refuses the whole file on a version it
/// does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactGrantRecord {
    pub version: u64,
    pub artifact: String,
    /// Lower-hex destination hash of the instance the artifact is lent to.
    pub peer: String,
    /// The message that lent it.
    pub message: String,
    /// RFC 3339 UTC seconds.
    pub expires: String,
}

const ARTIFACT_GRANT_STORE: Store = Store {
    store: "artifact grant store",
    record: "artifact grant",
    version: ARTIFACT_GRANT_RECORD_VERSION,
    remedy: Remedy::Cache,
};

/// Like every mesh store, the data file and its lock are owner-only. A write waits on
/// another process's lock for as long as it is held.
const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

/// A lend is keyed by its artifact and its peer together, so the store looks records up
/// itself rather than through `KeyedRecord`.
impl StoreRecord for ArtifactGrantRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = ARTIFACT_GRANT_STORE;
    const STAMP_ARTICLE: &'static str = "an";

    fn stamp(&self) -> (&'static str, &str) {
        ("expires", &self.expires)
    }

    fn validate(&self) -> Result<()> {
        if self.version != ARTIFACT_GRANT_RECORD_VERSION {
            bail!(
                "An artifact grant record is version {} but this Coyote writes version {ARTIFACT_GRANT_RECORD_VERSION}; refusing to store it.",
                self.version
            );
        }
        Ok(())
    }
}

impl ArtifactGrantRecord {
    /// A record whose expiry does not parse reads as expired: the reader refuses such a
    /// line, so this only decides for a stamp it has already accepted.
    fn is_expired(&self, now: SystemTime) -> bool {
        parse_rfc3339(&self.expires).is_none_or(|at| now >= at)
    }

    fn is_for(&self, id: &ArtifactId, peer_destination: &str) -> bool {
        self.artifact == id.as_str() && same_hash(&self.peer, peer_destination)
    }
}

/// The artifacts one instance has lent, keyed by instance because a fork lends its own
/// artifacts and must not honour the original's lends.
pub(crate) struct ArtifactGrants {
    file: JsonlStore<ArtifactGrantRecord>,
}

impl ArtifactGrants {
    pub(crate) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join(format!("artifact-grants-{instance_id}.jsonl")),
                STORE_OPTIONS,
            ),
        }
    }

    /// `new`, then a sweep of what expired while nothing was running and of the lends
    /// whose artifact `exists` says is gone; a record whose artifact is not an artifact id
    /// counts as gone. A missing file creates nothing.
    pub(crate) fn open(
        cache_dir: &Path,
        instance_id: &str,
        now: SystemTime,
        exists: impl Fn(&ArtifactId) -> bool,
    ) -> Result<Self> {
        let store = Self::new(cache_dir, instance_id);
        store.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| {
                !record.is_expired(now)
                    && ArtifactId::parse(&record.artifact).is_ok_and(|id| exists(&id))
            });
            if records.len() < before {
                store.write_all(&records)?;
            }
            Ok(())
        })?;
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Lets the instance at `peer_destination` read `id` until `now + ttl`, on the
    /// authority of `message`, a wire id. A lend of the same artifact to the same peer
    /// replaces the earlier one, and the earlier one comes back so an undo can `restore`
    /// it; an earlier lend that had already expired is swept and comes back as `None`.
    pub(crate) fn lend(
        &self,
        id: &ArtifactId,
        peer_destination: &str,
        message: &str,
        ttl: Duration,
        now: SystemTime,
    ) -> Result<Option<ArtifactGrantRecord>> {
        if !is_wire_id(message) {
            bail!(
                "An artifact lend names the message that lent it by its id, 1 to {PEER_ID_MAX_CHARS} characters from `[0-9A-Za-z_.:-]`; refusing to store one under any other id."
            );
        }
        let Some(peer) = canonical_hash(peer_destination) else {
            bail!(
                "An artifact lend names its session by a 32-hex session address; refusing to store it."
            );
        };
        let Some(expires) = now.checked_add(ttl) else {
            bail!(
                "An artifact lend's expiry lies beyond what a timestamp can hold; refusing to store it."
            );
        };
        let record = ArtifactGrantRecord {
            version: ARTIFACT_GRANT_RECORD_VERSION,
            artifact: id.as_str().to_string(),
            peer,
            message: message.to_string(),
            expires: rfc3339_utc(expires),
        };
        self.file.with_locked(|mut records| {
            evict(&mut records, now);
            let prior = records
                .iter()
                .position(|existing| existing.is_for(id, &record.peer))
                .map(|at| records.remove(at));
            records.push(record);
            self.write_all(&records)?;
            Ok(prior)
        })
    }

    /// Puts back what a `lend` displaced, when the lend it was written for never reached
    /// the peer: the current record for (`id`, peer) goes and `prior`, as `lend` returned
    /// it, comes back unchanged, or nothing does when there was none.
    pub(crate) fn restore(
        &self,
        id: &ArtifactId,
        peer_destination: &str,
        prior: Option<ArtifactGrantRecord>,
    ) -> Result<()> {
        let Some(peer) = canonical_hash(peer_destination) else {
            bail!(
                "An artifact lend names its session by a 32-hex session address; refusing to restore one for any other."
            );
        };
        let put_back = |mut records: Vec<ArtifactGrantRecord>| {
            records.retain(|existing| !existing.is_for(id, &peer));
            records.extend(prior.clone());
            self.write_all(&records)
        };
        if prior.is_some() {
            self.file.with_locked(put_back)
        } else {
            self.file.with_locked_if_exists(put_back).map(drop)
        }
    }

    /// Takes back the lend of `id` to the instance at `peer_destination`; `Ok(false)`
    /// when there was none.
    pub(crate) fn revoke(&self, id: &ArtifactId, peer_destination: &str) -> Result<bool> {
        let Some(peer) = canonical_hash(peer_destination) else {
            return Ok(false);
        };
        let revoked = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|existing| !existing.is_for(id, &peer));
            let revoked = records.len() < before;
            if revoked {
                self.write_all(&records)?;
            }
            Ok(revoked)
        })?;
        Ok(revoked.unwrap_or(false))
    }

    /// Takes back every peer's lend of `id`, as when the artifact is deleted, and counts
    /// them.
    pub(crate) fn revoke_all(&self, id: &ArtifactId) -> Result<usize> {
        let removed = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|existing| existing.artifact != id.as_str());
            let removed = before - records.len();
            if removed > 0 {
                self.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// The destinations `id` is lent to right now, in the order lent. Expired lends are
    /// swept first.
    pub(crate) fn peers_of(&self, id: &ArtifactId, now: SystemTime) -> Result<Vec<String>> {
        let peers = self.file.with_locked_if_exists(|mut records| {
            if evict(&mut records, now) > 0 {
                self.write_all(&records)?;
            }
            Ok(records
                .into_iter()
                .filter(|record| record.artifact == id.as_str())
                .map(|record| record.peer)
                .collect())
        })?;
        Ok(peers.unwrap_or_default())
    }

    /// Whether `peer` may read `id` on a lend: an unexpired record names its destination.
    /// Expired lends are swept first.
    pub(crate) fn allows(
        &self,
        id: &ArtifactId,
        peer: &PeerRef<'_>,
        now: SystemTime,
    ) -> Result<bool> {
        let allowed = self.file.with_locked_if_exists(|mut records| {
            if evict(&mut records, now) > 0 {
                self.write_all(&records)?;
            }
            Ok(records
                .iter()
                .any(|record| record.is_for(id, peer.destination)))
        })?;
        Ok(allowed.unwrap_or(false))
    }

    #[cfg(test)]
    pub(crate) fn list(&self) -> Result<Vec<ArtifactGrantRecord>> {
        self.file.list()
    }

    /// Refuses the whole write, before anything reaches the file, on a record the reader
    /// would refuse by its version. The caller holds the store's locks, or is a test.
    fn write_all(&self, records: &[ArtifactGrantRecord]) -> Result<()> {
        for record in records {
            record.validate()?;
        }
        self.file.write_all(records)
    }
}

fn evict(records: &mut Vec<ArtifactGrantRecord>, now: SystemTime) -> usize {
    let before = records.len();
    records.retain(|record| !record.is_expired(now));
    before - records.len()
}

/// The lend store the node answers artifact requests from. A re-key swaps it with
/// `swap_grants`, so a fork honours its own lends and not the original's.
pub(crate) struct ArtifactServing {
    grants: ArcSwap<ArtifactGrants>,
}

impl ArtifactServing {
    pub(crate) fn new(grants: ArtifactGrants) -> Self {
        Self {
            grants: ArcSwap::from_pointee(grants),
        }
    }

    /// Serves from `grants`, handing back the store it displaces.
    pub(crate) fn swap_grants(&self, grants: Arc<ArtifactGrants>) -> Arc<ArtifactGrants> {
        self.grants.swap(grants)
    }

    pub(crate) fn grants(&self) -> Arc<ArtifactGrants> {
        self.grants.load_full()
    }
}

/// Whether this node still holds its own artifact `id`, at
/// `<cache_dir>/artifacts/own/<id>/meta.json`. Only a lookup that finds nothing says
/// no: any other I/O error keeps the lends, since a transient failure must not revoke
/// them.
pub(crate) fn own_artifact_exists(cache_dir: &Path, id: &ArtifactId) -> bool {
    let meta = cache_dir
        .join("artifacts")
        .join("own")
        .join(id.as_str())
        .join("meta.json");
    !matches!(std::fs::symlink_metadata(meta), Err(err) if err.kind() == ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::siblings_of;
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use std::fs;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn store(tag: &str) -> (ArtifactGrants, TempDir) {
        let tmp = TempDir::new(tag);
        let store = ArtifactGrants::new(&tmp.path, "inst");
        (store, tmp)
    }

    fn artifact(fill: char) -> ArtifactId {
        ArtifactId::parse(&fill.to_string().repeat(16)).unwrap()
    }

    fn peer(destination: &str) -> PeerRef<'_> {
        PeerRef {
            identity: destination,
            destination,
        }
    }

    #[test]
    fn missing_file_is_empty_and_creates_nothing() {
        let tmp = TempDir::new("artifact-grants-missing");
        let destination = fake_hash(0x2b);
        let id = artifact('a');

        let store = ArtifactGrants::open(&tmp.path, "inst", t_epoch(1_000), |_| false).unwrap();

        assert!(store.list().unwrap().is_empty());
        assert!(
            !store
                .allows(&id, &peer(&destination), t_epoch(1_000))
                .unwrap()
        );
        assert!(store.peers_of(&id, t_epoch(1_000)).unwrap().is_empty());
        assert!(!store.revoke(&id, &destination).unwrap());
        assert_eq!(store.revoke_all(&id).unwrap(), 0);
        store.restore(&id, &destination, None).unwrap();
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn a_lend_allows_its_peer_until_it_expires() {
        let (store, _tmp) = store("artifact-grants-expiry");
        let destination = fake_hash(0x2b);
        let id = artifact('a');

        let prior = store
            .lend(&id, &destination, "msg-1", DAY, t_epoch(1_000))
            .unwrap();

        assert_eq!(prior, None);
        assert!(
            store
                .allows(&id, &peer(&destination), t_epoch(1_000))
                .unwrap()
        );
        let last_second = t_epoch(1_000) + DAY - Duration::from_secs(1);
        assert!(store.allows(&id, &peer(&destination), last_second).unwrap());
        assert!(
            !store
                .allows(&id, &peer(&destination), t_epoch(1_000) + DAY)
                .unwrap()
        );
        assert!(store.list().unwrap().is_empty(), "the check swept it");
    }

    #[test]
    fn a_lend_matches_the_destination_and_the_artifact_alone() {
        let (store, _tmp) = store("artifact-grants-match");
        let destination = fake_hash(0x2b);
        let id = artifact('a');
        store
            .lend(
                &id,
                &destination.to_uppercase(),
                "msg-1",
                DAY,
                t_epoch(1_000),
            )
            .unwrap();
        let other_identity = fake_hash(0x1a);

        let by_destination = PeerRef {
            identity: &other_identity,
            destination: &destination,
        };
        let by_identity = PeerRef {
            identity: &destination,
            destination: &other_identity,
        };

        assert!(store.allows(&id, &by_destination, t_epoch(1_000)).unwrap());
        assert!(!store.allows(&id, &by_identity, t_epoch(1_000)).unwrap());
        assert!(
            !store
                .allows(&artifact('b'), &by_destination, t_epoch(1_000))
                .unwrap()
        );
        assert_eq!(store.list().unwrap()[0].peer, destination);
    }

    #[test]
    fn a_second_lend_refreshes_the_expiry_and_returns_the_prior_record() {
        let (store, _tmp) = store("artifact-grants-refresh");
        let destination = fake_hash(0x2b);
        let id = artifact('a');
        store
            .lend(&id, &destination, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        let first = store.list().unwrap().remove(0);

        let prior = store
            .lend(&id, &destination, "msg-2", DAY, t_epoch(5_000))
            .unwrap();

        assert_eq!(prior, Some(first));
        let records = store.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].message, "msg-2");
        assert_eq!(records[0].expires, rfc3339_utc(t_epoch(5_000) + DAY));
        assert!(
            store
                .allows(&id, &peer(&destination), t_epoch(1_000) + DAY)
                .unwrap()
        );
    }

    #[test]
    fn a_lend_over_an_expired_one_returns_no_prior_record() {
        let (store, _tmp) = store("artifact-grants-expired-prior");
        let destination = fake_hash(0x2b);
        let id = artifact('a');
        store
            .lend(&id, &destination, "msg-1", DAY, t_epoch(1_000))
            .unwrap();

        let prior = store
            .lend(&id, &destination, "msg-2", DAY, t_epoch(1_000) + DAY)
            .unwrap();

        assert_eq!(prior, None);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn restore_puts_back_the_prior_record_byte_for_byte() {
        let (store, _tmp) = store("artifact-grants-restore");
        let destination = fake_hash(0x2b);
        let id = artifact('a');
        store
            .lend(&id, &destination, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        let before = fs::read_to_string(store.path()).unwrap();
        let prior = store
            .lend(&id, &destination, "msg-2", DAY, t_epoch(5_000))
            .unwrap();

        store.restore(&id, &destination, prior).unwrap();

        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn restore_without_a_prior_record_removes_the_lend_and_leaves_the_rest() {
        let (store, _tmp) = store("artifact-grants-restore-none");
        let destination = fake_hash(0x2b);
        let other = fake_hash(0x3c);
        let id = artifact('a');
        store
            .lend(&id, &other, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        let prior = store
            .lend(&id, &destination, "msg-2", DAY, t_epoch(1_000))
            .unwrap();

        store.restore(&id, &destination, prior).unwrap();

        assert!(
            !store
                .allows(&id, &peer(&destination), t_epoch(1_000))
                .unwrap()
        );
        assert_eq!(store.peers_of(&id, t_epoch(1_000)).unwrap(), [other]);
    }

    #[test]
    fn revoke_takes_back_one_lend() {
        let (store, _tmp) = store("artifact-grants-revoke");
        let destination = fake_hash(0x2b);
        let other = fake_hash(0x3c);
        let id = artifact('a');
        store
            .lend(&id, &destination, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&id, &other, "msg-2", DAY, t_epoch(1_000))
            .unwrap();

        assert!(store.revoke(&id, &destination).unwrap());

        assert!(
            !store
                .allows(&id, &peer(&destination), t_epoch(1_000))
                .unwrap()
        );
        assert!(store.allows(&id, &peer(&other), t_epoch(1_000)).unwrap());
        assert!(!store.revoke(&id, &destination).unwrap());
        assert!(!store.revoke(&id, "bob").unwrap());
    }

    #[test]
    fn revoke_all_takes_back_every_peers_lend_of_one_artifact() {
        let (store, _tmp) = store("artifact-grants-revoke-all");
        let first = fake_hash(0x2b);
        let second = fake_hash(0x3c);
        let id = artifact('a');
        let kept = artifact('b');
        store
            .lend(&id, &first, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&id, &second, "msg-2", DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&kept, &first, "msg-3", DAY, t_epoch(1_000))
            .unwrap();

        assert_eq!(store.revoke_all(&id).unwrap(), 2);

        assert!(store.peers_of(&id, t_epoch(1_000)).unwrap().is_empty());
        assert_eq!(store.peers_of(&kept, t_epoch(1_000)).unwrap(), [first]);
    }

    #[test]
    fn peers_of_lists_the_unexpired_peers_in_the_order_lent() {
        let (store, _tmp) = store("artifact-grants-peers");
        let short = fake_hash(0x2b);
        let long = fake_hash(0x3c);
        let id = artifact('a');
        store
            .lend(&id, &long, "msg-1", 2 * DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&id, &short, "msg-2", DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&artifact('b'), &short, "msg-3", DAY, t_epoch(1_000))
            .unwrap();

        assert_eq!(
            store.peers_of(&id, t_epoch(1_000)).unwrap(),
            [long.clone(), short]
        );
        assert_eq!(store.peers_of(&id, t_epoch(1_000) + DAY).unwrap(), [long]);
    }

    #[test]
    fn open_drops_expired_lends_and_those_whose_artifact_is_gone() {
        let tmp = TempDir::new("artifact-grants-open");
        let destination = fake_hash(0x2b);
        let (kept, gone, expired) = (artifact('a'), artifact('b'), artifact('c'));
        let store = ArtifactGrants::new(&tmp.path, "inst");
        store
            .lend(&kept, &destination, "msg-1", 2 * DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&gone, &destination, "msg-2", 2 * DAY, t_epoch(1_000))
            .unwrap();
        store
            .lend(&expired, &destination, "msg-3", DAY, t_epoch(1_000))
            .unwrap();
        let mut unparsable = store.list().unwrap().remove(0);
        unparsable.artifact = "not-an-id".into();
        let mut records = store.list().unwrap();
        records.push(unparsable);
        store.write_all(&records).unwrap();

        let store = ArtifactGrants::open(&tmp.path, "inst", t_epoch(1_000) + DAY, |id| *id != gone)
            .unwrap();

        let artifacts: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|record| record.artifact)
            .collect();
        assert_eq!(artifacts, [kept.as_str()]);
    }

    #[test]
    fn a_lend_refuses_its_arguments_before_taking_the_lock() {
        let (store, tmp) = store("artifact-grants-refusals");
        let good = fake_hash(0x2b);
        let id = artifact('a');
        let cases: [(&str, &str, Duration); 3] = [
            ("msg 1", "bob", Duration::MAX),
            ("msg", "bob", Duration::MAX),
            ("msg", &good, Duration::MAX),
        ];

        let refusals: Vec<String> = cases
            .into_iter()
            .map(|(message, peer, ttl)| {
                store
                    .lend(&id, peer, message, ttl, t_epoch(1_000))
                    .unwrap_err()
                    .to_string()
            })
            .collect();

        assert_eq!(
            refusals,
            [
                "An artifact lend names the message that lent it by its id, 1 to 64 characters from `[0-9A-Za-z_.:-]`; refusing to store one under any other id.",
                "An artifact lend names its session by a 32-hex session address; refusing to store it.",
                "An artifact lend's expiry lies beyond what a timestamp can hold; refusing to store it.",
            ]
        );
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn the_writer_refuses_a_record_of_another_version() {
        let (store, _tmp) = store("artifact-grants-writer");
        let record = ArtifactGrantRecord {
            version: ARTIFACT_GRANT_RECORD_VERSION + 1,
            artifact: artifact('a').as_str().into(),
            peer: fake_hash(0x2b),
            message: "msg".into(),
            expires: rfc3339_utc(t_epoch(2_000)),
        };

        let err = store.write_all(&[record]).unwrap_err().to_string();

        assert_eq!(
            err,
            "An artifact grant record is version 2 but this Coyote writes version 1; refusing to store it."
        );
    }

    #[test]
    fn the_store_writes_these_exact_bytes() {
        let (store, _tmp) = store("artifact-grants-golden");
        store
            .lend(
                &artifact('a'),
                &fake_hash(0x2b),
                "msg-1",
                DAY,
                t_epoch(1_000),
            )
            .unwrap();

        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            "{\"version\":1,\"artifact\":\"aaaaaaaaaaaaaaaa\",\"peer\":\"2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b\",\"message\":\"msg-1\",\"expires\":\"1970-01-02T00:16:40Z\"}\n"
        );
    }

    #[test]
    fn serving_hands_back_the_store_it_displaces() {
        let tmp = TempDir::new("artifact-grants-serving");
        let serving = ArtifactServing::new(ArtifactGrants::new(&tmp.path, "original"));
        let original = serving.grants().path().to_path_buf();

        let displaced = serving.swap_grants(Arc::new(ArtifactGrants::new(&tmp.path, "fork")));

        assert_eq!(displaced.path(), original);
        assert!(
            serving
                .grants()
                .path()
                .ends_with("artifact-grants-fork.jsonl")
        );
    }

    #[test]
    fn own_artifact_exists_says_no_only_when_the_meta_file_is_missing() {
        let tmp = TempDir::new("artifact-grants-own");
        let id = artifact('a');
        let dir = tmp.path.join("artifacts").join("own").join(id.as_str());

        assert!(!own_artifact_exists(&tmp.path, &id));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("meta.json"), "{}").unwrap();
        assert!(own_artifact_exists(&tmp.path, &id));
    }

    /// A lookup that fails for any reason but absence keeps the lend.
    #[cfg(unix)]
    #[test]
    fn own_artifact_exists_keeps_the_lend_on_an_error_other_than_absence() {
        let tmp = TempDir::new("artifact-grants-own-error");
        let id = artifact('a');
        let own = tmp.path.join("artifacts").join("own");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join(id.as_str()), "a file where a directory belongs").unwrap();

        assert!(own_artifact_exists(&tmp.path, &id));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_data_file_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let (store, _tmp) = store("artifact-grants-modes");
        store
            .lend(&artifact('a'), &fake_hash(0x2b), "msg", DAY, t_epoch(1_000))
            .unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(&store.path().with_added_extension("lock")), 0o600);
        assert_eq!(
            siblings_of(store.path()),
            [
                "artifact-grants-inst.jsonl",
                "artifact-grants-inst.jsonl.lock"
            ]
        );
    }
}
