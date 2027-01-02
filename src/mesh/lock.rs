use crate::config::Session;
use crate::mesh::identity::create_private_dir;
use crate::mesh::mesh_cache_dir;
use crate::mesh::redact_hashes;
#[cfg(unix)]
use crate::utils::fs::refuse_symlinked_file;
use crate::utils::fs::{
    ExclusiveLock, lock_file_options, open_lock_file, read_holder_pid, refused_symlink_open,
    write_holder_pid,
};

use anyhow::{Context, Result, bail};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::Duration;

/// Marks one session's mesh instance as owned by this process through a kernel advisory lock
/// on `<cache_dir>/mesh/<instance_id>.lock`. Dropping the guard unlocks explicitly, and a
/// crashed holder is released by the kernel when its handle closes, so no cleanup is needed.
/// The file itself is never removed: unlinking would race a concurrent opener onto an
/// orphaned inode, and a leftover unlocked file is harmless because acquiring simply locks
/// it again. On Windows the lock is mandatory, so a refusal there may omit the holder's pid:
/// the locked file cannot be read through another handle.
#[derive(Debug)]
pub(crate) struct InstanceLock {
    file: File,
}

impl InstanceLock {
    /// Claims the lock for `instance_id`, refusing while any process, including this one,
    /// holds it.
    pub(crate) fn acquire(cache_dir: &Path, instance_id: &str) -> Result<Self> {
        if !Session::is_valid_mesh_instance_id(instance_id) {
            bail!(
                "Mesh instance id '{instance_id}' is malformed: expected 32 lowercase hex characters. The session file's `mesh_instance_id` is corrupt; remove that line from the session file to mint a fresh id."
            );
        }
        let dir = mesh_cache_dir(cache_dir);
        create_private_dir(&dir)?;
        let path = dir.join(format!("{instance_id}.lock"));

        let mut file = match open_and_lock(&path, LockWaitKind::Try) {
            Ok(file) => file,
            Err(LockFileFailure::Open(err)) => {
                return Err(err).with_context(|| {
                    format!("Failed to open mesh instance lock '{}'", path.display())
                });
            }
            Err(LockFileFailure::Refused(err)) => return Err(err),
            Err(LockFileFailure::Held(mut file)) => {
                let holder = match read_holder_pid(&mut file) {
                    Some(pid) if pid == std::process::id() => LockHolder::ThisProcess,
                    pid => LockHolder::Other(pid),
                };
                return Err(InstanceLockHeld { holder }.into());
            }
            Err(LockFileFailure::Lock(err)) => {
                return Err(err).with_context(|| {
                    format!("Failed to take the mesh instance lock '{}'", path.display())
                });
            }
        };

        write_holder_pid(&mut file)
            .with_context(|| format!("Failed to write mesh instance lock '{}'", path.display()))?;
        Ok(Self { file })
    }

    /// Takes the lock for `instance_id` without waiting and without creating its lock
    /// file or writing a pid into it, for a caller that only needs to know no session of
    /// that instance runs. A missing lock file means no session of it ever ran under
    /// `cache_dir`, so there is nothing to hold. On unix a symlinked lock file is not
    /// followed: it is refused with the shared symlink refusal. A held lock is
    /// `ExistingInstanceLock::Held`, never `LockFileFailure::Held`.
    pub(crate) fn try_take_existing(
        cache_dir: &Path,
        instance_id: &str,
    ) -> Result<ExistingInstanceLock, LockFileFailure> {
        let path = mesh_cache_dir(cache_dir).join(format!("{instance_id}.lock"));
        let mut open = OpenOptions::new();
        open.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.custom_flags(libc::O_NOFOLLOW);
        }
        let file = match open.open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ExistingInstanceLock::Absent);
            }
            Err(err) => {
                return Err(match refused_symlink_open(&path, &err) {
                    Some(refusal) => LockFileFailure::Refused(refusal),
                    None => LockFileFailure::Open(err),
                });
            }
        };
        match file.try_lock() {
            Ok(()) => Ok(ExistingInstanceLock::Taken(Self { file })),
            Err(TryLockError::WouldBlock) => Ok(ExistingInstanceLock::Held),
            Err(TryLockError::Error(err)) => Err(LockFileFailure::Lock(err)),
        }
    }

    #[cfg(test)]
    fn holder_pid(&mut self) -> Option<u32> {
        read_holder_pid(&mut self.file)
    }
}

/// `InstanceLock::acquire` refusing because the session's lock is held. `Display` words
/// it for someone at the REPL; `headless_text` for a run with no `.mesh` commands.
#[derive(Debug)]
pub(crate) struct InstanceLockHeld {
    holder: LockHolder,
}

#[derive(Debug)]
enum LockHolder {
    ThisProcess,
    /// `None` when the holder's pid could not be read, as on Windows.
    Other(Option<u32>),
}

impl InstanceLockHeld {
    #[cfg(test)]
    pub(crate) fn held_by_another(pid: Option<u32>) -> Self {
        Self {
            holder: LockHolder::Other(pid),
        }
    }

    pub(crate) fn headless_text(&self) -> String {
        match self.holder {
            LockHolder::ThisProcess => "This session is already on the mesh in this Coyote process, so this run goes on without joining again.".to_string(),
            LockHolder::Other(pid) => format!(
                "This session is already on the mesh in another Coyote process{}, so this run goes on without it. Start the run with `--no-mesh` to skip the join, or with another `--session` name to join at its own address.",
                pid_suffix(pid)
            ),
        }
    }
}

fn pid_suffix(pid: Option<u32>) -> String {
    pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
}

impl fmt::Display for InstanceLockHeld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.holder {
            LockHolder::ThisProcess => f.write_str(
                "This session already has mesh enabled in this Coyote process. Run `.mesh off` first, then `.mesh on` to start it again.",
            ),
            LockHolder::Other(pid) => write!(
                f,
                "This session already has mesh enabled in another Coyote process{}. Run `.mesh on --fresh` here to join the mesh with a new session address, or turn mesh off in the other process first.",
                pid_suffix(pid)
            ),
        }
    }
}

impl std::error::Error for InstanceLockHeld {}

/// What `InstanceLock::try_take_existing` found.
#[derive(Debug)]
pub(crate) enum ExistingInstanceLock {
    Absent,
    Held,
    Taken(InstanceLock),
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            warn!(
                "Failed to release a mesh instance lock: {}",
                redact_hashes(&err.to_string())
            );
        }
    }
}

/// A mesh lock may be taken before the first write creates the file it guards, and the
/// shared lock opener requires an existing directory, so the parent is created first
/// (owner-only on unix).
fn create_mesh_lock_parent(lock_path: &Path) -> Result<()> {
    match lock_path.parent() {
        Some(parent) => create_private_dir(parent),
        None => Ok(()),
    }
}

/// Opens a mesh lock file for a caller that does its own locking.
pub(super) fn open_mesh_lock_file(lock_path: &Path) -> Result<File> {
    create_mesh_lock_parent(lock_path)?;
    open_lock_file(lock_path)
}

/// Takes the `ExclusiveLock` on a mesh file's `.lock` sibling.
pub(super) fn acquire_mesh_lock(
    lock_path: &Path,
    what: &str,
    wait: Duration,
) -> Result<ExclusiveLock> {
    create_mesh_lock_parent(lock_path)?;
    ExclusiveLock::acquire(lock_path, what, wait)
}

/// What `open_and_lock` does while another handle holds the lock.
#[derive(Clone, Copy)]
pub(crate) enum LockWaitKind {
    Blocking,
    /// Gives up at once with `LockFileFailure::Held`.
    Try,
}

#[derive(Debug)]
pub(crate) enum LockFileFailure {
    Open(io::Error),
    /// The lock path is a symlink, or could not be inspected; the error is worded for
    /// the user and is shown as it is.
    Refused(anyhow::Error),
    /// Only under `LockWaitKind::Try`. The file comes back so the caller can read whatever
    /// the holder wrote into it.
    Held(File),
    Lock(io::Error),
}

/// Opens `path` created without truncating, on unix 0600 and refused when it is a
/// symlink, and takes the exclusive advisory lock on it, held until the returned `File`
/// drops. The caller creates the directory and words the failure.
pub(crate) fn open_and_lock(path: &Path, wait: LockWaitKind) -> Result<File, LockFileFailure> {
    #[cfg(unix)]
    refuse_symlinked_file(path).map_err(LockFileFailure::Refused)?;
    let file =
        lock_file_options()
            .open(path)
            .map_err(|err| match refused_symlink_open(path, &err) {
                Some(refusal) => LockFileFailure::Refused(refusal),
                None => LockFileFailure::Open(err),
            })?;
    match wait {
        LockWaitKind::Blocking => file.lock().map_err(LockFileFailure::Lock)?,
        LockWaitKind::Try => match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(LockFileFailure::Held(file)),
            Err(TryLockError::Error(err)) => return Err(LockFileFailure::Lock(err)),
        },
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::TempDir;
    use super::*;
    use crate::utils::fs::EXCLUSIVE_LOCK_WAIT;
    use std::fs;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Instant;

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";
    const ID_C: &str = "00000000000000000000000000000001";
    const ID_D: &str = "00000000000000000000000000000002";

    fn lock_path(cache_dir: &Path, id: &str) -> PathBuf {
        cache_dir.join("mesh").join(format!("{id}.lock"))
    }

    #[test]
    fn acquire_writes_pid() {
        let cache = TempDir::new("lock-basic");
        assert!(
            !cache.path.join("mesh").exists(),
            "the mesh cache dir must not exist before a lock is taken"
        );

        let mut lock = InstanceLock::acquire(&cache.path, ID_A).unwrap();

        assert!(lock_path(&cache.path, ID_A).exists());
        assert_eq!(lock.holder_pid(), Some(std::process::id()));
    }

    // LockFileEx is mandatory: on Windows a second handle cannot read the locked region.
    #[cfg(unix)]
    #[test]
    fn acquire_writes_pid_readable_through_another_handle() {
        let cache = TempDir::new("lock-basic-second-handle");
        let path = lock_path(&cache.path, ID_A);

        let _lock = InstanceLock::acquire(&cache.path, ID_A).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn acquire_rejects_malformed_instance_id() {
        let cache = TempDir::new("lock-malformed");

        for bad in [
            "../../escape",
            "0123456789ABCDEF0123456789ABCDEF",
            "abc",
            "",
        ] {
            let err = InstanceLock::acquire(&cache.path, bad)
                .unwrap_err()
                .to_string();

            assert!(err.contains("malformed"), "{err}");
            assert!(err.contains("mesh_instance_id"), "{err}");
            assert!(err.contains(bad), "{err}");
        }

        assert!(
            !cache.path.join("mesh").exists(),
            "a rejected id must not create the mesh cache dir"
        );
        assert!(
            fs::read_dir(&cache.path).unwrap().next().is_none(),
            "a rejected id must not create anything under the cache dir"
        );
        assert!(!cache.path.join("../escape.lock").exists());
    }

    // LockFileEx is mandatory: on Windows a second handle cannot read the locked region, so
    // the refusal there cannot tell this process from another.
    #[cfg(unix)]
    #[test]
    fn second_acquire_in_same_process_fails_naming_this_process_and_remedy() {
        let cache = TempDir::new("lock-held");
        let path = lock_path(&cache.path, ID_B);
        let _held = InstanceLock::acquire(&cache.path, ID_B).unwrap();

        let refusal = InstanceLock::acquire(&cache.path, ID_B).unwrap_err();
        let held = refusal
            .downcast_ref::<InstanceLockHeld>()
            .expect("a held lock is refused as InstanceLockHeld");
        let err = refusal.to_string();

        assert!(err.contains("in this Coyote process"), "{err}");
        assert!(err.contains(".mesh off"), "{err}");
        assert!(!err.contains("--fresh"), "{err}");
        let headless = held.headless_text();
        assert!(headless.contains("in this Coyote process"), "{headless}");
        assert!(!headless.contains(".mesh"), "{headless}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            std::process::id().to_string(),
            "a refused acquire must leave the holder's pid alone"
        );
    }

    #[test]
    fn second_acquire_of_held_lock_fails_naming_remedy() {
        let cache = TempDir::new("lock-held-portable");
        let mut held = InstanceLock::acquire(&cache.path, ID_B).unwrap();

        let refusal = InstanceLock::acquire(&cache.path, ID_B).unwrap_err();
        assert!(refusal.downcast_ref::<InstanceLockHeld>().is_some());
        let err = refusal.to_string();

        assert!(err.contains("already has mesh enabled"), "{err}");
        assert!(
            err.contains(".mesh off") || err.contains(".mesh on --fresh"),
            "{err}"
        );
        assert_eq!(
            held.holder_pid(),
            Some(std::process::id()),
            "a refused acquire must leave the holder's pid alone"
        );
    }

    #[test]
    fn a_lock_held_by_another_process_reads_the_same_at_the_repl_and_points_a_run_at_its_flags() {
        let with_pid = InstanceLockHeld::held_by_another(Some(4242));
        assert_eq!(
            with_pid.to_string(),
            "This session already has mesh enabled in another Coyote process (pid 4242). Run `.mesh on --fresh` here to join the mesh with a new session address, or turn mesh off in the other process first."
        );
        assert_eq!(
            with_pid.headless_text(),
            "This session is already on the mesh in another Coyote process (pid 4242), so this run goes on without it. Start the run with `--no-mesh` to skip the join, or with another `--session` name to join at its own address."
        );

        let without_pid = InstanceLockHeld::held_by_another(None);
        assert_eq!(
            without_pid.to_string(),
            "This session already has mesh enabled in another Coyote process. Run `.mesh on --fresh` here to join the mesh with a new session address, or turn mesh off in the other process first."
        );
        assert_eq!(
            without_pid.headless_text(),
            "This session is already on the mesh in another Coyote process, so this run goes on without it. Start the run with `--no-mesh` to skip the join, or with another `--session` name to join at its own address."
        );
    }

    #[test]
    fn drop_releases_lock_so_reacquire_succeeds() {
        let cache = TempDir::new("lock-release");
        let path = lock_path(&cache.path, ID_C);
        let lock = InstanceLock::acquire(&cache.path, ID_C).unwrap();

        drop(lock);

        assert!(path.exists(), "releasing must not unlink the lock file");
        let _again = InstanceLock::acquire(&cache.path, ID_C).unwrap();
    }

    #[test]
    fn acquire_takes_over_unlocked_file_with_stale_content() {
        let cache = TempDir::new("lock-stale");
        let path = lock_path(&cache.path, ID_D);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "4000000000 leftover from an older format").unwrap();

        let mut lock = InstanceLock::acquire(&cache.path, ID_D).unwrap();

        assert_eq!(lock.holder_pid(), Some(std::process::id()));
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn plant_symlink(path: &Path) -> PathBuf {
        let target = path.with_file_name("elsewhere");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, path).unwrap();
        target
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn acquire_creates_the_lock_0600_in_a_directory_it_creates_owner_only() {
        let _umask = crate::testing::UmaskGuard::zero();
        let cache = TempDir::new("lock-modes");

        let _lock = InstanceLock::acquire(&cache.path, ID_A).unwrap();

        assert_eq!(mode_of(&lock_path(&cache.path, ID_A)), 0o600);
        assert_eq!(mode_of(&cache.path.join("mesh")), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn acquire_refuses_a_symlinked_lock_file() {
        let cache = TempDir::new("lock-symlink");
        let path = lock_path(&cache.path, ID_A);
        let target = plant_symlink(&path);

        let err = InstanceLock::acquire(&cache.path, ID_A)
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            format!("{} is a symlink; expected a regular file", path.display())
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn try_take_existing_never_follows_a_symlinked_lock_file() {
        let cache = TempDir::new("lock-existing-symlink");
        let path = lock_path(&cache.path, ID_A);
        let target = plant_symlink(&path);

        let Err(LockFileFailure::Refused(err)) = InstanceLock::try_take_existing(&cache.path, ID_A)
        else {
            panic!("a symlinked lock file was opened");
        };

        assert_eq!(
            err.to_string(),
            format!("{} is a symlink; expected a regular file", path.display())
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn open_and_lock_refuses_a_symlinked_lock_file_under_every_wait() {
        let dir = TempDir::new("lock-open-and-lock-symlink");
        let path = dir.path.join("store.jsonl.lock");
        let target = plant_symlink(&path);

        for wait in [LockWaitKind::Blocking, LockWaitKind::Try] {
            let Err(LockFileFailure::Refused(err)) = open_and_lock(&path, wait) else {
                panic!("a symlinked lock file was opened");
            };
            assert_eq!(
                err.to_string(),
                format!("{} is a symlink; expected a regular file", path.display())
            );
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
    }

    #[test]
    fn exclusive_lock_waits_for_the_holder_and_refuses_at_the_deadline() {
        let dir = TempDir::new("lock-exclusive-bounded");
        let path = dir.path.join("mesh").join("trust.yaml.lock");

        let held = acquire_mesh_lock(&path, "mesh trust file", Duration::ZERO).unwrap();
        let started = Instant::now();
        let err = acquire_mesh_lock(&path, "mesh trust file", Duration::from_millis(300))
            .unwrap_err()
            .to_string();
        let waited = started.elapsed();

        assert!(err.contains("The mesh trust file lock"), "{err}");
        assert!(err.contains("is held"), "{err}");
        assert!(err.contains("try again"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(
            waited >= Duration::from_millis(300) && waited < Duration::from_secs(2),
            "waited {waited:?}"
        );
        drop(held);
        let _again = acquire_mesh_lock(&path, "mesh trust file", Duration::ZERO).unwrap();
        assert!(path.exists(), "releasing must not unlink the lock file");
    }

    #[test]
    fn exclusive_lock_is_taken_once_the_holder_lets_go() {
        let dir = TempDir::new("lock-exclusive-handover");
        let path = dir.path.join("mesh").join("shares.yaml.lock");
        let held = acquire_mesh_lock(&path, "mesh share list", Duration::ZERO).unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(held);
        });

        let started = Instant::now();
        let taken = acquire_mesh_lock(&path, "mesh share list", EXCLUSIVE_LOCK_WAIT);

        assert!(taken.is_ok(), "{:?}", taken.err());
        assert!(started.elapsed() < EXCLUSIVE_LOCK_WAIT);
        releaser.join().unwrap();
    }
}
