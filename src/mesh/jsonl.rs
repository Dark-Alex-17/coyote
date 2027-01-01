//! A store kept as one JSON record per line, in the order its owner writes them, refused
//! whole on the first line that is not a record of this build's version. Every read
//! parses the whole file: a partial list would drop a record silently.

use crate::mesh::identity::create_private_dir;
use crate::mesh::lock::{LockFileFailure, LockWaitKind, open_and_lock};
use crate::mesh::parse_rfc3339;
use crate::mesh::schema::{Store, VersionProbe};
use crate::mesh::write_atomically;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{self, File};
use std::io;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::time::SystemTime;

/// One line of a `JsonlStore`.
pub(crate) trait StoreRecord: Serialize + DeserializeOwned {
    const NAMES: Store;
    const VERSION: u64 = Self::NAMES.version;
    /// What a record that fails to serialize is called, "Failed to serialize a mesh {}".
    const SERIALIZE_NOUN: &'static str = Self::NAMES.record;
    /// The article before the timestamp field's name in a refusal, "has a `{field}`".
    const STAMP_ARTICLE: &'static str = "a";

    /// The timestamp field's name and its text. A record whose time does not parse is
    /// refused on read rather than read as never expiring.
    fn stamp(&self) -> (&'static str, &str);

    /// The time `stamp` names, `None` when its text is not RFC 3339.
    fn stamp_time(&self) -> Option<SystemTime> {
        parse_rfc3339(self.stamp().1)
    }

    /// The refusals a write makes before the record reaches the file.
    fn validate(&self) -> Result<()>;

    /// Why a record that parsed and has a readable stamp is still refused on read, as
    /// the predicate of "Mesh {store} '<path>' line N {reason}"; `None` accepts it.
    fn refuse_loaded(&self) -> Option<&'static str> {
        None
    }
}

/// A record found by an id of its own, as `get`, `remove` and `upsert_with` look it up.
pub(crate) trait KeyedRecord: StoreRecord {
    fn id(&self) -> &str;
}

/// How a mutation waits on `<path>.lock` while another process holds it.
#[derive(Clone, Copy)]
pub(crate) enum LockWait {
    Blocking,
}

#[derive(Clone, Copy)]
pub(crate) struct StoreOptions {
    pub lock_wait: LockWait,
}

pub(crate) struct JsonlStore<R> {
    path: PathBuf,
    /// Orders the read-modify-write of every mutation within this process; the file
    /// lock does the same across processes.
    write_lock: Mutex<()>,
    options: StoreOptions,
    record: PhantomData<fn() -> R>,
}

impl<R: StoreRecord> JsonlStore<R> {
    pub(crate) fn new(path: PathBuf, options: StoreOptions) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
            options,
            record: PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Every record, in file order, read without taking any lock.
    pub(crate) fn list(&self) -> Result<Vec<R>> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "Failed to read mesh {} '{}'",
                        R::NAMES.store,
                        self.path.display()
                    )
                });
            }
        };
        let mut records = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let line_number = index + 1;
            // The version is read on its own first so a record from a newer Coyote is
            // named as such rather than failing on whatever field the newer layout added.
            let probe: VersionProbe = serde_json::from_str(line)
                .with_context(|| R::NAMES.unversioned_refusal(&self.path, Some(line_number)))?;
            if probe.version != R::VERSION {
                bail!(R::NAMES.version_refusal(&self.path, Some(line_number), probe.version));
            }
            // Unlike `Store::malformed_context`, this text has never named the version.
            let record: R = serde_json::from_str(line).with_context(|| {
                format!(
                    "Mesh {} '{}' line {} is not a {}. {}",
                    R::NAMES.store,
                    self.path.display(),
                    line_number,
                    R::NAMES.record,
                    R::NAMES.remedy.sentence()
                )
            })?;
            if record.stamp_time().is_none() {
                let (field, _) = record.stamp();
                bail!(
                    "Mesh {} '{}' line {} has {} `{field}` that is not an RFC 3339 timestamp. {}",
                    R::NAMES.store,
                    self.path.display(),
                    line_number,
                    R::STAMP_ARTICLE,
                    R::NAMES.remedy.sentence()
                );
            }
            if let Some(reason) = record.refuse_loaded() {
                bail!(
                    "Mesh {} '{}' line {} {reason}. {}",
                    R::NAMES.store,
                    self.path.display(),
                    line_number,
                    R::NAMES.remedy.sentence()
                );
            }
            records.push(record);
        }
        Ok(records)
    }

    /// Replaces the file with `records`. The caller holds the store's locks, or is a
    /// test planting a file.
    pub(crate) fn write_all(&self, records: &[R]) -> Result<()> {
        let mut text = String::new();
        for record in records {
            text.push_str(
                &serde_json::to_string(record)
                    .with_context(|| format!("Failed to serialize a mesh {}", R::SERIALIZE_NOUN))?,
            );
            text.push('\n');
        }
        write_atomically(&self.path, text.as_bytes())
    }

    /// Runs `mutate` on the records with both locks held, the in-process one first;
    /// `mutate` writes them back when it changes them. Taking the file lock creates the
    /// directory and `<path>.lock`.
    pub(crate) fn with_locked<T>(&self, mutate: impl FnOnce(Vec<R>) -> Result<T>) -> Result<T> {
        let _guard = self.write_lock.lock();
        let _file_lock = self.file_lock()?;
        mutate(self.list()?)
    }

    /// `with_locked`, or `None` without locking when there is no file: a store that does
    /// not exist has nothing to change, and locking it would create its directory.
    pub(crate) fn with_locked_if_exists<T>(
        &self,
        mutate: impl FnOnce(Vec<R>) -> Result<T>,
    ) -> Result<Option<T>> {
        if !self.path.exists() {
            return Ok(None);
        }
        self.with_locked(mutate).map(Some)
    }

    /// Drops every record `drop` picks and returns how many went. The file is rewritten
    /// only when one did, and a missing file is left uncreated.
    pub(crate) fn remove_where(&self, drop: impl Fn(&R) -> bool) -> Result<usize> {
        let removed = self.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| !drop(record));
            let removed = before - records.len();
            if removed > 0 {
                self.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// An exclusive lock on `<path>.lock`, held until the returned `File` drops. Every
    /// Coyote process of one identity shares the cache directory, and the write renames
    /// over the file itself, so the lock lives on a sibling that is never replaced. The
    /// lock file, like the data file, is created 0600 on unix, in a directory created
    /// owner-only, and there a symlinked lock file is refused.
    fn file_lock(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            create_private_dir(parent)?;
        }
        let lock_path = self.path.with_added_extension("lock");
        #[cfg(test)]
        lock_waits::arrive(&lock_path);
        let wait = match self.options.lock_wait {
            LockWait::Blocking => LockWaitKind::Blocking,
        };
        let lock_err = match open_and_lock(&lock_path, wait) {
            Ok(file) => return Ok(file),
            Err(LockFileFailure::Open(err)) => {
                return Err(err).with_context(|| {
                    format!(
                        "Failed to open the lock of the mesh {} '{}'",
                        R::NAMES.store,
                        lock_path.display()
                    )
                });
            }
            Err(LockFileFailure::Refused(err)) => return Err(err),
            Err(LockFileFailure::Lock(err)) => err,
            Err(LockFileFailure::Held(_)) => io::ErrorKind::WouldBlock.into(),
        };
        Err(lock_err).with_context(|| {
            format!(
                "Failed to lock mesh {} lock '{}'",
                R::NAMES.store,
                lock_path.display()
            )
        })
    }
}

impl<R: KeyedRecord> JsonlStore<R> {
    /// The record with `id`, read without taking any lock.
    pub(crate) fn get(&self, id: &str) -> Result<Option<R>> {
        Ok(self.list()?.into_iter().find(|record| record.id() == id))
    }

    /// `true` when a record with `id` was there to remove.
    pub(crate) fn remove(&self, id: &str) -> Result<bool> {
        Ok(self.remove_where(|record| record.id() == id)? > 0)
    }

    /// Validates `record` before taking any lock, then files it in place of the record
    /// with its id or else at the head, lets `settle` trim the result, and writes it.
    pub(crate) fn upsert_with(&self, record: R, settle: impl FnOnce(&mut Vec<R>)) -> Result<()> {
        record.validate()?;
        self.with_locked(|mut records| {
            match records
                .iter_mut()
                .find(|existing| existing.id() == record.id())
            {
                Some(existing) => *existing = record,
                None => records.insert(0, record),
            }
            settle(&mut records);
            self.write_all(&records)
        })
    }
}

/// How many writers have ever entered `file_lock` for each lock file, counted just before
/// they open and take the lock, so a test can tell a writer about to wait on the lock from
/// one that has not got there yet. Arrivals are never forgotten: a writer that took the
/// lock and let it go before the test looked still counts, and every test store has a
/// lock path of its own under its own temp directory.
#[cfg(test)]
pub(crate) mod lock_waits {
    use crate::utils::fs::EXCLUSIVE_LOCK_WAIT;

    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::fs::{self, File, OpenOptions};
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};

    /// Longer than any bounded wait a mesh store gives up after, so a writer still
    /// waiting this long is waiting without a bound.
    pub(crate) const WELL_PAST_ANY_BOUNDED_WAIT: Duration =
        EXCLUSIVE_LOCK_WAIT.saturating_add(Duration::from_secs(1));

    static ARRIVED: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

    pub(super) fn arrive(lock_path: &Path) {
        *ARRIVED.lock().entry(lock_path.to_path_buf()).or_default() += 1;
    }

    pub(crate) fn arrivals_on(lock_path: &Path) -> usize {
        ARRIVED.lock().get(lock_path).copied().unwrap_or(0)
    }

    /// Returns once more than `since` writers have entered `file_lock` for `lock_path` and
    /// are about to open and take it, counting ones that have already let it go, panicking
    /// if that has not happened within `within`. Pass the `arrivals_on` count taken before
    /// starting a writer to wait for that writer only.
    pub(crate) fn wait_for_a_writer_on(lock_path: &Path, since: usize, within: Duration) {
        let deadline = Instant::now() + within;
        while arrivals_on(lock_path) <= since {
            assert!(
                Instant::now() < deadline,
                "no writer reached the file lock '{}' within {within:?}",
                lock_path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Locks `<store_path>.lock` as another process would, until the returned file is
    /// unlocked or dropped.
    pub(crate) fn hold_file_lock(store_path: &Path) -> File {
        let lock_path = store_path.with_added_extension("lock");
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.lock().unwrap();
        held
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::pending::{
        CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy,
    };
    use crate::mesh::test_support::{TempDir, t_epoch};
    use crate::mesh::{Rfc3339, hex_lower};
    use std::sync::Arc;
    use std::time::Duration;

    fn store(tmp: &TempDir) -> JsonlStore<PendingRecord> {
        JsonlStore::new(
            tmp.path.join("mesh").join("pending-inst.jsonl"),
            StoreOptions {
                lock_wait: LockWait::Blocking,
            },
        )
    }

    fn record(id: &str) -> PendingRecord {
        PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: id.to_string(),
            peer_destination: hex_lower(&[0xab; 16]),
            peer_identity: hex_lower(&[0xcd; 16]),
            thread: id.to_string(),
            question: format!("question {id}"),
            sent_at: Rfc3339::at(t_epoch(1_000)),
            timeout_at: Rfc3339::at(t_epoch(2_000)),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            sent_by: SentBy::Human,
            profile: None,
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_lock_file_and_a_directory_it_creates_are_owner_only_under_any_umask() {
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("jsonl-lock-mode");
        let store = store(&tmp);

        drop(store.file_lock().unwrap());

        assert_eq!(mode_of(&store.path().with_added_extension("lock")), 0o600);
        assert_eq!(mode_of(store.path().parent().unwrap()), 0o700);
    }

    /// Nothing is chmod'ed: a directory that already exists keeps its mode through a
    /// lock and a write.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn an_existing_directory_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("jsonl-existing-dir-mode");
        let store = store(&tmp);
        let dir = store.path().parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();

        store
            .with_locked(|records| store.write_all(&records))
            .unwrap();

        assert_eq!(mode_of(dir), 0o755);
        assert_eq!(mode_of(store.path()), 0o600);
    }

    /// Reading or locking a store leaves a file left 0644 as it is; the next write
    /// replaces it with a 0600 one.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_0644_data_file_keeps_its_mode_until_the_next_write_makes_it_0600() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("jsonl-existing-file-mode");
        let store = store(&tmp);
        store.write_all(&[]).unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();

        assert!(store.list().unwrap().is_empty());
        drop(store.file_lock().unwrap());
        assert_eq!(mode_of(store.path()), 0o644, "after a read and a lock");

        store.write_all(&[]).unwrap();
        assert_eq!(mode_of(store.path()), 0o600, "after a write");
    }

    #[test]
    fn remove_where_with_no_file_removes_nothing_and_creates_nothing() {
        let tmp = TempDir::new("jsonl-remove-where-missing");
        let store = store(&tmp);

        assert_eq!(store.remove_where(|_| true).unwrap(), 0);

        assert!(!store.path().exists());
        assert!(!store.path().with_added_extension("lock").exists());
        assert!(!store.path().parent().unwrap().exists());
    }

    #[test]
    fn remove_where_drops_the_matching_rows_and_counts_them() {
        let tmp = TempDir::new("jsonl-remove-where-count");
        let store = store(&tmp);
        store
            .write_all(&[record("a"), record("b"), record("c")])
            .unwrap();

        assert_eq!(store.remove_where(|record| record.id != "b").unwrap(), 2);

        assert_eq!(store.list().unwrap(), [record("b")]);
    }

    /// A write renames a fresh 0600 file in, so a file left 0644 shows it was not
    /// rewritten.
    #[cfg(unix)]
    #[test]
    fn remove_where_matching_nothing_leaves_the_file_unwritten() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("jsonl-remove-where-none");
        let store = store(&tmp);
        store.write_all(&[record("a"), record("b")]).unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(store.remove_where(|record| record.id == "z").unwrap(), 0);

        assert_eq!(mode_of(store.path()), 0o644);
        assert_eq!(store.list().unwrap(), [record("a"), record("b")]);
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_refuses_a_symlinked_lock_file() {
        let tmp = TempDir::new("jsonl-lock-symlink");
        let store = store(&tmp);
        let target = tmp.path.join("elsewhere.lock");
        let lock_path = store.path().with_added_extension("lock");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();

        let err = store.file_lock().unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "{} is a symlink; expected a regular file",
                lock_path.display()
            )
        );
        assert!(!target.exists());
    }

    #[test]
    fn taking_the_lock_waits_for_its_holder() {
        let tmp = TempDir::new("jsonl-lock-wait");
        let store = Arc::new(store(&tmp));
        let lock_path = store.path().with_added_extension("lock");
        let held = lock_waits::hold_file_lock(store.path());
        let since = lock_waits::arrivals_on(&lock_path);

        let (sent, taken) = std::sync::mpsc::channel();
        let taker = std::thread::spawn({
            let store = Arc::clone(&store);
            move || sent.send(store.file_lock().map(drop)).unwrap()
        });
        lock_waits::wait_for_a_writer_on(&lock_path, since, Duration::from_secs(10));
        let early = taken.recv_timeout(Duration::from_millis(300));
        drop(held);
        let late = taken.recv_timeout(Duration::from_secs(10));
        taker.join().unwrap();

        assert!(early.is_err(), "taken while held: {early:?}");
        late.expect("taken once the holder lets go").unwrap();
    }

    #[test]
    fn lock_failures_name_the_directory_or_the_lock_file() {
        let tmp = TempDir::new("jsonl-lock-failures");
        let store = store(&tmp);
        let dir = store.path().parent().unwrap().to_path_buf();
        fs::write(&dir, "").unwrap();
        let err = store.file_lock().unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Failed to create directory '{}'", dir.display())
        );

        fs::remove_file(&dir).unwrap();
        let lock_path = store.path().with_added_extension("lock");
        fs::create_dir_all(&lock_path).unwrap();
        let err = store.file_lock().unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Failed to open the lock of the mesh pending store '{}'",
                lock_path.display()
            )
        );
    }
}
