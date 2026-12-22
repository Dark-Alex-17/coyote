use crate::mesh::identity;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Where mesh state that is safe to lose lives.
pub(crate) fn mesh_cache_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("mesh")
}

/// Where mesh state the user curates lives.
pub(crate) fn mesh_config_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("mesh")
}

/// Writes `bytes` to a fresh temp file beside `path`, syncs it, then renames it into
/// place, so a crash mid-write cannot leave a half-written file for the next load to
/// refuse. The temp name is unique per write and opened `create_new`, so a planted link
/// under a guessable name is never followed; a symlink at `path` itself is refused, since
/// renaming over it would replace the link while a write through it would land wherever
/// it points. The workspace share list lives in the repository, so a clone chooses what
/// is at these names. On unix the temp file is created 0600, so the bytes are never
/// readable by others, not even between the write and the rename, and a missing parent
/// is created owner-only; a file or directory already there is not chmod'ed.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        identity::create_private_dir(parent)?;
    }
    refuse_symlink(path)?;
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_added_extension(format!("{}-{nanos}.tmp", std::process::id()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut file = open
        .open(&tmp)
        .with_context(|| format!("Failed to write '{}'", path.display()))?;
    let flushed = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let written = flushed.and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("Failed to write '{}'", path.display()))
}

/// Mesh state is written only to regular files: a symlink at `path` is refused rather
/// than replaced or written through. A missing file passes.
pub(crate) fn refuse_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!(
            "'{}' is a symlink; mesh state is written only to regular files. Replace the symlink with the file it points to and try again.",
            path.display()
        ),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("Failed to read metadata of '{}'", path.display()))
        }
    }
}

/// `dunce::canonicalize`, with the `\\?\` prefix that dunce keeps on a Windows path
/// longer than MAX_PATH dropped as well. A share root and a file deep beneath it must
/// resolve to the same spelling or no prefix check between them can hold, and the
/// standard library re-applies the prefix itself whenever a path needs it, so nothing
/// below is lost. The prefix is kept whenever dunce would keep it for another reason:
/// a reserved device name or a name the legacy form would trim. One edge stays closed:
/// a single name of 254 or 255 characters is too long for the probe below on its own,
/// so a path holding one keeps the prefix and fails the root check as before.
pub(crate) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = dunce::canonicalize(path)?;
    #[cfg(windows)]
    let resolved = without_verbatim_disk(resolved);
    Ok(resolved)
}

#[cfg(windows)]
fn without_verbatim_disk(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    if !matches!(
        components.next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
    ) {
        return path;
    }
    // dunce's per-name rules are reused by asking it about each name alone, where length
    // cannot be the reason it keeps the prefix.
    let names_are_plain = components.all(|component| match component {
        Component::RootDir => true,
        Component::Normal(name) => !dunce::simplified(&Path::new(r"\\?\C:\").join(name))
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(br"\\?\"),
        _ => false,
    });
    if !names_are_plain {
        return path;
    }
    let plain = path
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .map(PathBuf::from);
    plain.unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;

    #[test]
    fn mesh_cache_dir_is_mesh_under_cache_dir() {
        assert_eq!(
            mesh_cache_dir(Path::new("/tmp/cache")),
            PathBuf::from("/tmp/cache/mesh")
        );
    }

    #[test]
    fn mesh_config_dir_is_mesh_under_config_dir() {
        assert_eq!(
            mesh_config_dir(Path::new("/tmp/config")),
            PathBuf::from("/tmp/config/mesh")
        );
    }

    #[test]
    fn write_atomically_leaves_no_temp_file_and_replaces_content() {
        let tmp = TempDir::new("write-atomically");
        let path = tmp.path.join("nested").join("state.json");

        write_atomically(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");

        write_atomically(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        let blocked = tmp.path.join("file-not-dir");
        fs::write(&blocked, b"").unwrap();
        let err = write_atomically(&blocked.join("x.yaml"), b"x").unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(&blocked.display().to_string()), "{text}");
    }

    /// The file is the temp renamed into place, so its mode under umask 0 is the temp's
    /// create mode; a file left 0644 by hand is replaced by a 0600 one on the next write.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn write_atomically_creates_its_temp_and_so_the_file_0600_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("write-atomically-owner-only");
        let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let private = tmp.path.join("private.yaml");
        write_atomically(&private, b"first").unwrap();
        assert_eq!(fs::read(&private).unwrap(), b"first");
        assert_eq!(mode_of(&private), 0o600);
        fs::set_permissions(&private, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomically(&private, b"second").unwrap();
        assert_eq!(fs::read(&private).unwrap(), b"second");
        assert_eq!(mode_of(&private), 0o600, "after a rewrite");
        assert_eq!(
            fs::read_dir(&tmp.path).unwrap().count(),
            1,
            "no temp is left"
        );
    }

    /// A missing parent is created owner-only; one that already exists keeps its mode.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn write_atomically_creates_a_missing_parent_0700_and_leaves_an_existing_one_alone() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("write-atomically-parent-mode");
        let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let fresh = tmp.path.join("outer").join("inner");
        write_atomically(&fresh.join("state.json"), b"x").unwrap();
        assert_eq!(mode_of(&fresh), 0o700);
        assert_eq!(mode_of(fresh.parent().unwrap()), 0o700);

        let existing = tmp.path.join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        write_atomically(&existing.join("state.json"), b"x").unwrap();
        assert_eq!(mode_of(&existing), 0o755);
    }

    /// A clone can plant whatever it likes beside the workspace share list, so a link at
    /// the old temp name must not be written through and a link at the destination must
    /// not be replaced.
    #[cfg(unix)]
    #[test]
    fn write_atomically_never_follows_a_planted_symlink_at_the_temp_or_the_destination() {
        let tmp = TempDir::new("write-atomically-symlink");
        let sentinel = tmp.path.join("sentinel");
        fs::write(&sentinel, b"untouched").unwrap();
        let dir = tmp.path.join("state");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shares.yaml");
        std::os::unix::fs::symlink(&sentinel, path.with_added_extension("tmp")).unwrap();

        write_atomically(&path, b"written").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"written");
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["shares.yaml", "shares.yaml.tmp"],
            "the planted link stays as found and no temp of ours is left"
        );

        let linked = dir.join("linked.yaml");
        std::os::unix::fs::symlink(&sentinel, &linked).unwrap();
        let err = write_atomically(&linked, b"written")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "'{}' is a symlink; mesh state is written only to regular files. Replace the symlink with the file it points to and try again.",
                linked.display()
            )
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        assert!(
            fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "no temp is left");
    }

    #[test]
    fn canonicalize_agrees_with_dunce_on_a_short_path() {
        let tmp = TempDir::new("canonicalize-short");
        let file = tmp.path.join("a.md");
        fs::write(&file, b"a").unwrap();

        assert_eq!(
            canonicalize(&file).unwrap(),
            dunce::canonicalize(&file).unwrap()
        );
        assert!(canonicalize(&tmp.path.join("missing")).is_err());
    }

    /// The verbatim prefix dunce keeps for length alone goes; the one it keeps for a
    /// name goes nowhere, and a path without one is untouched.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_drops_the_prefix_only_when_length_was_the_reason() {
        let deep = format!(r"\\?\C:\{}\{}\a.md", "a".repeat(200), "b".repeat(200));
        assert!(deep.len() > 260);
        assert_eq!(
            without_verbatim_disk(PathBuf::from(&deep)),
            PathBuf::from(&deep[4..])
        );
        assert_eq!(
            without_verbatim_disk(PathBuf::from(r"\\?\C:\x\a.md")),
            PathBuf::from(r"C:\x\a.md")
        );

        for kept in [r"\\?\C:\x\CON\y", r"\\?\C:\x\name.\y", r"\\?\C:\x\name \y"] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(kept)),
                PathBuf::from(kept)
            );
        }

        for plain in [
            r"C:\x\a.md",
            r"\\server\share\a.md",
            r"\\?\UNC\server\share\a.md",
        ] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(plain)),
                PathBuf::from(plain)
            );
        }
    }

    /// A single name of 254 or 255 characters pushes the per-name probe itself past
    /// MAX_PATH, so dunce keeps the prefix for the name alone and the path keeps its
    /// prefix here: the edge fails closed rather than resolving to a second spelling.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_the_prefix_for_a_name_the_probe_cannot_measure() {
        for len in [254, 255] {
            let kept = format!(r"\\?\C:\x\{}\a.md", "n".repeat(len));
            assert_eq!(
                without_verbatim_disk(PathBuf::from(&kept)),
                PathBuf::from(&kept),
                "{len}"
            );
        }
        let stripped = format!(r"\\?\C:\x\{}\a.md", "n".repeat(253));
        assert_eq!(
            without_verbatim_disk(PathBuf::from(&stripped)),
            PathBuf::from(&stripped[4..])
        );
    }

    /// A verbatim path takes `.` and `..` literally, so one holding either keeps its
    /// prefix: stripping it would let the plain form resolve them away.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_the_prefix_around_dot_components() {
        let deep = "d".repeat(300);
        for kept in [
            format!(r"\\?\C:\x\..\{deep}\a.md"),
            format!(r"\\?\C:\x\.\{deep}\a.md"),
            r"\\?\C:\x\..\a.md".to_string(),
            r"\\?\C:\x\.\a.md".to_string(),
        ] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(&kept)),
                PathBuf::from(&kept),
                "{kept}"
            );
        }
    }

    /// A deep candidate on another drive comes out plain and is still no descendant of a
    /// root on this one: the prefix check stays a prefix check on the drive letter too.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_another_drive_outside_the_root() {
        let deep = format!(r"{}\{}", "a".repeat(200), "b".repeat(200));
        let candidate = without_verbatim_disk(PathBuf::from(format!(r"\\?\D:\{deep}\a.md")));
        let root = PathBuf::from(format!(r"C:\{deep}"));
        assert_eq!(candidate, PathBuf::from(format!(r"D:\{deep}\a.md")));
        assert_ne!(candidate, root);
        assert!(!candidate.starts_with(&root));
    }
}
