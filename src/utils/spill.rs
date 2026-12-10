//! Content-addressed spill files under a size-bounded cache directory, shared
//! by MCP blob rendering and tool-output truncation.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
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

/// Writes `bytes` to `dir/<sha256>.<ext>` with owner-only permissions on
/// unix (0700 directories, 0600 files) and returns the path. `sha256` must be
/// [`sha256_hex`] of `bytes`: an existing file at that path is left as is,
/// since its name already commits to its content. `dir` and `ext` are joined
/// unescaped, so the caller must sanitize them.
pub fn write_spill_file(dir: &Path, sha256: &str, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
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
