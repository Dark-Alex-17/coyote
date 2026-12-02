use anyhow::{Context, Result, anyhow, bail};
use log::{debug, warn};
use std::ffi::OsStr;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError, copy, read_dir, remove_file, rename};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Distinguishes the temp files of concurrent `write_private_atomic` calls
/// in one process, so one writer's stale-temp retry cannot unlink another
/// writer's in-flight temp file for the same target.
static WRITE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_temp_path(path: &Path, seq: u64) -> PathBuf {
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    PathBuf::from(tmp_name)
}

/// Writes `content` to `path` through an owner-only (0600) sibling temp file
/// and renames it over the target, so readers see either the old file or the
/// complete new one, and a symlink planted at either path is replaced rather
/// than followed. The temp file is fsynced before the rename so a crash after
/// the rename is journaled cannot leave the target truncated or empty. A stale
/// temp entry is removed and the open retried once.
pub(crate) fn write_private_atomic(path: &Path, content: impl AsRef<[u8]>) -> io::Result<()> {
    write_private_atomic_via(
        path,
        content.as_ref(),
        WRITE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed),
    )
}

fn write_private_atomic_via(path: &Path, content: impl AsRef<[u8]>, seq: u64) -> io::Result<()> {
    let tmp_path = write_temp_path(path, seq);
    let open_tmp = || {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&tmp_path)
    };
    let mut tmp_file = match open_tmp() {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            remove_file(&tmp_path)?;
            open_tmp()?
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = tmp_file
        .write_all(content.as_ref())
        .and_then(|_| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = remove_file(&tmp_path);
        return Err(error);
    }
    drop(tmp_file);
    if let Err(error) = rename(&tmp_path, path) {
        let _ = remove_file(&tmp_path);
        return Err(error);
    }
    Ok(())
}

/// `create_dir_all` with every directory it creates owner-only (0700).
pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// True when a writer must leave `dir` alone: it is a symlink, whose
/// target could be anything, or it cannot be inspected at all. A missing
/// directory is not refused. The refusal is logged with `reason`, the
/// caller's word for what it was about to do.
pub(crate) fn refuse_symlinked_dir(dir: &Path, reason: &str) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            warn!(
                "Refusing to touch {} ({reason}): it is a symlink",
                dir.display()
            );
            true
        }
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            warn!("Failed to inspect {} ({reason}): {error}", dir.display());
            true
        }
    }
}

/// Errors when `path` is a symlink, so a file about to be opened for
/// writing is never a link to somewhere else. A missing file passes.
pub(crate) fn refuse_symlinked_file(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(symlink_refusal(path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to inspect {}", path.display())),
    }
}

fn symlink_refusal(path: &Path) -> anyhow::Error {
    anyhow!("{} is a symlink; expected a regular file", path.display())
}

/// The `refuse_symlinked_file` refusal when `error` is the ELOOP a
/// `lock_file_options` open of `path` fails with because `path` is a
/// symlink; `None` for any other error.
pub(crate) fn refused_symlink_open(path: &Path, error: &io::Error) -> Option<anyhow::Error> {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return Some(symlink_refusal(path));
    }
    #[cfg(not(unix))]
    let _ = (path, error);
    None
}

/// Read-write, created without truncating; on unix created 0600 and never
/// opened through a symlink.
pub(crate) fn lock_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

/// Retries `try_lock` every `EXCLUSIVE_LOCK_RETRY` for up to `wait`.
/// `Ok(false)` when the lock is still held at the deadline.
pub(crate) fn lock_within(file: &File, wait: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(EXCLUSIVE_LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// The refusal for a lock still held when the wait ran out, naming `what`
/// it guards and the holder when `file` holds its pid.
pub(crate) fn lock_held_message(what: &str, lock_path: &Path, file: &mut File) -> String {
    format!(
        "The {what} lock '{}' is held{}; try again.",
        lock_path.display(),
        holder_suffix(read_holder_pid(file))
    )
}

/// How long `ExclusiveLock::acquire` keeps retrying before it refuses.
/// Bounded because a tool call or REPL verb must never hang: a holder
/// keeps the lock for one read-modify-write of a small file, so a wait
/// this long means the holder is stuck, not busy.
pub(crate) const EXCLUSIVE_LOCK_WAIT: Duration = Duration::from_secs(2);
pub(crate) const EXCLUSIVE_LOCK_RETRY: Duration = Duration::from_millis(10);

/// Serialises the writers of one shared file across every Coyote process:
/// a kernel advisory lock on a sibling `.lock` file, held for one
/// read-modify-write and released when the guard drops. Readers never take
/// it; the guarded file is replaced by rename, so a reader sees either
/// whole version. The lock file is never removed: unlinking would race a
/// concurrent opener onto an orphaned inode, and a leftover unlocked file
/// is harmless because acquiring simply locks it again. It holds the
/// holder's pid, best effort, to word a refusal. A crashed holder is
/// released by the kernel when its handle closes. On Windows the lock is
/// mandatory rather than advisory: a second handle cannot read the locked
/// region, so the pid may be unreadable there, which only shortens the
/// refusal; and a directory holding an open lock handle cannot be removed,
/// so a caller that goes on to delete the directory must drop the guard
/// first.
#[derive(Debug)]
pub(crate) struct ExclusiveLock {
    file: File,
    path: PathBuf,
}

impl ExclusiveLock {
    /// Waits up to `wait`, retrying every `EXCLUSIVE_LOCK_RETRY`, then
    /// refuses naming `what` (what the lock guards) and the holder when
    /// its pid can be read.
    pub(crate) fn acquire(lock_path: &Path, what: &str, wait: Duration) -> Result<Self> {
        let mut file = open_lock_file(lock_path)?;
        match lock_within(&file, wait) {
            Ok(true) => {}
            Ok(false) => bail!(lock_held_message(what, lock_path, &mut file)),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to take the {what} lock '{}'", lock_path.display())
                });
            }
        }
        if let Err(error) = write_holder_pid(&mut file) {
            debug!(
                "The {what} lock '{}' holds no pid: {error}",
                lock_path.display()
            );
        }
        Ok(Self {
            file,
            path: lock_path.to_path_buf(),
        })
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        if let Err(error) = self.file.unlock() {
            warn!(
                "Failed to release the lock '{}': {error}",
                self.path.display()
            );
        }
    }
}

pub(crate) fn holder_suffix(pid: Option<u32>) -> String {
    pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
}

/// Opens `lock_path` without taking the lock. The caller owns the
/// directory: a missing parent is an error, so a caller that checked for
/// the directory never recreates it by locking. The file holds a pid and
/// nothing secret, so on Windows it keeps the permissions it inherits
/// from the directory.
pub(crate) fn open_lock_file(lock_path: &Path) -> Result<File> {
    refuse_symlinked_file(lock_path)?;
    open_lock_file_unchecked(lock_path)
}

/// The open behind `open_lock_file`. On unix the kernel refuses to follow
/// a symlink too, so a link planted between the lstat check and the open
/// is still refused, with the same wording as the check.
fn open_lock_file_unchecked(lock_path: &Path) -> Result<File> {
    lock_file_options().open(lock_path).map_err(|error| {
        refused_symlink_open(lock_path, &error).unwrap_or_else(|| {
            anyhow::Error::new(error)
                .context(format!("Failed to open lock file {}", lock_path.display()))
        })
    })
}

/// For `read_holder_pid` in a process that finds the lock taken.
pub(crate) fn write_holder_pid(file: &mut File) -> io::Result<()> {
    file.set_len(0)?;
    file.write_all(std::process::id().to_string().as_bytes())
}

/// The content may be empty or partial while the holder is between
/// `try_lock` and finishing its write, so `None` covers that window as
/// well as unparseable leftovers and Windows, where reading a region
/// another handle has locked fails. A killed holder never reaches this
/// path: its death released the kernel lock. The pid only words the
/// refusal, so a stale or reused pid costs nothing but a misleading hint.
pub(crate) fn read_holder_pid(file: &mut File) -> Option<u32> {
    let mut content = String::new();
    file.rewind().ok()?;
    file.read_to_string(&mut content).ok()?;
    content.trim().parse().ok()
}

/// Copies everything under `src` into `dst`, recreating directories
/// owner-only. A symlink is recreated as a link to the same target rather
/// than followed; where symlinks cannot be created it is skipped with a
/// warning. An entry whose file name `skip` accepts is left out, at any depth.
pub(crate) fn copy_dir_all(
    src: &Path,
    dst: &Path,
    skip: &dyn Fn(&OsStr) -> bool,
) -> io::Result<()> {
    create_private_dir_all(dst)?;
    for entry in read_dir(src)? {
        let entry = entry?;
        if skip(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if file_type.is_symlink() {
            copy_symlink(&path, &target, src)?;
        } else if file_type.is_dir() {
            copy_dir_all(&path, &target, skip)?;
        } else if file_type.is_file() {
            copy(&path, &target)?;
        }
    }
    Ok(())
}

/// Deletes its temp files when dropped, so every exit of the owner
/// (an early `?` return, a timeout, a cancelled future) cleans them up.
/// Missing files and removal errors are ignored.
pub(crate) struct TempFileGuard(Vec<PathBuf>);

impl TempFileGuard {
    pub(crate) fn new(paths: Vec<PathBuf>) -> Self {
        Self(paths)
    }

    pub(crate) fn push(&mut self, path: PathBuf) {
        self.0.push(path);
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = remove_file(path);
        }
    }
}

#[cfg(unix)]
fn copy_symlink(link: &Path, target: &Path, _src: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(link)?, target)
}

#[cfg(not(unix))]
fn copy_symlink(link: &Path, _target: &Path, src: &Path) -> io::Result<()> {
    log::warn!(
        "skip symlink {} while copying {}",
        link.display(),
        src.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("coyote-fs-{label}-{}-{unique}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_entries(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn temp_file_guard_removes_its_files_and_ignores_missing_ones() {
        let dir = TempDir::new("guard");
        let first = dir.0.join("first");
        let pushed = dir.0.join("pushed");
        let missing = dir.0.join("missing");
        fs::write(&first, "a").unwrap();
        fs::write(&pushed, "b").unwrap();

        let mut guard = TempFileGuard::new(vec![first.clone(), missing]);
        guard.push(pushed.clone());
        drop(guard);

        assert!(!first.exists());
        assert!(!pushed.exists());
    }

    #[test]
    #[serial]
    fn writes_content_privately_and_leaves_no_temp() {
        let dir = TempDir::new("write");
        let target = dir.0.join("out.yaml");
        write_private_atomic(&target, "hello: world\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello: world\n");
        #[cfg(unix)]
        assert_eq!(mode_of(&target), 0o600);
        assert!(temp_entries(&dir.0).is_empty());
    }

    #[test]
    #[serial]
    fn overwrites_existing_file() {
        let dir = TempDir::new("overwrite");
        let target = dir.0.join("out.yaml");
        fs::write(&target, "old").unwrap();
        write_private_atomic(&target, "new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(temp_entries(&dir.0).is_empty());
    }

    #[test]
    fn stale_temp_is_removed_and_retried() {
        let dir = TempDir::new("stale");
        let target = dir.0.join("out.yaml");
        let seq = u64::MAX;
        let stale = write_temp_path(&target, seq);
        fs::write(&stale, "junk").unwrap();
        write_private_atomic_via(&target, "fresh", seq).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "fresh");
        assert!(!stale.exists());
        assert!(temp_entries(&dir.0).is_empty());
    }

    #[test]
    fn creates_nested_private_dirs() {
        let dir = TempDir::new("dirs");
        let leaf = dir.0.join("a").join("b").join("c");
        create_private_dir_all(&leaf).unwrap();
        assert!(leaf.is_dir());
        #[cfg(unix)]
        {
            assert_eq!(mode_of(&leaf), 0o700);
            assert_eq!(mode_of(&dir.0.join("a").join("b")), 0o700);
            assert_eq!(mode_of(&dir.0.join("a")), 0o700);
        }
    }

    const LOCK_WHAT: &str = "test record";

    #[test]
    fn exclusive_lock_refuses_a_held_lock_naming_the_holder_and_releases_on_drop() {
        let dir = TempDir::new("lock-held");
        let path = dir.0.join("record.lock");
        let held = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap();

        let error = ExclusiveLock::acquire(&path, LOCK_WHAT, EXCLUSIVE_LOCK_RETRY * 3)
            .unwrap_err()
            .to_string();

        assert!(error.contains("The test record lock"), "{error}");
        assert!(error.contains("is held"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.ends_with("; try again."), "{error}");
        // The lock is mandatory on Windows, so the refused opener cannot
        // read the pid the holder wrote.
        #[cfg(unix)]
        assert!(
            error.contains(&format!("(pid {})", std::process::id())),
            "{error}"
        );

        drop(held);
        let _again = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap();
        assert!(path.exists(), "releasing must not unlink the lock file");
    }

    #[test]
    fn exclusive_lock_is_taken_once_the_holder_lets_go() {
        let dir = TempDir::new("lock-handover");
        let path = dir.0.join("record.lock");
        let held = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(EXCLUSIVE_LOCK_RETRY * 2);
            drop(held);
        });

        let taken = ExclusiveLock::acquire(&path, LOCK_WHAT, EXCLUSIVE_LOCK_WAIT);

        assert!(taken.is_ok(), "{:?}", taken.err());
        releaser.join().unwrap();
    }

    /// Measures acquire latency under contention without asserting on it,
    /// so the retry interval's cost shows up in `--nocapture` output and
    /// never as a flaky failure.
    #[test]
    fn exclusive_lock_contention_stays_exclusive_and_reports_acquire_latency() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 10;
        const HOLD: Duration = Duration::from_millis(20);
        let dir = TempDir::new("lock-contention");
        let path = Arc::new(dir.0.join("record.lock"));
        let barrier = Arc::new(Barrier::new(THREADS));
        let holders = Arc::new(AtomicUsize::new(0));
        let most_holders = Arc::new(AtomicUsize::new(0));

        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let (path, barrier) = (Arc::clone(&path), Arc::clone(&barrier));
                let (holders, most_holders) = (Arc::clone(&holders), Arc::clone(&most_holders));
                thread::spawn(move || {
                    barrier.wait();
                    let started = Instant::now();
                    let lock = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::from_secs(30))
                        .unwrap_or_else(|error| panic!("a contended acquire failed: {error:#}"));
                    let latency = started.elapsed();
                    let now_holding = holders.fetch_add(1, Ordering::SeqCst) + 1;
                    most_holders.fetch_max(now_holding, Ordering::SeqCst);
                    thread::sleep(HOLD);
                    holders.fetch_sub(1, Ordering::SeqCst);
                    drop(lock);
                    latency
                })
            })
            .collect();
        let mut latencies: Vec<Duration> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();

        assert_eq!(most_holders.load(Ordering::SeqCst), 1);
        latencies.sort();
        let percentile = |p: f64| {
            let rank = (p * latencies.len() as f64).ceil() as usize;
            latencies[rank.saturating_sub(1)].as_millis()
        };
        // The last waiter queues behind every other hold, so only the excess
        // over that floor is the retry spin's own cost.
        let floor = HOLD.as_millis() * (THREADS as u128 - 1);
        println!(
            "exclusive lock contention: {THREADS} threads x {} ms hold, p99 acquire latency {} ms (the max at n={THREADS}; queueing floor {floor} ms; p50 {} ms)",
            HOLD.as_millis(),
            percentile(0.99),
            percentile(0.50),
        );
    }

    #[test]
    fn exclusive_lock_records_the_holder_pid_in_a_pre_created_parent() {
        let dir = TempDir::new("lock-parent");
        let parent = dir.0.join("deeper");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("record.lock");
        #[cfg(unix)]
        let parent_mode = mode_of(&parent);

        let mut held = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap();

        assert_eq!(read_holder_pid(&mut held.file), Some(std::process::id()));
        #[cfg(unix)]
        {
            assert_eq!(mode_of(&path), 0o600);
            assert_eq!(mode_of(&parent), parent_mode);
        }
    }

    #[test]
    fn exclusive_lock_never_creates_a_missing_parent() {
        let dir = TempDir::new("lock-no-parent");
        let path = dir.0.join("deeper").join("record.lock");

        let error = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap_err();

        let cause = error.root_cause().downcast_ref::<io::Error>();
        assert_eq!(
            cause.map(io::Error::kind),
            Some(io::ErrorKind::NotFound),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("Failed to open lock file"),
            "{error:#}"
        );
        assert!(!dir.0.join("deeper").exists());
    }

    #[test]
    fn exclusive_lock_takes_over_an_unlocked_file_with_stale_content() {
        let dir = TempDir::new("lock-stale");
        let path = dir.0.join("record.lock");
        fs::write(&path, "4000000000 leftover").unwrap();

        let mut held = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO).unwrap();

        assert_eq!(read_holder_pid(&mut held.file), Some(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_lock_refuses_a_symlinked_lock_file() {
        let dir = TempDir::new("lock-symlink");
        let target = dir.0.join("elsewhere");
        fs::write(&target, "").unwrap();
        let path = dir.0.join("record.lock");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let error = ExclusiveLock::acquire(&path, LOCK_WHAT, Duration::ZERO)
            .unwrap_err()
            .to_string();

        assert!(error.contains("is a symlink"), "{error}");
        assert_symlink_target_untouched(&path, &target);
    }

    /// Goes straight to the open, skipping the lstat check, the way a
    /// link planted between the check and the open would be met.
    #[cfg(unix)]
    #[test]
    fn exclusive_lock_refuses_a_symlinked_lock_file_even_without_the_lstat_check() {
        let dir = TempDir::new("lock-symlink-open");
        let target = dir.0.join("elsewhere");
        fs::write(&target, "").unwrap();
        let path = dir.0.join("record.lock");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let error = open_lock_file_unchecked(&path).unwrap_err().to_string();

        assert!(error.contains("is a symlink"), "{error}");
        assert_symlink_target_untouched(&path, &target);
    }

    #[cfg(unix)]
    fn assert_symlink_target_untouched(link: &Path, target: &Path) {
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        assert_eq!(fs::metadata(target).unwrap().len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn refuse_symlinked_paths_pass_regular_and_missing_entries_only() {
        let dir = TempDir::new("refuse-symlink");
        let file = dir.0.join("file");
        fs::write(&file, "x").unwrap();
        let sub = dir.0.join("sub");
        fs::create_dir(&sub).unwrap();
        let file_link = dir.0.join("file-link");
        std::os::unix::fs::symlink(&file, &file_link).unwrap();
        let dir_link = dir.0.join("dir-link");
        std::os::unix::fs::symlink(&sub, &dir_link).unwrap();

        assert!(refuse_symlinked_file(&file).is_ok());
        assert!(refuse_symlinked_file(&dir.0.join("missing")).is_ok());
        assert!(refuse_symlinked_file(&file_link).is_err());
        assert!(!refuse_symlinked_dir(&sub, "test"));
        assert!(!refuse_symlinked_dir(&dir.0.join("missing"), "test"));
        assert!(refuse_symlinked_dir(&dir_link, "test"));
    }

    #[test]
    fn copy_dir_all_copies_every_unskipped_file_and_keeps_symlinks_as_links() {
        let dir = TempDir::new("copy");
        let src = dir.0.join("src");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.md"), "a").unwrap();
        fs::write(src.join("nested").join("b.md"), "b").unwrap();
        fs::write(src.join(".catalogue.yaml"), "cache").unwrap();
        fs::write(src.join("nested").join(".catalogue.lock"), "lock").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.md", src.join("link.md")).unwrap();

        let dst = dir.0.join("backup").join("dst");
        copy_dir_all(&src, &dst, &|name| {
            name.to_string_lossy().starts_with(".catalogue.")
        })
        .unwrap();

        assert_eq!(fs::read_to_string(dst.join("a.md")).unwrap(), "a");
        assert_eq!(
            fs::read_to_string(dst.join("nested").join("b.md")).unwrap(),
            "b"
        );
        assert!(!dst.join(".catalogue.yaml").exists());
        assert!(!dst.join("nested").join(".catalogue.lock").exists());
        assert!(src.join(".catalogue.yaml").exists());
        assert!(src.join("nested").join(".catalogue.lock").exists());
        #[cfg(unix)]
        {
            assert_eq!(
                fs::read_link(dst.join("link.md")).unwrap(),
                Path::new("a.md")
            );
            assert_eq!(mode_of(&dst), 0o700);
        }
    }
}
