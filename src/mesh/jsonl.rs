//! A store kept as one JSON record per line, newest first, refused whole on the first
//! line that is not a record of this build's version. Every read parses the whole file:
//! a partial list would drop a record silently.

use crate::mesh::parse_rfc3339;
use crate::mesh::schema::{Store, VersionProbe};
use crate::mesh::write_atomically_owner_only;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{self, File, OpenOptions};
use std::marker::PhantomData;
use std::path::PathBuf;

/// One line of a `JsonlStore`.
pub(crate) trait StoreRecord: Serialize + DeserializeOwned {
    const NAMES: Store;
    const VERSION: u64 = Self::NAMES.version;

    fn id(&self) -> &str;

    /// The timestamp field's name and its text. A record whose time does not parse is
    /// refused on read rather than read as never expiring.
    fn stamp(&self) -> (&'static str, &str);

    /// The refusals a write makes before the record reaches the file.
    fn validate(&self) -> Result<()>;
}

/// How the data file and its temp are created.
#[derive(Clone, Copy)]
pub(crate) enum FileMode {
    /// Readable by the owner alone: `write_atomically_owner_only`.
    OwnerOnly,
}

/// How the store's directory is created when it is missing.
#[derive(Clone, Copy)]
pub(crate) enum DirMode {
    /// `fs::create_dir_all`, under the process umask.
    Default,
}

/// How a mutation waits on `<path>.lock` while another process holds it.
#[derive(Clone, Copy)]
pub(crate) enum LockWait {
    /// For as long as it takes.
    Blocking,
}

#[derive(Clone, Copy)]
pub(crate) struct StoreOptions {
    pub file_mode: FileMode,
    pub dir_mode: DirMode,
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
            let (field, at) = record.stamp();
            if parse_rfc3339(at).is_none() {
                bail!(
                    "Mesh {} '{}' line {} has a `{field}` that is not an RFC 3339 timestamp. {}",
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

    /// The record with `id`, read without taking any lock.
    pub(crate) fn get(&self, id: &str) -> Result<Option<R>> {
        Ok(self.list()?.into_iter().find(|record| record.id() == id))
    }

    /// Replaces the file with `records`. The caller holds the store's locks, or is a
    /// test planting a file.
    pub(crate) fn write_all(&self, records: &[R]) -> Result<()> {
        let mut text = String::new();
        for record in records {
            text.push_str(
                &serde_json::to_string(record)
                    .with_context(|| format!("Failed to serialize a mesh {}", R::NAMES.record))?,
            );
            text.push('\n');
        }
        match self.options.file_mode {
            FileMode::OwnerOnly => write_atomically_owner_only(&self.path, text.as_bytes()),
        }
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

    /// `true` when a record with `id` was there to remove.
    pub(crate) fn remove(&self, id: &str) -> Result<bool> {
        let removed = self.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| record.id() != id);
            if records.len() == before {
                return Ok(false);
            }
            self.write_all(&records)?;
            Ok(true)
        })?;
        Ok(removed.unwrap_or(false))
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

    /// An exclusive lock on `<path>.lock`, held until the returned `File` drops. Every
    /// Coyote process of one identity shares the cache directory, and the write renames
    /// over the file itself, so the lock lives on a sibling that is never replaced.
    fn file_lock(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            let created = match self.options.dir_mode {
                DirMode::Default => fs::create_dir_all(parent),
            };
            created
                .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;
        }
        let lock_path = self.path.with_added_extension("lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| {
                format!(
                    "Failed to open mesh {} lock '{}'",
                    R::NAMES.store,
                    lock_path.display()
                )
            })?;
        let locked = match self.options.lock_wait {
            LockWait::Blocking => {
                #[cfg(test)]
                let _waiting = lock_waits::Waiting::on(&lock_path);
                file.lock()
            }
        };
        locked.with_context(|| {
            format!(
                "Failed to lock mesh {} lock '{}'",
                R::NAMES.store,
                lock_path.display()
            )
        })?;
        Ok(file)
    }
}

/// The lock files a writer has reached and not yet taken, so a test can tell a writer at
/// the file lock from one that has not reached it yet.
#[cfg(test)]
pub(crate) mod lock_waits {
    use parking_lot::Mutex;
    use std::fs::{self, File, OpenOptions};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// Longer than any bounded wait a mesh store gives up after, so a writer still
    /// waiting this long is waiting without a bound.
    pub(crate) const WELL_PAST_ANY_BOUNDED_WAIT: Duration = Duration::from_secs(3);

    static WAITING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// Marks `lock_path` waited on until dropped.
    pub(super) struct Waiting(PathBuf);

    impl Waiting {
        pub(super) fn on(lock_path: &Path) -> Self {
            WAITING.lock().push(lock_path.to_path_buf());
            Self(lock_path.to_path_buf())
        }
    }

    impl Drop for Waiting {
        fn drop(&mut self) {
            let mut waiting = WAITING.lock();
            if let Some(at) = waiting.iter().position(|path| *path == self.0) {
                waiting.remove(at);
            }
        }
    }

    /// Returns once a writer has reached the file lock at `lock_path`, panicking if none
    /// has within `within`.
    pub(crate) fn wait_for_a_writer_on(lock_path: &Path, within: Duration) {
        let deadline = Instant::now() + within;
        while !WAITING.lock().iter().any(|path| path == lock_path) {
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
