//! The invites this session replied to with `.mesh connect` whose inviter has not yet
//! accepted the reply code, in `<cache_dir>/mesh/connects.jsonl`, one row per inviting
//! session. The reply code is not kept: `.mesh connect` with the same invite code shows
//! it again. A row clears once that session answers a request from this node, or when
//! it, or its user, is untrusted or blocked.

use crate::mesh::invites::InviteScope;
use crate::mesh::jsonl::{JsonlStore, KeyedRecord, LockWait, StoreOptions, StoreRecord};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::trust::DiskStamp;
use crate::mesh::{Rfc3339, canonical_hash, mesh_cache_dir, redact_hashes};

use anyhow::{Result, bail};
use log::warn;
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const CONNECT_RECORD_VERSION: u64 = 1;

/// One line of `connects.jsonl`. It rejects fields it does not know, so any change to the
/// layout bumps `CONNECT_RECORD_VERSION` and a reader refuses the whole file on a version
/// it does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConnectRecord {
    pub version: u64,
    /// The inviting session's address, lower hex.
    pub destination: String,
    /// The inviter's user ID: always for a user invite, for a session invite only when
    /// its session had been seen.
    pub identity: Option<String>,
    pub scope: InviteScope,
    pub created: Rfc3339,
}

const CONNECT_STORE: Store = Store {
    store: "pending connections",
    record: "pending connection",
    version: CONNECT_RECORD_VERSION,
    remedy: Remedy::UserFile(
        "is your list of invites you replied to that the inviter has not accepted yet, and a fresh one has none",
    ),
};

const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

fn is_canonical(hash: &str) -> bool {
    canonical_hash(hash).as_deref() == Some(hash)
}

impl StoreRecord for ConnectRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = CONNECT_STORE;

    fn stamp(&self) -> (&'static str, &str) {
        ("created", self.created.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.created.time()
    }

    fn validate(&self) -> Result<()> {
        if self.version != CONNECT_RECORD_VERSION {
            bail!(
                "A pending connection is version {} but this Coyote writes version {CONNECT_RECORD_VERSION}; refusing to save it.",
                self.version
            );
        }
        if self.created.time().is_none() {
            bail!(
                "The `created` of a pending connection is not an RFC 3339 timestamp; refusing to save it."
            );
        }
        if let Some(reason) = self.refuse_loaded() {
            bail!("A pending connection {reason}; refusing to save it.");
        }
        Ok(())
    }

    fn refuse_loaded(&self) -> Option<&'static str> {
        if !is_canonical(&self.destination) {
            Some("has a `destination` that is not 32 lowercase hex characters")
        } else if self
            .identity
            .as_deref()
            .is_some_and(|identity| !is_canonical(identity))
        {
            Some("has an `identity` that is not 32 lowercase hex characters")
        } else {
            None
        }
    }
}

impl KeyedRecord for ConnectRecord {
    fn id(&self) -> &str {
        &self.destination
    }
}

fn connects_path(cache_dir: &Path) -> PathBuf {
    mesh_cache_dir(cache_dir).join("connects.jsonl")
}

pub(crate) struct ConnectStore {
    file: JsonlStore<ConnectRecord>,
}

impl ConnectStore {
    pub(crate) fn new(cache_dir: &Path) -> Self {
        Self {
            file: JsonlStore::new(connects_path(cache_dir), STORE_OPTIONS),
        }
    }

    /// Files `record` in place of any row for the same session.
    pub(crate) fn record(&self, record: ConnectRecord) -> Result<()> {
        self.file.upsert_with(record, |_| {})
    }

    pub(crate) fn list(&self) -> Result<Vec<ConnectRecord>> {
        self.file.list()
    }

    /// Drops every row whose session or user is `hash`, every one of a user's sessions
    /// included; `true` when one was there. A missing file is left uncreated. An answer
    /// from the session, an untrust and a block all end the wait the same way.
    pub(crate) fn forget(&self, hash: &str) -> Result<bool> {
        let removed = self.file.remove_where(|record| {
            record.destination.eq_ignore_ascii_case(hash)
                || record
                    .identity
                    .as_deref()
                    .is_some_and(|identity| identity.eq_ignore_ascii_case(hash))
        })?;
        Ok(removed > 0)
    }
}

type Cached = (Option<DiskStamp>, HashMap<String, ConnectRecord>);

/// The pending connections as this process last read them, by session. Every look costs
/// one `fs::metadata`; the file is read again only when its stamp moved or was taken too
/// close to its mtime to be trusted, so a row another session wrote or removed shows up
/// on the next look. A read that fails keeps the rows read last and leaves the stamp
/// where it was, so the next look reads again.
pub(crate) struct PendingConnects {
    cache_dir: PathBuf,
    store: ConnectStore,
    cache: Mutex<Cached>,
}

impl PendingConnects {
    pub(crate) fn load(cache_dir: &Path) -> Self {
        let pending = Self {
            cache_dir: cache_dir.to_path_buf(),
            store: ConnectStore::new(cache_dir),
            cache: Mutex::new((None, HashMap::new())),
        };
        drop(pending.fresh());
        pending
    }

    fn fresh(&self) -> MutexGuard<'_, Cached> {
        let mut cache = self.cache.lock();
        let stamp = fs::metadata(connects_path(&self.cache_dir))
            .ok()
            .and_then(|metadata| DiskStamp::of(&metadata, SystemTime::now()));
        let unchanged = match (stamp, cache.0) {
            (Some(stamp), Some(known)) => known.settled() && stamp.same_file(&known),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return cache;
        }
        match self.store.list() {
            Ok(records) => {
                cache.1 = records
                    .into_iter()
                    .map(|record| (record.destination.clone(), record))
                    .collect();
                cache.0 = stamp;
            }
            Err(err) => warn!(
                "Failed to read the mesh list of pending connections: {}",
                redact_hashes(&format!("{err:#}"))
            ),
        }
        cache
    }

    pub(crate) fn get(&self, destination: &str) -> Option<ConnectRecord> {
        self.fresh().1.get(destination).cloned()
    }

    pub(crate) fn all(&self) -> HashMap<String, ConnectRecord> {
        self.fresh().1.clone()
    }

    /// The session `destination` answered a request: its row, if it has one, is spent.
    /// Only a session with a row costs a write.
    pub(crate) fn on_answered(&self, destination: &str) {
        if !self.fresh().1.contains_key(destination) {
            return;
        }
        if let Err(err) = self.store.forget(destination) {
            warn!(
                "Failed to clear an answered session from the mesh list of pending connections: {}",
                redact_hashes(&format!("{err:#}"))
            );
        }
        drop(self.fresh());
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{TempDir, t_epoch};
    use super::*;

    fn row(destination: &str, identity: Option<&str>) -> ConnectRecord {
        ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: destination.to_string(),
            identity: identity.map(str::to_string),
            scope: InviteScope::Session,
            created: Rfc3339::at(t_epoch(1_000)),
        }
    }

    fn destinations(store: &ConnectStore) -> Vec<String> {
        let mut found: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|record| record.destination)
            .collect();
        found.sort();
        found
    }

    /// Dates the file far enough back that a stamp taken afterwards is settled.
    fn set_mtime(path: &Path, modified: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn an_answer_clears_the_row_from_the_file_a_fresh_store_reads() {
        let tmp = TempDir::new("connects-answered-fresh");
        let pending = PendingConnects::load(&tmp.path);
        let writer = ConnectStore::new(&tmp.path);
        writer.record(row(&"aa".repeat(16), None)).unwrap();
        writer.record(row(&"bb".repeat(16), None)).unwrap();

        pending.on_answered(&"aa".repeat(16));

        assert_eq!(
            destinations(&ConnectStore::new(&tmp.path)),
            ["bb".repeat(16)]
        );
    }

    #[test]
    fn a_second_connect_to_the_same_session_replaces_its_row() {
        let tmp = TempDir::new("connects-replace");
        let store = ConnectStore::new(&tmp.path);
        store.record(row(&"aa".repeat(16), None)).unwrap();
        let mut again = row(&"aa".repeat(16), Some(&"bb".repeat(16)));
        again.scope = InviteScope::User;
        store.record(again.clone()).unwrap();

        assert_eq!(store.list().unwrap(), [again]);
    }

    #[test]
    fn a_row_with_a_malformed_hash_is_refused_before_it_is_written() {
        let tmp = TempDir::new("connects-refuse");
        let store = ConnectStore::new(&tmp.path);

        let err = store.record(row("ABC", None)).unwrap_err();

        assert!(err.to_string().contains("`destination`"), "{err:#}");
        assert!(!connects_path(&tmp.path).exists());
    }

    /// Lookups by session address are exact, so only the lowercase spelling may be stored.
    #[test]
    fn a_row_with_an_uppercase_hash_is_refused_before_it_is_written() {
        let tmp = TempDir::new("connects-uppercase");
        let store = ConnectStore::new(&tmp.path);

        let err = store.record(row(&"AA".repeat(16), None)).unwrap_err();
        assert!(err.to_string().contains("`destination`"), "{err:#}");
        let err = store
            .record(row(&"aa".repeat(16), Some(&"BB".repeat(16))))
            .unwrap_err();
        assert!(err.to_string().contains("`identity`"), "{err:#}");
        assert!(!connects_path(&tmp.path).exists());
    }

    #[test]
    fn the_cache_sees_a_row_another_store_writes_and_one_another_caller_forgets() {
        let tmp = TempDir::new("connects-reload");
        let pending = PendingConnects::load(&tmp.path);
        let destination = "aa".repeat(16);
        assert_eq!(pending.get(&destination), None);

        ConnectStore::new(&tmp.path)
            .record(row(&destination, None))
            .unwrap();
        assert_eq!(pending.get(&destination), Some(row(&destination, None)));

        assert!(ConnectStore::new(&tmp.path).forget(&destination).unwrap());
        assert_eq!(pending.get(&destination), None);
    }

    #[test]
    fn a_settled_stamp_skips_the_read_until_the_mtime_moves() {
        let tmp = TempDir::new("connects-settled");
        let path = connects_path(&tmp.path);
        let (old, new) = ("aa".repeat(16), "bb".repeat(16));
        ConnectStore::new(&tmp.path)
            .record(row(&old, None))
            .unwrap();
        set_mtime(&path, t_epoch(1_000_000));
        let pending = PendingConnects::load(&tmp.path);
        assert!(pending.get(&old).is_some());

        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace(&old, &new)).unwrap();
        set_mtime(&path, t_epoch(1_000_000));
        assert!(pending.get(&old).is_some());
        assert_eq!(pending.get(&new), None);

        set_mtime(&path, t_epoch(2_000_000));
        assert_eq!(pending.get(&old), None);
        assert_eq!(pending.get(&new), Some(row(&new, None)));
    }

    #[test]
    fn a_failed_read_keeps_the_rows_and_the_next_look_reads_again() {
        let tmp = TempDir::new("connects-failed-read");
        let path = connects_path(&tmp.path);
        let store = ConnectStore::new(&tmp.path);
        let (old, new) = ("aa".repeat(16), "bb".repeat(16));
        store.record(row(&old, None)).unwrap();
        set_mtime(&path, t_epoch(1_000_000));
        let pending = PendingConnects::load(&tmp.path);
        assert!(pending.get(&old).is_some());

        assert!(store.forget(&old).unwrap());
        store.record(row(&new, None)).unwrap();
        let fixed = fs::read_to_string(&path).unwrap();
        let corrupt = fixed.replace("\"version\":1", "\"version\":9");
        assert_ne!(corrupt, fixed);
        fs::write(&path, &corrupt).unwrap();
        set_mtime(&path, t_epoch(2_000_000));
        for _ in 0..2 {
            assert!(pending.get(&old).is_some());
            assert_eq!(pending.get(&new), None);
        }

        fs::write(&path, &fixed).unwrap();
        set_mtime(&path, t_epoch(2_000_000));
        assert_eq!(pending.get(&old), None);
        assert_eq!(pending.get(&new), Some(row(&new, None)));
    }

    #[test]
    fn an_answer_from_a_session_with_no_row_writes_nothing() {
        let tmp = TempDir::new("connects-no-row");
        let pending = PendingConnects::load(&tmp.path);

        pending.on_answered(&"aa".repeat(16));
        assert!(!connects_path(&tmp.path).exists());

        ConnectStore::new(&tmp.path)
            .record(row(&"bb".repeat(16), None))
            .unwrap();
        let before = fs::metadata(connects_path(&tmp.path)).unwrap();
        pending.on_answered(&"aa".repeat(16));
        let after = fs::metadata(connects_path(&tmp.path)).unwrap();

        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(before.len(), after.len());
        assert!(pending.get(&"bb".repeat(16)).is_some());
    }

    #[test]
    fn an_answer_from_a_session_with_a_row_clears_it_and_keeps_the_rest() {
        let tmp = TempDir::new("connects-answered");
        let store = ConnectStore::new(&tmp.path);
        store.record(row(&"aa".repeat(16), None)).unwrap();
        store.record(row(&"bb".repeat(16), None)).unwrap();
        let pending = PendingConnects::load(&tmp.path);

        pending.on_answered(&"aa".repeat(16));

        assert_eq!(destinations(&store), ["bb".repeat(16)]);
        assert_eq!(pending.get(&"aa".repeat(16)), None);
    }

    #[test]
    fn forgetting_a_user_drops_each_of_their_rows_and_a_session_drops_its_own() {
        let tmp = TempDir::new("connects-forget");
        let store = ConnectStore::new(&tmp.path);
        let user = "11".repeat(16);
        store.record(row(&"aa".repeat(16), Some(&user))).unwrap();
        store.record(row(&"bb".repeat(16), Some(&user))).unwrap();
        store
            .record(row(&"cc".repeat(16), Some(&"22".repeat(16))))
            .unwrap();
        store.record(row(&"dd".repeat(16), None)).unwrap();

        assert!(ConnectStore::new(&tmp.path).forget(&user).unwrap());
        assert_eq!(destinations(&store), ["cc".repeat(16), "dd".repeat(16)]);

        assert!(
            ConnectStore::new(&tmp.path)
                .forget(&"DD".repeat(16))
                .unwrap()
        );
        assert_eq!(destinations(&store), ["cc".repeat(16)]);

        assert!(
            !ConnectStore::new(&tmp.path)
                .forget(&"ee".repeat(16))
                .unwrap()
        );
        assert_eq!(destinations(&store), ["cc".repeat(16)]);
    }

    #[test]
    fn forgetting_with_no_file_creates_none() {
        let tmp = TempDir::new("connects-forget-none");

        assert!(
            !ConnectStore::new(&tmp.path)
                .forget(&"aa".repeat(16))
                .unwrap()
        );
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }
}
