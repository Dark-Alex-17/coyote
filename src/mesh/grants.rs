//! One-shot grants: the files a human has let one peer fetch past the share set, in
//! `<cache_dir>/mesh/grants-<instance_id>.jsonl`. A grant answers one access request by
//! id, names the requesting instance by destination hash, and lends each path a small
//! number of uses before a short expiry, so a path a peer was handed once is not a share
//! forever. A grant sits after every deny and before the allow: it lets a path outside the
//! share set through, never one a deny or the built-in deny refuses. A fetch reserves a
//! use with `consume` before it opens the file and hands it back with `refund` when the
//! open fails, so a spent grant stays on file until it expires and a refund has somewhere
//! to land. Every read parses the whole file and refuses it on the first bad line, as the
//! pending store does, and the file is cache, so the remedy is to move it aside.

use crate::mesh::jsonl::{JsonlStore, LockWait, StoreOptions, StoreRecord};
use crate::mesh::message::{PEER_ID_MAX_CHARS, is_wire_id};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::shares::PeerRef;
use crate::mesh::trust::same_hash;
use crate::mesh::wire_path::WirePath;
use crate::mesh::{canonical_hash, rfc3339_utc};
use crate::mesh::{mesh_cache_dir, parse_rfc3339};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub(crate) const GRANT_RECORD_VERSION: u64 = 1;
/// Long enough for the peer to fetch what it asked for after the human said yes, short
/// enough that a forgotten grant does not outlive the conversation.
pub(crate) const DEFAULT_GRANT_TTL: Duration = Duration::from_secs(15 * 60);
pub(crate) const DEFAULT_GRANT_USES: u32 = 1;
/// An access request names a handful of files; a grant for more than this is a share
/// list by another name and belongs in the share set.
pub(crate) const GRANT_MAX_PATHS: usize = 16;

/// One line of `grants-<instance_id>.jsonl`. It rejects fields it does not know, so any
/// change to the layout, a field added included, bumps `GRANT_RECORD_VERSION` and a
/// reader refuses the whole file on a version it does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantRecord {
    pub version: u64,
    /// The access request this grant answers.
    pub id: String,
    /// Lower-hex destination hash of the requesting instance.
    pub peer: String,
    pub paths: Vec<GrantedPath>,
    /// RFC 3339 UTC seconds.
    pub expires: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantedPath {
    pub path: String,
    /// How many uses the grant lent, the ceiling a `refund` may raise `uses_left` to.
    pub uses: u32,
    pub uses_left: u32,
}

const GRANT_STORE: Store = Store {
    store: "grant store",
    record: "grant",
    version: GRANT_RECORD_VERSION,
    remedy: Remedy::Cache,
};

/// Like every mesh store, the data file and its lock are owner-only. A write waits on
/// another process's lock for as long as it is held.
const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

/// A grant is keyed by its id and its peer together, so the store looks records up itself
/// rather than through `KeyedRecord`.
impl StoreRecord for GrantRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = GRANT_STORE;
    const STAMP_ARTICLE: &'static str = "an";

    fn stamp(&self) -> (&'static str, &str) {
        ("expires", &self.expires)
    }

    fn validate(&self) -> Result<()> {
        if self.version != GRANT_RECORD_VERSION {
            bail!(
                "A grant record is version {} but this Coyote writes version {GRANT_RECORD_VERSION}; refusing to store it.",
                self.version
            );
        }
        Ok(())
    }

    /// A path holding more uses than it was lent would read as one a refund may keep
    /// growing.
    fn refuse_loaded(&self) -> Option<&'static str> {
        self.paths
            .iter()
            .any(|granted| granted.uses_left > granted.uses)
            .then_some("has a path with more uses left than were granted")
    }
}

impl GrantRecord {
    /// A record whose expiry does not parse reads as expired: the reader refuses such a
    /// line, so this only decides for a stamp it has already accepted.
    fn is_expired(&self, now: SystemTime) -> bool {
        parse_rfc3339(&self.expires).is_none_or(|at| now >= at)
    }

    fn is_for(&self, peer: &PeerRef<'_>) -> bool {
        same_hash(&self.peer, peer.destination)
    }

    fn has_use_for(&self, path: &str) -> bool {
        self.paths
            .iter()
            .any(|granted| granted.path == path && granted.uses_left > 0)
    }

    fn spend(&mut self, path: &str) -> bool {
        match self
            .paths
            .iter_mut()
            .find(|granted| granted.path == path && granted.uses_left > 0)
        {
            Some(granted) => {
                granted.uses_left -= 1;
                true
            }
            None => false,
        }
    }

    fn restore(&mut self, path: &str) -> bool {
        match self
            .paths
            .iter_mut()
            .find(|granted| granted.path == path && granted.uses_left < granted.uses)
        {
            Some(granted) => {
                granted.uses_left += 1;
                true
            }
            None => false,
        }
    }
}

/// The grants one instance has given, keyed by instance because a fork answers its own
/// access requests and must not hand out the original's.
pub(crate) struct GrantStore {
    file: JsonlStore<GrantRecord>,
}

impl GrantStore {
    pub(crate) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join(format!("grants-{instance_id}.jsonl")),
                STORE_OPTIONS,
            ),
        }
    }

    /// `new`, then a sweep of what expired while nothing was running; a missing file
    /// creates nothing.
    pub(crate) fn open(cache_dir: &Path, instance_id: &str, now: SystemTime) -> Result<Self> {
        let store = Self::new(cache_dir, instance_id);
        store.prune(now)?;
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Records `paths` as fetchable by the instance at `peer_destination`, each `uses`
    /// times until `now + ttl`; an access request answered by hand lends
    /// `DEFAULT_GRANT_USES`. A grant with the same `id` for the same peer replaces the
    /// earlier one rather than adding to it, so answering a request
    /// twice does not double the uses; two peers may ask under the same id, since each
    /// chooses its own. The id must be a wire id, the peer a canonical 32-hex hash and
    /// every path a wire path, since `consume` compares against the text a peer sends.
    pub(crate) fn grant(
        &self,
        id: &str,
        peer_destination: &str,
        paths: &[String],
        ttl: Option<Duration>,
        uses: u32,
        now: SystemTime,
    ) -> Result<GrantRecord> {
        if !is_wire_id(id) {
            bail!(
                "A grant answers an access request by its id, 1 to {PEER_ID_MAX_CHARS} characters from `[0-9A-Za-z_.:-]`; refusing to store one under any other id."
            );
        }
        let Some(peer) = canonical_hash(peer_destination) else {
            bail!("A grant names its session by a 32-hex session address; refusing to store it.");
        };
        if paths.is_empty() || paths.len() > GRANT_MAX_PATHS {
            bail!(
                "A grant covers between 1 and {GRANT_MAX_PATHS} paths, not {}; refusing to store it.",
                paths.len()
            );
        }
        if uses == 0 {
            bail!("A grant lends each path at least one use; refusing to store one with none.");
        }
        let mut granted: Vec<GrantedPath> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            WirePath::parse(path).with_context(|| {
                format!(
                    "Granted path {} of {} is not a wire path",
                    index + 1,
                    paths.len()
                )
            })?;
            if !granted.iter().any(|existing| existing.path == *path) {
                granted.push(GrantedPath {
                    path: path.clone(),
                    uses,
                    uses_left: uses,
                });
            }
        }
        let Some(expires) = now.checked_add(ttl.unwrap_or(DEFAULT_GRANT_TTL)) else {
            bail!("A grant's expiry lies beyond what a timestamp can hold; refusing to store it.");
        };
        let record = GrantRecord {
            version: GRANT_RECORD_VERSION,
            id: id.to_string(),
            peer,
            paths: granted,
            expires: rfc3339_utc(expires),
        };
        self.file.with_locked(|mut records| {
            records.retain(|existing| {
                !(existing.is_expired(now)
                    || (existing.id == record.id && same_hash(&existing.peer, &record.peer)))
            });
            records.push(record.clone());
            self.write_all(&records)
        })?;
        Ok(record)
    }

    /// Takes back the grant `id` gave the instance at `peer_destination`, when the
    /// decision it was written for never reached the peer; `Ok(false)` when there was none.
    pub(crate) fn revoke(&self, id: &str, peer_destination: &str) -> Result<bool> {
        let Some(peer) = canonical_hash(peer_destination) else {
            return Ok(false);
        };
        let revoked = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|existing| !(existing.id == id && same_hash(&existing.peer, &peer)));
            let revoked = records.len() < before;
            if revoked {
                self.write_all(&records)?;
            }
            Ok(revoked)
        })?;
        Ok(revoked.unwrap_or(false))
    }

    /// A preview of whether `peer` could fetch `path` right now: an unexpired grant for
    /// its destination names exactly this text with a use left. Nothing is reserved, so
    /// another fetch may spend that use before this caller acts; a fetch that means to
    /// serve calls `consume`. Expired grants are swept first.
    pub(crate) fn is_granted(
        &self,
        peer: &PeerRef<'_>,
        path: &str,
        now: SystemTime,
    ) -> Result<bool> {
        let granted = self.file.with_locked_if_exists(|mut records| {
            if evict(&mut records, now) > 0 {
                self.write_all(&records)?;
            }
            Ok(records
                .iter()
                .any(|record| record.is_for(peer) && record.has_use_for(path)))
        })?;
        Ok(granted.unwrap_or(false))
    }

    /// Reserves one use of `path` for `peer`, on the first unexpired grant that still has
    /// one. `Ok(false)` means the path was never granted, the grant expired, or every use
    /// is already spent; a caller serving on a grant must refuse the fetch on it. A grant
    /// whose every use is spent stays on file until it expires, so `refund` has a record.
    pub(crate) fn consume(&self, peer: &PeerRef<'_>, path: &str, now: SystemTime) -> Result<bool> {
        let spent = self.file.with_locked_if_exists(|mut records| {
            let swept = evict(&mut records, now);
            let spent = records
                .iter_mut()
                .filter(|record| record.is_for(peer))
                .any(|record| record.spend(path));
            if spent || swept > 0 {
                self.write_all(&records)?;
            }
            Ok(spent)
        })?;
        Ok(spent.unwrap_or(false))
    }

    /// Hands back a use `consume` reserved, when the fetch it was reserved for could not
    /// be served after all, to the first unexpired grant for `peer` that names exactly
    /// this text and is below what it lent. Each call pairs with exactly one prior
    /// `consume`: a refund never mints a use the grant did not lend, and `Ok(false)`
    /// says nothing was restored, either because every grant already holds its full
    /// count or because the grant expired in between and the use went with it.
    pub(crate) fn refund(&self, peer: &PeerRef<'_>, path: &str, now: SystemTime) -> Result<bool> {
        let restored = self.file.with_locked_if_exists(|mut records| {
            let swept = evict(&mut records, now);
            let restored = records
                .iter_mut()
                .filter(|record| record.is_for(peer))
                .any(|record| record.restore(path));
            if restored || swept > 0 {
                self.write_all(&records)?;
            }
            Ok(restored)
        })?;
        Ok(restored.unwrap_or(false))
    }

    pub(crate) fn prune(&self, now: SystemTime) -> Result<usize> {
        let removed = self.file.with_locked_if_exists(|mut records| {
            let removed = evict(&mut records, now);
            if removed > 0 {
                self.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    #[cfg(test)]
    pub(crate) fn list(&self) -> Result<Vec<GrantRecord>> {
        self.file.list()
    }

    /// Refuses the whole write, before anything reaches the file, on a record the reader
    /// would refuse by its version. The caller holds the store's locks, or is a test.
    fn write_all(&self, records: &[GrantRecord]) -> Result<()> {
        for record in records {
            record.validate()?;
        }
        self.file.write_all(records)
    }
}

/// A spent grant is kept until it expires so a `refund` after a failed open has a record
/// to land on.
fn evict(records: &mut Vec<GrantRecord>, now: SystemTime) -> usize {
    let before = records.len();
    records.retain(|record| !record.is_expired(now));
    before - records.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::jsonl::lock_waits;
    #[cfg(unix)]
    use crate::mesh::test_support::siblings_of;
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use std::fs;

    fn paths(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_string()).collect()
    }

    fn store(tag: &str) -> (GrantStore, TempDir) {
        let tmp = TempDir::new(tag);
        let store = GrantStore::new(&tmp.path, "inst");
        (store, tmp)
    }

    /// Rewrites the store as one record, as a hand edit or another build would leave it.
    fn write_line(store: &GrantStore, line: &serde_json::Value) {
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{line}\n")).unwrap();
    }

    #[test]
    fn missing_file_is_empty_and_creates_nothing() {
        let tmp = TempDir::new("grants-missing");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };

        let store = GrantStore::open(&tmp.path, "inst", t_epoch(1_000)).unwrap();

        assert!(store.list().unwrap().is_empty());
        assert!(
            !store
                .is_granted(&peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(!store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());
        assert!(!store.refund(&peer, "docs/a.md", t_epoch(1_000)).unwrap());
        assert!(!store.revoke("req", &destination).unwrap());
        assert_eq!(store.prune(t_epoch(1_000)).unwrap(), 0);
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn grant_defaults_are_pinned() {
        assert_eq!(DEFAULT_GRANT_TTL, Duration::from_secs(900));
        assert_eq!(DEFAULT_GRANT_USES, 1);
        let (store, _tmp) = store("grants-ttl");

        let record = store
            .grant(
                "req-1",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        assert_eq!(record.expires, rfc3339_utc(t_epoch(1_900)));
        assert_eq!(
            record.paths,
            [GrantedPath {
                path: "docs/a.md".into(),
                uses: 1,
                uses_left: 1,
            }]
        );
        assert_eq!(record.version, GRANT_RECORD_VERSION);
    }

    #[test]
    fn a_grant_stores_the_peer_canonically_dedupes_its_paths_and_replaces_its_own_id() {
        let (store, _tmp) = store("grants-upsert");
        let destination = fake_hash(0x2b);

        store
            .grant(
                "req-1",
                &destination.to_ascii_uppercase(),
                &paths(&["docs/a.md", "docs/b.md", "docs/a.md"]),
                Some(Duration::from_secs(60)),
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "req-2",
                &destination,
                &paths(&["src/x.rs"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let replaced = store
            .grant(
                "req-1",
                &destination,
                &paths(&["docs/c.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        let records = store.list().unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[0].id, "req-2");
        assert_eq!(records[1], replaced);
        assert_eq!(replaced.peer, destination);
        assert_eq!(replaced.paths.len(), 1);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        assert!(
            !store
                .is_granted(&peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            store
                .is_granted(&peer, "docs/c.md", t_epoch(1_000))
                .unwrap()
        );
    }

    #[test]
    fn a_grant_refuses_a_peer_that_is_not_a_hash_or_paths_outside_the_grammar_or_count() {
        let (store, _tmp) = store("grants-refused");

        let err = store
            .grant(
                "req",
                "bob",
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(0),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("32-hex session address"), "{err}");
        let err = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &[],
                None,
                DEFAULT_GRANT_USES,
                t_epoch(0),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("between 1 and 16"), "{err}");
        let many: Vec<String> = (0..17).map(|n| format!("docs/{n}.md")).collect();
        let err = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &many,
                None,
                DEFAULT_GRANT_USES,
                t_epoch(0),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("not 17"), "{err}");
        for bad in ["../../.bashrc", "/etc/passwd", "docs\\a.md", ""] {
            let err = format!(
                "{:#}",
                store
                    .grant(
                        "req",
                        &fake_hash(0x2b),
                        &paths(&[bad]),
                        None,
                        DEFAULT_GRANT_USES,
                        t_epoch(0),
                    )
                    .unwrap_err()
            );
            assert!(err.contains("not a wire path"), "{bad:?}: {err}");
            assert!(err.contains("path 1 of 1"), "{err}");
            assert!(!err.contains("bashrc") && !err.contains("passwd"), "{err}");
        }
        assert!(!store.path().exists());
    }

    #[test]
    fn a_grant_refuses_an_id_outside_the_wire_alphabet() {
        let (store, _tmp) = store("grants-id");

        for bad in [
            "",
            "req 1",
            "req/1",
            "réq",
            &"x".repeat(PEER_ID_MAX_CHARS + 1),
        ] {
            let err = store
                .grant(
                    bad,
                    &fake_hash(0x2b),
                    &paths(&["docs/a.md"]),
                    None,
                    DEFAULT_GRANT_USES,
                    t_epoch(0),
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains("[0-9A-Za-z_.:-]"), "{bad:?}: {err}");
        }
        for good in ["req-1", "a.b:c_d", &"x".repeat(PEER_ID_MAX_CHARS)] {
            store
                .grant(
                    good,
                    &fake_hash(0x2b),
                    &paths(&["docs/a.md"]),
                    None,
                    DEFAULT_GRANT_USES,
                    t_epoch(0),
                )
                .unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 3);
    }

    #[test]
    fn two_peers_may_hold_grants_under_the_same_request_id() {
        let (store, _tmp) = store("grants-two-peers");
        let (first, second) = (fake_hash(0x2b), fake_hash(0x3c));
        store
            .grant(
                "req",
                &first,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "req",
                &second,
                &paths(&["docs/b.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        let records = store.list().unwrap();

        assert_eq!(records.len(), 2, "{records:#?}");
        let identity = fake_hash(0x1a);
        let first_peer = PeerRef {
            identity: &identity,
            destination: &first,
        };
        let second_peer = PeerRef {
            identity: &identity,
            destination: &second,
        };
        assert!(
            store
                .is_granted(&first_peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            store
                .is_granted(&second_peer, "docs/b.md", t_epoch(1_000))
                .unwrap()
        );
        store
            .grant(
                "req",
                &second,
                &paths(&["docs/c.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        assert!(
            store
                .is_granted(&first_peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            !store
                .is_granted(&second_peer, "docs/b.md", t_epoch(1_000))
                .unwrap()
        );
    }

    #[test]
    fn revoke_takes_back_one_peers_grant_under_the_id_and_leaves_the_rest() {
        let (store, _tmp) = store("grants-revoke");
        let (identity, first, second) = (fake_hash(0x1a), fake_hash(0x2b), fake_hash(0x3c));
        store
            .grant(
                "req",
                &first,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "req",
                &second,
                &paths(&["docs/b.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "other",
                &first,
                &paths(&["docs/c.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let first_peer = PeerRef {
            identity: &identity,
            destination: &first,
        };
        let second_peer = PeerRef {
            identity: &identity,
            destination: &second,
        };

        assert!(store.revoke("req", &first.to_uppercase()).unwrap());

        assert!(
            !store
                .is_granted(&first_peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            store
                .is_granted(&first_peer, "docs/c.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            store
                .is_granted(&second_peer, "docs/b.md", t_epoch(1_000))
                .unwrap()
        );
        assert_eq!(store.list().unwrap().len(), 2);
        assert!(!store.revoke("req", &first).unwrap());
        assert!(!store.revoke("never", &second).unwrap());
    }

    #[test]
    fn a_grant_matches_the_destination_alone_and_exactly_the_path_text() {
        let (store, _tmp) = store("grants-match");
        let (identity, destination, other) = (fake_hash(0x1a), fake_hash(0x2b), fake_hash(0x3c));
        store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        assert!(
            store
                .is_granted(&peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            !store
                .is_granted(&peer, "docs/A.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            !store
                .is_granted(&peer, "docs/a.md/", t_epoch(1_000))
                .unwrap()
        );
        let by_identity_only = PeerRef {
            identity: &destination,
            destination: &other,
        };
        assert!(
            !store
                .is_granted(&by_identity_only, "docs/a.md", t_epoch(1_000))
                .unwrap(),
            "a grant is for one instance, not every instance of the identity"
        );
    }

    #[test]
    fn three_granted_paths_are_each_fetchable_once_and_a_fourth_use_of_any_is_not_served() {
        let (store, _tmp) = store("grants-three");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        let granted = ["docs/a.md", "src/b.rs", "notes/c.txt"];
        store
            .grant(
                "req",
                &destination,
                &paths(&granted),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        for path in granted {
            assert!(
                store.is_granted(&peer, path, t_epoch(1_001)).unwrap(),
                "{path}"
            );
            assert!(
                store.consume(&peer, path, t_epoch(1_001)).unwrap(),
                "{path}"
            );
        }

        for path in granted {
            assert!(
                !store.is_granted(&peer, path, t_epoch(1_002)).unwrap(),
                "{path}"
            );
            assert!(
                !store.consume(&peer, path, t_epoch(1_002)).unwrap(),
                "{path}"
            );
        }
        let records = store.list().unwrap();
        assert_eq!(records.len(), 1, "{records:#?}");
        assert!(
            records[0]
                .paths
                .iter()
                .all(|granted| granted.uses_left == 0)
        );
    }

    #[test]
    fn consume_spends_one_path_and_keeps_the_others() {
        let (store, _tmp) = store("grants-consume");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md", "docs/b.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());

        let records = store.list().unwrap();
        assert_eq!(
            records[0].paths,
            [
                GrantedPath {
                    path: "docs/a.md".into(),
                    uses: 1,
                    uses_left: 0,
                },
                GrantedPath {
                    path: "docs/b.md".into(),
                    uses: 1,
                    uses_left: 1,
                },
            ]
        );
        assert!(
            !store
                .is_granted(&peer, "docs/a.md", t_epoch(1_000))
                .unwrap()
        );
        assert!(
            store
                .is_granted(&peer, "docs/b.md", t_epoch(1_000))
                .unwrap()
        );
    }

    #[test]
    fn an_explicit_uses_count_lends_exactly_that_many_fetches() {
        let (store, _tmp) = store("grants-uses");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        let record = store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                3,
                t_epoch(1_000),
            )
            .unwrap();
        assert_eq!(record.paths[0].uses, 3);

        for _ in 0..3 {
            assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());
        }
        assert!(!store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());

        let err = store
            .grant(
                "none",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                0,
                t_epoch(1_000),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one use"), "{err}");
    }

    #[test]
    fn refund_restores_one_use_and_a_refund_after_expiry_restores_nothing() {
        let (store, _tmp) = store("grants-refund");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                Some(Duration::from_secs(10)),
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_001)).unwrap());
        assert!(!store.consume(&peer, "docs/a.md", t_epoch(1_001)).unwrap());

        assert!(store.refund(&peer, "docs/a.md", t_epoch(1_002)).unwrap());

        assert_eq!(store.list().unwrap()[0].paths[0].uses_left, 1);
        assert!(
            !store.refund(&peer, "docs/b.md", t_epoch(1_002)).unwrap(),
            "a path the grant never named takes no refund"
        );
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_003)).unwrap());
        assert!(!store.refund(&peer, "docs/a.md", t_epoch(1_010)).unwrap());
        assert!(store.list().unwrap().is_empty());
        assert!(!store.consume(&peer, "docs/a.md", t_epoch(1_010)).unwrap());
    }

    #[test]
    fn refund_never_raises_uses_above_what_was_granted() {
        let (store, _tmp) = store("grants-refund-bounded");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_001)).unwrap());

        assert!(store.refund(&peer, "docs/a.md", t_epoch(1_002)).unwrap());
        assert!(
            !store.refund(&peer, "docs/a.md", t_epoch(1_002)).unwrap(),
            "a second refund has no consume to pair with"
        );

        let granted = &store.list().unwrap()[0].paths[0];
        assert_eq!(granted.uses, 1);
        assert_eq!(granted.uses_left, 1);
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_003)).unwrap());
        assert!(!store.consume(&peer, "docs/a.md", t_epoch(1_003)).unwrap());
    }

    #[test]
    fn an_exhausted_grant_survives_until_it_expires_so_a_refund_has_somewhere_to_land() {
        let (store, _tmp) = store("grants-exhausted");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());

        let records = store.list().unwrap();
        assert_eq!(records.len(), 1, "{records:#?}");
        assert_eq!(records[0].paths[0].uses_left, 0);
        assert_eq!(store.prune(t_epoch(1_000)).unwrap(), 0);
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.prune(t_epoch(1_000 + 15 * 60)).unwrap(), 1);
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn expired_grants_are_swept_on_open_and_on_every_check() {
        let tmp = TempDir::new("grants-expiry");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        let store = GrantStore::new(&tmp.path, "inst");
        store
            .grant(
                "short",
                &destination,
                &paths(&["docs/a.md"]),
                Some(Duration::from_secs(10)),
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "long",
                &destination,
                &paths(&["docs/b.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        assert!(
            store
                .is_granted(&peer, "docs/a.md", t_epoch(1_009))
                .unwrap()
        );
        assert!(
            !store
                .is_granted(&peer, "docs/a.md", t_epoch(1_010))
                .unwrap(),
            "a grant expires exactly at its stamp"
        );
        let ids: Vec<String> = store.list().unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            ["long"],
            "the check rewrote the file without the expired grant"
        );

        let reopened = GrantStore::open(&tmp.path, "inst", t_epoch(1_000 + 15 * 60)).unwrap();
        assert!(reopened.list().unwrap().is_empty());
        assert!(
            !reopened
                .is_granted(&peer, "docs/b.md", t_epoch(1_000 + 15 * 60))
                .unwrap()
        );
        assert!(
            !reopened
                .consume(&peer, "docs/b.md", t_epoch(1_000 + 15 * 60))
                .unwrap()
        );
    }

    #[test]
    fn prune_drops_expired_grants_and_counts_them_but_keeps_a_spent_one() {
        let (store, _tmp) = store("grants-prune");
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };
        store
            .grant(
                "spent",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "expired",
                &destination,
                &paths(&["docs/b.md"]),
                Some(Duration::from_secs(1)),
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "live",
                &destination,
                &paths(&["docs/c.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).unwrap());

        assert_eq!(store.prune(t_epoch(1_001)).unwrap(), 1);
        assert_eq!(store.prune(t_epoch(1_001)).unwrap(), 0);

        let ids: Vec<String> = store.list().unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["spent", "live"]);
    }

    #[test]
    fn a_newer_grant_line_refuses_the_whole_store() {
        let (store, _tmp) = store("grants-newer");
        let destination = fake_hash(0x2b);
        let record = store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut newer = serde_json::to_value(&record).unwrap();
        newer["version"] = serde_json::json!(GRANT_RECORD_VERSION + 1);
        newer["future_field"] = serde_json::json!(1);
        write_line(&store, &newer);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };

        let err = store
            .is_granted(&peer, "docs/a.md", t_epoch(1_000))
            .unwrap_err()
            .to_string();

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(
            err.contains(&format!("version {}", GRANT_RECORD_VERSION + 1)),
            "{err}"
        );
        assert!(err.contains("upgrade Coyote"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).is_err());
        assert!(store.prune(t_epoch(1_000)).is_err());
        assert!(
            store
                .grant(
                    "more",
                    &destination,
                    &paths(&["docs/b.md"]),
                    None,
                    DEFAULT_GRANT_USES,
                    t_epoch(1_000)
                )
                .is_err()
        );
    }

    #[test]
    fn a_pre_baseline_grant_line_refuses_as_having_no_migration() {
        let (store, _tmp) = store("grants-older");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut older = serde_json::to_value(&record).unwrap();
        older["version"] = serde_json::json!(0);
        write_line(&store, &older);

        let err = store.list().unwrap_err().to_string();

        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("version 0"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(!err.contains("upgrade Coyote"), "{err}");
    }

    #[test]
    fn a_grant_line_without_a_version_refuses_the_whole_store() {
        let (store, _tmp) = store("grants-unversioned");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut unversioned = serde_json::to_value(&record).unwrap();
        unversioned.as_object_mut().unwrap().remove("version");
        write_line(&store, &unversioned);

        let err = format!("{:#}", store.list().unwrap_err());

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn a_grant_with_an_unknown_field_is_refused() {
        let (store, _tmp) = store("grants-unknown-field");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut extra = serde_json::to_value(&record).unwrap();
        extra["note"] = serde_json::json!("hand edited");
        write_line(&store, &extra);
        let err = format!("{:#}", store.list().unwrap_err());
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("is not a grant"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");

        let mut extra = serde_json::to_value(&record).unwrap();
        extra["paths"][0]["note"] = serde_json::json!("hand edited");
        write_line(&store, &extra);
        let err = format!("{:#}", store.list().unwrap_err());
        assert!(err.contains("is not a grant"), "{err}");
    }

    #[test]
    fn a_grant_whose_expiry_is_not_a_timestamp_is_refused() {
        let (store, _tmp) = store("grants-bad-expiry");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut bad = serde_json::to_value(&record).unwrap();
        bad["expires"] = serde_json::json!("tomorrow");
        write_line(&store, &bad);

        let err = store.list().unwrap_err().to_string();

        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("`expires`"), "{err}");
        assert!(err.contains("RFC 3339"), "{err}");
    }

    #[test]
    fn a_grant_line_with_more_uses_left_than_granted_is_refused() {
        let (store, _tmp) = store("grants-surplus-uses");
        let destination = fake_hash(0x2b);
        let record = store
            .grant(
                "req",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let mut surplus = serde_json::to_value(&record).unwrap();
        surplus["paths"][0]["uses_left"] = serde_json::json!(2);
        write_line(&store, &surplus);
        let peer = PeerRef {
            identity: &fake_hash(0x1a),
            destination: &destination,
        };

        let err = store.list().unwrap_err().to_string();

        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("more uses left than were granted"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(
            store
                .is_granted(&peer, "docs/a.md", t_epoch(1_000))
                .is_err()
        );
        assert!(store.consume(&peer, "docs/a.md", t_epoch(1_000)).is_err());
    }

    #[test]
    fn the_writer_refuses_a_record_of_another_version() {
        let (store, _tmp) = store("grants-writer-version");
        let record = GrantRecord {
            version: GRANT_RECORD_VERSION + 1,
            id: "req".into(),
            peer: fake_hash(0x2b),
            paths: vec![GrantedPath {
                path: "docs/a.md".into(),
                uses: 1,
                uses_left: 1,
            }],
            expires: rfc3339_utc(t_epoch(2_000)),
        };

        let err = store.write_all(&[record]).unwrap_err().to_string();

        assert!(err.contains("refusing to store it"), "{err}");
        assert!(!store.path().exists());
    }

    #[test]
    fn blank_lines_are_skipped_and_an_unparsable_line_refuses() {
        let (store, _tmp) = store("grants-blank");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let line = serde_json::to_string(&record).unwrap();
        fs::write(store.path(), format!("\n{line}\n\n")).unwrap();
        assert_eq!(store.list().unwrap(), [record]);

        fs::write(store.path(), format!("{line}\nnot json\n")).unwrap();
        let err = format!("{:#}", store.list().unwrap_err());
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
    }

    const GOLDEN_GRANTS: &str = concat!(
        r#"{"version":1,"id":"req-2","peer":"2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b","paths":[{"path":"src/x.rs","uses":1,"uses_left":1}],"expires":"1970-01-01T00:17:40Z"}"#,
        "\n",
        r#"{"version":1,"id":"req-1","peer":"2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b","paths":[{"path":"docs/c.md","uses":1,"uses_left":1},{"path":"docs/d.md","uses":1,"uses_left":1}],"expires":"1970-01-01T00:31:40Z"}"#,
        "\n",
    );

    /// The bytes on disk, field order and trailing newline included. A new grant goes
    /// last, and one replacing its own id and peer leaves its old place and goes last too.
    #[test]
    fn the_grant_store_writes_these_exact_bytes_and_a_new_grant_goes_last() {
        let (store, _tmp) = store("grants-golden");
        let destination = fake_hash(0x2b);
        store
            .grant(
                "req-1",
                &destination,
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        store
            .grant(
                "req-2",
                &destination,
                &paths(&["src/x.rs"]),
                Some(Duration::from_secs(60)),
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let ids: Vec<String> = store.list().unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["req-1", "req-2"]);

        store
            .grant(
                "req-1",
                &destination,
                &paths(&["docs/c.md", "docs/d.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();

        assert_eq!(fs::read_to_string(store.path()).unwrap(), GOLDEN_GRANTS);
    }

    /// Each line the reader refuses, by the whole text of its refusal.
    #[test]
    fn every_load_refusal_is_pinned_word_for_word() {
        let (store, _tmp) = store("grants-refusal-text");
        let record = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap();
        let path = store.path().display().to_string();
        let remedy = "It is cache: move the file aside to start fresh.";
        type Edit = fn(&mut serde_json::Value);
        let edits: [(Edit, String); 6] = [
            (
                |line| {
                    line.as_object_mut().unwrap().remove("version");
                },
                format!(
                    "Mesh grant store '{path}' line 1 has no readable `version` field, so its shape is unknown; this Coyote writes version 1. {remedy}"
                ),
            ),
            (
                |line| line["version"] = serde_json::json!(2),
                format!(
                    "Mesh grant store '{path}' line 1 is version 2 but this Coyote writes version 1. A newer Coyote wrote it: upgrade Coyote to read it. {remedy}"
                ),
            ),
            (
                |line| line["version"] = serde_json::json!(0),
                format!(
                    "Mesh grant store '{path}' line 1 is version 0 but this Coyote writes version 1. It predates this layout and no migration exists for versions before 1. {remedy}"
                ),
            ),
            (
                |line| line["note"] = serde_json::json!("hand edited"),
                format!("Mesh grant store '{path}' line 1 is not a grant. {remedy}"),
            ),
            (
                |line| line["expires"] = serde_json::json!("tomorrow"),
                format!(
                    "Mesh grant store '{path}' line 1 has an `expires` that is not an RFC 3339 timestamp. {remedy}"
                ),
            ),
            (
                |line| line["paths"][0]["uses_left"] = serde_json::json!(2),
                format!(
                    "Mesh grant store '{path}' line 1 has a path with more uses left than were granted. {remedy}"
                ),
            ),
        ];
        for (edit, expected) in edits {
            let mut line = serde_json::to_value(&record).unwrap();
            edit(&mut line);
            write_line(&store, &line);
            assert_eq!(store.list().unwrap_err().to_string(), expected);
        }

        fs::remove_file(store.path()).unwrap();
        fs::create_dir(store.path()).unwrap();
        assert_eq!(
            store.list().unwrap_err().to_string(),
            format!("Failed to read mesh grant store '{path}'")
        );
    }

    #[test]
    fn the_writer_refusal_is_pinned_word_for_word() {
        let (store, _tmp) = store("grants-writer-text");
        let record = GrantRecord {
            version: GRANT_RECORD_VERSION + 1,
            id: "req".into(),
            peer: fake_hash(0x2b),
            paths: vec![GrantedPath {
                path: "docs/a.md".into(),
                uses: 1,
                uses_left: 1,
            }],
            expires: rfc3339_utc(t_epoch(2_000)),
        };

        let err = store.write_all(&[record]).unwrap_err().to_string();

        assert_eq!(
            err,
            "A grant record is version 2 but this Coyote writes version 1; refusing to store it."
        );
    }

    #[test]
    fn a_lock_that_cannot_be_opened_is_named() {
        let (store, _tmp) = store("grants-lock-open");
        let lock_path = store.path().with_added_extension("lock");
        fs::create_dir_all(&lock_path).unwrap();

        let err = store
            .grant(
                "req",
                &fake_hash(0x2b),
                &paths(&["docs/a.md"]),
                None,
                DEFAULT_GRANT_USES,
                t_epoch(1_000),
            )
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            format!(
                "Failed to open the lock of the mesh grant store '{}'",
                lock_path.display()
            )
        );
    }

    /// Every argument `grant` refuses, by the whole text, each one refused while every
    /// argument checked after it is bad too, so the order of the checks is pinned.
    fn grant_refusals(store: &GrantStore) -> Vec<String> {
        let good = fake_hash(0x2b);
        let cases: [(&str, &str, Vec<String>, Option<Duration>); 5] = [
            ("req 1", "bob", Vec::new(), Some(Duration::MAX)),
            ("req", "bob", Vec::new(), Some(Duration::MAX)),
            ("req", &good, Vec::new(), Some(Duration::MAX)),
            (
                "req",
                &good,
                paths(&["docs/a.md", "../x"]),
                Some(Duration::MAX),
            ),
            ("req", &good, paths(&["docs/a.md"]), Some(Duration::MAX)),
        ];
        cases
            .into_iter()
            .map(|(id, peer, paths, ttl)| {
                store
                    .grant(id, peer, &paths, ttl, DEFAULT_GRANT_USES, t_epoch(1_000))
                    .unwrap_err()
                    .to_string()
            })
            .collect()
    }

    const GRANT_REFUSALS: [&str; 5] = [
        "A grant answers an access request by its id, 1 to 64 characters from `[0-9A-Za-z_.:-]`; refusing to store one under any other id.",
        "A grant names its session by a 32-hex session address; refusing to store it.",
        "A grant covers between 1 and 16 paths, not 0; refusing to store it.",
        "Granted path 2 of 2 is not a wire path",
        "A grant's expiry lies beyond what a timestamp can hold; refusing to store it.",
    ];

    /// A refused grant is refused before the lock: it creates no directory, and it does
    /// not wait on a lock another process holds.
    #[test]
    fn grant_refuses_its_arguments_word_for_word_before_taking_the_lock() {
        let (store, tmp) = store("grants-refused-before-lock");

        assert_eq!(grant_refusals(&store), GRANT_REFUSALS);
        assert!(!mesh_cache_dir(&tmp.path).exists());

        let store = std::sync::Arc::new(store);
        let held = lock_waits::hold_file_lock(store.path());
        let (sent, refusals) = std::sync::mpsc::channel();
        let refuser = std::thread::spawn({
            let store = std::sync::Arc::clone(&store);
            move || sent.send(grant_refusals(&store)).unwrap()
        });
        let refused = refusals.recv_timeout(Duration::from_secs(10));
        drop(held);
        refuser.join().unwrap();

        assert_eq!(
            refused.expect("a refused grant waited on the lock"),
            GRANT_REFUSALS
        );
        assert!(!store.path().exists());
    }

    /// A bad line is found by a reader that already holds the lock, so a check on a
    /// corrupt store waits for the holder before it refuses.
    #[test]
    fn a_check_on_a_corrupt_store_waits_for_the_lock_before_refusing() {
        let (store, _tmp) = store("grants-corrupt-under-lock");
        let destination = fake_hash(0x2b);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "not json\n").unwrap();
        let store = std::sync::Arc::new(store);
        let lock_path = store.path().with_added_extension("lock");
        let held = lock_waits::hold_file_lock(store.path());
        let since = lock_waits::arrivals_on(&lock_path);
        let (sent, checked) = std::sync::mpsc::channel();
        let checker = std::thread::spawn({
            let store = std::sync::Arc::clone(&store);
            move || {
                let peer = PeerRef {
                    identity: &destination,
                    destination: &destination,
                };
                sent.send(store.consume(&peer, "docs/a.md", t_epoch(1_000)))
                    .unwrap();
            }
        });

        lock_waits::wait_for_a_writer_on(&lock_path, since, Duration::from_secs(10));
        let early = checked.recv_timeout(Duration::from_millis(300));
        let waiting = early.is_err();
        drop(held);
        let err = early
            .or_else(|_| checked.recv_timeout(Duration::from_secs(10)))
            .expect("the check returns once the holder lets go")
            .unwrap_err()
            .to_string();
        checker.join().unwrap();

        assert!(waiting, "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
    }

    /// A grant waits on the file lock for as long as another process holds it, well
    /// past the bounded wait other stores give up after, and lands once it is let go.
    #[test]
    fn a_grant_waits_on_the_file_lock_without_a_bound() {
        let (store, _tmp) = store("grants-unbounded-lock-wait");
        let store = std::sync::Arc::new(store);
        let held = lock_waits::hold_file_lock(store.path());
        let writer = std::thread::spawn({
            let store = std::sync::Arc::clone(&store);
            move || {
                store.grant(
                    "req",
                    &fake_hash(0x2b),
                    &paths(&["docs/a.md"]),
                    None,
                    DEFAULT_GRANT_USES,
                    t_epoch(1_000),
                )
            }
        });

        std::thread::sleep(lock_waits::WELL_PAST_ANY_BOUNDED_WAIT);
        let waiting = !writer.is_finished();
        drop(held);
        let granted = writer.join().unwrap().unwrap();

        assert!(waiting);
        assert_eq!(store.list().unwrap(), [granted]);
    }

    /// The data file is the temp file renamed into place, so its `0o600` under umask 0
    /// is the temp's create mode; a file left `0o644` by hand is replaced the same way.
    /// The directory and the lock file are created owner-only too.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_data_file_directory_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        let _umask = crate::testing::UmaskGuard::zero();
        let (store, _tmp) = store("grants-modes");
        let dir = store.path().parent().unwrap().to_path_buf();
        let lock_path = store.path().with_added_extension("lock");
        let grant = |id: &str| {
            store
                .grant(
                    id,
                    &fake_hash(0x2b),
                    &paths(&["docs/a.md"]),
                    None,
                    DEFAULT_GRANT_USES,
                    t_epoch(1_000),
                )
                .unwrap();
        };
        assert!(!dir.exists());

        grant("req-1");

        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&lock_path), 0o600);
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        grant("req-2");
        assert_eq!(mode(store.path()), 0o600, "after a rewrite");
        assert_eq!(
            siblings_of(store.path()),
            ["grants-inst.jsonl", "grants-inst.jsonl.lock"],
            "the atomic write leaves no temp file behind"
        );
    }
}
