//! Content-addressed spill files under a size-bounded cache directory, shared
//! by MCP blob rendering and tool-output truncation.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// Total size bound for a spill tree; oldest files are evicted beyond it.
pub const SPILL_DIR_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// A temp file older than this is treated as abandoned by a crashed writer
/// and becomes eligible for eviction.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub struct Spilled {
    pub path: PathBuf,
    pub sha256: String,
}

/// Writes `bytes` under `base`, or under `base/<subdir>` when given, then
/// evicts the oldest files anywhere under `base` beyond
/// [`SPILL_DIR_MAX_BYTES`], never the one just written. `subdir` and `ext`
/// must each be a single plain path segment; anything else is rejected with
/// `InvalidInput` before a file is touched.
pub fn spill(base: &Path, subdir: Option<&str>, ext: &str, bytes: &[u8]) -> io::Result<Spilled> {
    for (what, value) in [("subdir", subdir), ("extension", Some(ext))] {
        if let Some(value) = value.filter(|value| !is_plain_segment(value)) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("spill {what} '{value}' is not a single path segment"),
            ));
        }
    }
    let sha256 = sha256_hex(bytes);
    let dir = match subdir {
        Some(subdir) => base.join(subdir),
        None => base.to_path_buf(),
    };
    let path = write_spill_file(&dir, &sha256, ext, bytes)?;
    enforce_spill_bound(base, SPILL_DIR_MAX_BYTES, &path);
    Ok(Spilled { path, sha256 })
}

/// Whether `value` names exactly one entry inside a directory: not empty,
/// `.` or `..`, and free of separators and prefixes on every platform.
fn is_plain_segment(value: &str) -> bool {
    let mut components = Path::new(value).components();
    !value.contains(['/', '\\'])
        && matches!(components.next(), Some(Component::Normal(part)) if part == value)
        && components.next().is_none()
}

/// Writes `bytes` to `dir/<sha256>.<ext>` with owner-only permissions on
/// unix (0700 directories, 0600 files) and returns the path. `sha256` must be
/// [`sha256_hex`] of `bytes`: an existing file at that path is left as is,
/// since its name already commits to its content.
fn write_spill_file(dir: &Path, sha256: &str, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    debug_assert!(ext.chars().all(|c| c.is_ascii_alphanumeric()));
    let mut dir_builder = DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    dir_builder.mode(0o700);
    dir_builder.create(dir)?;
    let path = dir.join(format!("{sha256}.{ext}"));

    // Writes land in a temp file and are renamed into place, so a visible
    // file at the final path is always complete and the dedup check below is
    // race-safe across processes (same sha means same content).
    if !path.exists() {
        static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
        let temp = dir.join(format!(
            "{sha256}.tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let written = options
            .open(&temp)
            .and_then(|mut file| file.write_all(bytes))
            .and_then(|()| fs::rename(&temp, &path));
        if let Err(error) = written {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    Ok(path)
}

pub struct SpillEntry {
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
}

pub fn enforce_spill_bound(base: &Path, max_total: u64, protect: &Path) {
    let mut entries = Vec::new();
    collect_spill_files(base, &mut entries);
    evict_oldest(entries, max_total, protect);
}

/// Best-effort eviction: the spill dir is shared across processes, so a file
/// vanishing underneath us (`NotFound`) is expected and never fails the spill.
pub fn evict_oldest(mut entries: Vec<SpillEntry>, max_total: u64, protect: &Path) {
    let mut total: u64 = entries.iter().map(|entry| entry.size).sum();
    if total <= max_total {
        return;
    }
    entries.sort_by_key(|entry| entry.modified);
    for entry in &entries {
        if total <= max_total {
            break;
        }

        // Filenames are content-hashed, so name equality is sufficient and
        // survives filesystems that normalize directory names (case folding,
        // trailing-dot stripping) where a full-path comparison would miss.
        if entry.path.file_name() == protect.file_name() {
            continue;
        }

        match fs::remove_file(&entry.path) {
            Ok(()) => total -= entry.size,
            Err(error) if error.kind() == ErrorKind::NotFound => total -= entry.size,
            Err(_) => {}
        }
    }
}

fn collect_spill_files(dir: &Path, out: &mut Vec<SpillEntry>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        // Another writer's temp file is renamed into place once complete;
        // evicting it first would fail that writer's spill. One that has sat
        // for an hour was left by a crashed writer and is evicted like any file.
        let stale = modified.elapsed().is_ok_and(|age| age >= STALE_TEMP_AGE);
        if entry.file_name().to_string_lossy().contains(".tmp-") && !stale {
            continue;
        }
        if metadata.is_dir() {
            collect_spill_files(&path, out);
        } else if metadata.is_file() {
            out.push(SpillEntry {
                path,
                size: metadata.len(),
                modified,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn enforce_spill_bound_skips_in_flight_temp_files() {
        let base = env::temp_dir().join(format!("coyote-spill-test-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let temp = base.join("abc.tmp-1-0");
        let done = base.join("def.txt");
        let keep = base.join("keep.txt");
        fs::write(&temp, vec![b'x'; 64]).unwrap();
        fs::write(&done, vec![b'x'; 64]).unwrap();
        fs::write(&keep, b"k").unwrap();

        enforce_spill_bound(&base, 0, &keep);

        assert!(temp.exists());
        assert!(!done.exists());
        assert!(keep.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn enforce_spill_bound_evicts_abandoned_temp_files() {
        let base = env::temp_dir().join(format!("coyote-spill-stale-test-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let fresh = base.join("abc.tmp-1-0");
        let abandoned = base.join("def.tmp-2-0");
        let keep = base.join("keep.txt");
        fs::write(&fresh, vec![b'x'; 64]).unwrap();
        fs::write(&abandoned, vec![b'x'; 64]).unwrap();
        fs::write(&keep, b"k").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&abandoned)
            .unwrap()
            .set_modified(SystemTime::now() - STALE_TEMP_AGE - Duration::from_secs(60))
            .unwrap();

        enforce_spill_bound(&base, 0, &keep);

        assert!(fresh.exists());
        assert!(!abandoned.exists());
        assert!(keep.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn spill_writes_under_the_subdir_when_given() {
        let base = env::temp_dir().join(format!("coyote-spill-subdir-test-{}", std::process::id()));
        let bytes = b"payload";

        let nested = spill(&base, Some("server"), "bin", bytes).unwrap();
        let flat = spill(&base, None, "txt", bytes).unwrap();

        assert_eq!(nested.sha256, sha256_hex(bytes));
        assert_eq!(
            nested.path,
            base.join("server").join(format!("{}.bin", nested.sha256))
        );
        assert_eq!(flat.path, base.join(format!("{}.txt", flat.sha256)));
        assert_eq!(fs::read(&nested.path).unwrap(), bytes);
        assert_eq!(fs::read(&flat.path).unwrap(), bytes);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn spill_rejects_a_subdir_or_ext_that_is_not_one_plain_segment() {
        let base =
            env::temp_dir().join(format!("coyote-spill-segment-test-{}", std::process::id()));
        let absolute = env::temp_dir().join("elsewhere");
        let absolute = absolute.to_str().unwrap();
        let bad = ["", ".", "..", "a/b", "a\\b", "../up", "a/", absolute];

        for value in bad {
            let subdir = spill(&base, Some(value), "bin", b"payload").err();
            assert_eq!(
                subdir.map(|error| error.kind()),
                Some(ErrorKind::InvalidInput),
                "subdir {value:?}"
            );
            let ext = spill(&base, None, value, b"payload").err();
            assert_eq!(
                ext.map(|error| error.kind()),
                Some(ErrorKind::InvalidInput),
                "ext {value:?}"
            );
        }
        assert!(!base.exists());
        assert!(spill(&base, Some("srv.v1"), "bin", b"payload").is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn write_spill_file_creates_owner_only_directories() {
        use std::os::unix::fs::PermissionsExt;

        let base = env::temp_dir().join(format!("coyote-spill-mode-test-{}", std::process::id()));
        let dir = base.join("server");
        let bytes = b"payload";

        let path = write_spill_file(&dir, &sha256_hex(bytes), "txt", bytes).unwrap();

        for created in [&base, &dir] {
            let mode = fs::metadata(created).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", created.display());
        }
        let file_mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&base);
    }
}
