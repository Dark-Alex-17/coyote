//! The staging inbox, where a peer's file lands before anyone looks at it. One layout,
//! `<root>/<peer-dest32>/<rel>` where the root is `<cache_dir>/mesh/inbox/<instance_id>` or
//! `<mesh.fetch.inbox_dir>/<instance_id>`, and one guard: the directory a file will be
//! written into must resolve inside the inbox root, checked before any directory is
//! created under it and again before the file is written, so a symlink planted under the
//! inbox cannot lead a write outside it. Nothing here logs: the path and the bytes are the
//! peer's. A file is written through a randomly named `.tmp-<uuid>` sibling and
//! hard-linked into place, so no name a peer chooses can alias the temp file and nothing
//! already at the target is ever overwritten. On Unix every directory the inbox creates
//! is `0o700`, the operator's `mesh.fetch.inbox_dir` and any missing parent of it
//! included when they do not exist yet, and every file it writes is `0o600`; a directory
//! that already existed, that same `inbox_dir` or the cache dir, keeps the mode it had.

use crate::mesh::shares::DEFAULT_LIST_WALK_BOUND;
use crate::mesh::wire_path::WirePath;
use crate::mesh::{canonical_hash, canonicalize, hex_lower, mesh_cache_dir};
use crate::utils::fs::create_private_dir_all;

use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{fmt, fs, io};

pub(crate) fn inbox_root(cache_dir: &Path, instance_id: &str) -> PathBuf {
    mesh_cache_dir(cache_dir).join("inbox").join(instance_id)
}

#[derive(Debug)]
pub(crate) enum StageError {
    /// The staging directory resolves outside the inbox root; nothing was written.
    Escaped,
    /// The target and its hash-suffixed sibling both hold other bytes; nothing was written.
    Collision,
    Io(io::Error),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Escaped => write!(
                f,
                "The staging path resolves outside the inbox; nothing was written"
            ),
            Self::Collision => write!(
                f,
                "The staging path and its hash-suffixed sibling already hold other content; nothing was written"
            ),
            Self::Io(err) => write!(f, "The file could not be staged: {}", err.kind()),
        }
    }
}

impl std::error::Error for StageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Escaped | Self::Collision => None,
            Self::Io(err) => Some(err),
        }
    }
}

impl From<io::Error> for StageError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub(crate) struct InboxStaging {
    root: PathBuf,
}

/// A file `stage` left under the inbox root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedFile {
    /// The directory it sits under, named for the session it came from.
    pub(crate) peer_dir: String,
    /// Its path under that directory, `/`-separated.
    pub(crate) path: String,
    pub(crate) size: u64,
    /// `None` where the filesystem keeps no modified time.
    pub(crate) modified: Option<SystemTime>,
}

/// What a bounded walk of the inbox read, sorted by peer directory then path.
#[derive(Debug, Default)]
pub(crate) struct StagedFiles {
    pub(crate) files: Vec<StagedFile>,
    /// The walk stopped at its bound, so `files` holds only what it read before.
    pub(crate) truncated: bool,
}

impl InboxStaging {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn for_instance_under(
        root_override: Option<&Path>,
        cache_dir: &Path,
        instance_id: &str,
    ) -> Self {
        Self::new(root_override.map_or_else(
            || inbox_root(cache_dir, instance_id),
            |root| root.join(instance_id),
        ))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Every regular file staged under the root, sorted by peer directory then path,
    /// read without writing anything. A link is neither followed nor listed, a root that
    /// is itself a link is refused, and a root not created yet holds nothing. The temp
    /// file a write holds for a moment is left out, and so is an entry a concurrent
    /// stage or purge removes mid-walk. The walk stops after `DEFAULT_LIST_WALK_BOUND`
    /// directory entries, as the purge's walk does.
    pub(crate) fn staged_files(&self) -> io::Result<StagedFiles> {
        self.staged_files_within(DEFAULT_LIST_WALK_BOUND)
    }

    fn staged_files_within(&self, bound: usize) -> io::Result<StagedFiles> {
        match fs::symlink_metadata(&self.root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::other("the inbox root is a symlink"));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(StagedFiles::default());
            }
            Err(err) => return Err(err),
        }
        let mut staged = StagedFiles::default();
        let mut visited = 0;
        let mut peers = Vec::new();
        let Some(top_entries) = unless_vanished(fs::read_dir(&self.root))? else {
            return Ok(staged);
        };
        for peer in top_entries {
            if visited == bound {
                staged.truncated = true;
                return Ok(staged);
            }
            visited += 1;
            let Some(peer) = unless_vanished(peer)? else {
                continue;
            };
            if unless_vanished(peer.file_type())?.is_some_and(|kind| kind.is_dir()) {
                peers.push(peer);
            }
        }
        'walk: for peer in peers {
            let peer_dir = peer.file_name().to_string_lossy().into_owned();
            let top = peer.path();
            let mut pending = vec![top.clone()];
            while let Some(dir) = pending.pop() {
                let Some(entries) = unless_vanished(fs::read_dir(&dir))? else {
                    continue;
                };
                for entry in entries {
                    if visited == bound {
                        staged.truncated = true;
                        break 'walk;
                    }
                    visited += 1;
                    let Some(entry) = unless_vanished(entry)? else {
                        continue;
                    };
                    let Some(kind) = unless_vanished(entry.file_type())? else {
                        continue;
                    };
                    if kind.is_dir() {
                        pending.push(entry.path());
                        continue;
                    }
                    if !kind.is_file() || entry.file_name().to_string_lossy().starts_with(".tmp-") {
                        continue;
                    }
                    let Some(meta) = unless_vanished(entry.metadata())? else {
                        continue;
                    };
                    let path = entry.path();
                    let relative: Vec<String> = path
                        .strip_prefix(&top)
                        .expect("the walk only visits entries under the directory it started in")
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    staged.files.push(StagedFile {
                        peer_dir: peer_dir.clone(),
                        path: relative.join("/"),
                        size: meta.len(),
                        modified: meta.modified().ok(),
                    });
                }
            }
        }
        staged
            .files
            .sort_by(|a, b| (&a.peer_dir, &a.path).cmp(&(&b.peer_dir, &b.path)));
        Ok(staged)
    }

    /// A file already at the target with the same `sha256` is reused without a write; one
    /// with a different hash keeps its place and the new bytes land beside it as
    /// `<stem>-<sha256[..8]><ext>`. When that name too holds other bytes, or a file
    /// appears at the target between the check and the write, nothing is overwritten:
    /// `Collision`. A root that is gone again by the time its ancestors are walked is
    /// `Io(NotFound)`, not `Escaped`; a root that is not a directory fails at the first
    /// mkdir with the filesystem's own kind, before any path is resolved.
    pub(crate) fn stage(
        &self,
        peer_destination: &str,
        rel: &WirePath,
        sha256: &[u8; 32],
        bytes: &[u8],
    ) -> Result<PathBuf, StageError> {
        let peer_dir = peer_dir(peer_destination);
        create_private_dir_all(&self.root.join(&peer_dir))?;
        let canonical_root = canonicalize(&self.root)?;
        Self::stage_under(&canonical_root, &peer_dir, rel, sha256, bytes)
    }

    /// `stage` after the root has been created and canonicalised; separate so the walk
    /// can be exercised against a root that no longer exists.
    fn stage_under(
        canonical_root: &Path,
        peer_dir: &str,
        rel: &WirePath,
        sha256: &[u8; 32],
        bytes: &[u8],
    ) -> Result<PathBuf, StageError> {
        let relative = rel.to_relative_path();
        let peer_dir = canonical_root.join(peer_dir);
        let parent = peer_dir.join(relative.parent().unwrap_or(Path::new("")));
        let target = peer_dir.join(&relative);
        let Some(existing) = parent
            .ancestors()
            .take_while(|path| path.starts_with(canonical_root))
            .find(|path| path.exists())
        else {
            return Err(StageError::Io(io::Error::from(io::ErrorKind::NotFound)));
        };
        ensure_inside(canonical_root, existing)?;
        create_private_dir_all(&parent)?;
        ensure_inside(canonical_root, &parent)?;

        let target = match existing_matches(&target, sha256)? {
            Some(true) => return Ok(target),
            None => target,
            Some(false) => {
                let suffixed = with_hash_suffix(&target, sha256);
                match existing_matches(&suffixed, sha256)? {
                    Some(true) => return Ok(suffixed),
                    Some(false) => return Err(StageError::Collision),
                    None => suffixed,
                }
            }
        };
        match write_staged(&target, bytes) {
            Ok(()) => Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                match existing_matches(&target, sha256)? {
                    Some(true) => Ok(target),
                    _ => Err(StageError::Collision),
                }
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// `None` for a path a concurrent stage or purge removed between the listing and the
/// read; any other error stands.
fn unless_vanished<T>(read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The directory a peer's files land under: its destination hash, lower-cased. Every
/// caller holds a canonical destination already, so anything else is a programming
/// error; the lower-cased text is still used so a release build stages rather than
/// panics.
fn peer_dir(peer_destination: &str) -> String {
    let canonical = canonical_hash(peer_destination);
    debug_assert!(
        canonical.is_some(),
        "staging inbox given a non-canonical destination: {peer_destination:?}"
    );
    canonical.unwrap_or_else(|| peer_destination.to_ascii_lowercase())
}

/// A path `stage` returned for `peer_destination`, relative to the inbox root
/// (`<peer-dest32>/<rel>`), read off the layout so the caller needs no root. `None` when
/// the path holds no file under that peer's directory.
pub(crate) fn inbox_relative(staged: &Path, peer_destination: &str) -> Option<String> {
    let dir = peer_dir(peer_destination);
    let mut components = staged.components();
    components.find(|part| part.as_os_str() == dir.as_str())?;
    let rest: Vec<String> = components
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!rest.is_empty()).then(|| format!("{dir}/{}", rest.join("/")))
}

fn ensure_inside(canonical_root: &Path, path: &Path) -> Result<(), StageError> {
    if canonicalize(path)?.starts_with(canonical_root) {
        Ok(())
    } else {
        Err(StageError::Escaped)
    }
}

fn existing_matches(path: &Path, sha256: &[u8; 32]) -> Result<Option<bool>, io::Error> {
    match fs::read(path) {
        Ok(existing) => Ok(Some(Sha256::digest(&existing).as_slice() == sha256)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn with_hash_suffix(target: &Path, sha256: &[u8; 32]) -> PathBuf {
    let mut name = target.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("-{}", hex_lower(&sha256[..4])));
    if let Some(ext) = target.extension() {
        name.push(".");
        name.push(ext);
    }
    target.with_file_name(name)
}

/// The temp file is synced and hard-linked into place: a hard link fails with
/// `AlreadyExists` rather than replacing a file already at `target`.
pub(crate) fn write_staged(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(parent) = target.parent() else {
        return Err(io::Error::other("the staging target has no parent"));
    };
    let tmp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::hard_link(&tmp, target));
    let _ = fs::remove_file(&tmp);
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;

    const PEER: &str = "ABCDEF0123456789abcdef0123456789";
    const DEST32: &str = "abcdef0123456789abcdef0123456789";

    fn digest(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn staging(tmp: &TempDir) -> InboxStaging {
        InboxStaging::new(tmp.path.join("inbox"))
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    #[test]
    fn inbox_root_is_mesh_inbox_instance_under_cache_dir() {
        let cache_dir = Path::new("cache");
        assert_eq!(
            inbox_root(cache_dir, "inst"),
            cache_dir.join("mesh").join("inbox").join("inst")
        );
        assert_eq!(
            InboxStaging::for_instance_under(None, cache_dir, "inst").root,
            inbox_root(cache_dir, "inst")
        );
    }

    #[test]
    fn root_is_the_path_for_instance_under_computed_in_both_forms() {
        let cache_dir = Path::new("cache");
        assert_eq!(
            InboxStaging::for_instance_under(None, cache_dir, "inst").root(),
            inbox_root(cache_dir, "inst")
        );
        let configured = Path::new("/srv/coyote-inbox");
        assert_eq!(
            InboxStaging::for_instance_under(Some(configured), cache_dir, "inst").root(),
            configured.join("inst")
        );
    }

    #[test]
    fn a_configured_inbox_dir_replaces_the_cache_root_but_keeps_the_instance_directory() {
        let cache_dir = Path::new("cache");
        let configured = Path::new("/srv/coyote-inbox");

        let staging = InboxStaging::for_instance_under(Some(configured), cache_dir, "inst");

        assert_eq!(staging.root, configured.join("inst"));
        assert!(!staging.root.starts_with(cache_dir));
    }

    #[test]
    fn a_staged_file_lands_under_the_peer_directory_at_an_absolute_path() {
        let tmp = TempDir::new("inbox-stage");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();

        let staged = inbox
            .stage(PEER, &rel, &digest(b"hello"), b"hello")
            .unwrap();

        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        assert!(staged.is_absolute());
        assert!(staged.starts_with(&canonical_root), "{}", staged.display());
        assert_eq!(
            staged,
            canonical_root.join(DEST32).join("docs").join("a.md")
        );
        assert_eq!(fs::read(&staged).unwrap(), b"hello");
        assert_eq!(files_under(&inbox.root), [staged]);
    }

    #[test]
    fn identical_content_staged_twice_reuses_the_same_path() {
        let tmp = TempDir::new("inbox-same");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();
        let sha = digest(b"hello");

        let first = inbox.stage(PEER, &rel, &sha, b"hello").unwrap();
        let second = inbox.stage(PEER, &rel, &sha, b"hello").unwrap();

        assert_eq!(first, second);
        assert_eq!(fs::read(&second).unwrap(), b"hello");
        assert_eq!(files_under(&inbox.root), [first]);
    }

    #[test]
    fn different_content_under_the_same_name_lands_beside_it_with_a_hash_suffix() {
        let tmp = TempDir::new("inbox-collide");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();
        let other_sha = digest(b"other");

        let first = inbox
            .stage(PEER, &rel, &digest(b"hello"), b"hello")
            .unwrap();
        let second = inbox.stage(PEER, &rel, &other_sha, b"other").unwrap();
        let again = inbox.stage(PEER, &rel, &other_sha, b"other").unwrap();

        let suffix = hex_lower(&other_sha[..4]);
        assert_eq!(
            second,
            first.with_file_name(format!("a-{suffix}.md")),
            "{}",
            second.display()
        );
        assert_eq!(again, second);
        assert_eq!(fs::read(&first).unwrap(), b"hello");
        assert_eq!(fs::read(&second).unwrap(), b"other");

        let bare = WirePath::parse("docs/.bashrc").unwrap();
        let dotfile = inbox.stage(PEER, &bare, &digest(b"x"), b"x").unwrap();
        let clash = inbox.stage(PEER, &bare, &other_sha, b"other").unwrap();
        assert_eq!(clash, dotfile.with_file_name(format!(".bashrc-{suffix}")));
    }

    /// Three contents meeting at one name: `first` holds `<name>`, `third` was staged
    /// under the `<stem>-<hash8><ext>` that `second` would take, so `second` finds both
    /// names holding other bytes and is refused with neither file touched.
    #[test]
    fn a_third_content_whose_suffixed_name_is_also_taken_is_a_collision_not_an_overwrite() {
        let tmp = TempDir::new("inbox-collision");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();
        let second_sha = digest(b"second");
        let suffixed =
            WirePath::parse(&format!("docs/a-{}.md", hex_lower(&second_sha[..4]))).unwrap();

        let first = inbox
            .stage(PEER, &rel, &digest(b"first"), b"first")
            .unwrap();
        let third = inbox
            .stage(PEER, &suffixed, &digest(b"third"), b"third")
            .unwrap();
        assert_eq!(
            third,
            first.with_file_name(suffixed.to_relative_path().file_name().unwrap())
        );

        let err = inbox.stage(PEER, &rel, &second_sha, b"second").unwrap_err();

        assert!(matches!(err, StageError::Collision), "{err}");
        assert!(!err.to_string().contains("docs"), "{err}");
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&third).unwrap(), b"third");
        let mut found = files_under(&inbox.root);
        found.sort();
        assert_eq!(found, [third, first]);
    }

    /// The target and its hash-suffixed sibling were put there by something other than
    /// a stage; the refusal is the same and neither is touched.
    #[test]
    fn a_pre_planted_target_and_sibling_holding_other_bytes_are_a_collision() {
        let tmp = TempDir::new("inbox-planted-collision");
        let inbox = staging(&tmp);
        let peer_dir = inbox.root.join(DEST32);
        fs::create_dir_all(peer_dir.join("docs")).unwrap();
        let sha = digest(b"third");
        let target = peer_dir.join("docs").join("a.md");
        let suffixed = peer_dir
            .join("docs")
            .join(format!("a-{}.md", hex_lower(&sha[..4])));
        fs::write(&target, b"first").unwrap();
        fs::write(&suffixed, b"second").unwrap();

        let err = inbox
            .stage(PEER, &WirePath::parse("docs/a.md").unwrap(), &sha, b"third")
            .unwrap_err();

        assert!(matches!(err, StageError::Collision), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(fs::read(&suffixed).unwrap(), b"second");
        let mut found = files_under(&inbox.root);
        found.sort();
        let mut planted = vec![target, suffixed];
        planted.sort();
        assert_eq!(found, planted);
    }

    #[test]
    fn a_pre_planted_target_holding_the_same_bytes_is_reused_without_a_write() {
        let tmp = TempDir::new("inbox-planted-reuse");
        let inbox = staging(&tmp);
        let peer_dir = inbox.root.join(DEST32);
        fs::create_dir_all(peer_dir.join("docs")).unwrap();
        let target = peer_dir.join("docs").join("a.md");
        fs::write(&target, b"same").unwrap();

        let staged = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"same"),
                b"same",
            )
            .unwrap();

        assert_eq!(staged, dunce::canonicalize(&target).unwrap());
        assert_eq!(fs::read(&staged).unwrap(), b"same");
        assert_eq!(files_under(&inbox.root), [target]);
    }

    /// A root that is not a directory cannot hold a peer directory; that is an I/O
    /// failure of the inbox, not a path leading outside it.
    #[test]
    fn a_root_that_is_a_file_is_an_io_error_not_an_escape() {
        let tmp = TempDir::new("inbox-root-file");
        let inbox = staging(&tmp);
        fs::write(&inbox.root, b"not a directory").unwrap();

        let err = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"x"),
                b"x",
            )
            .unwrap_err();

        assert!(matches!(err, StageError::Io(_)), "{err}");
        assert!(
            !matches!(&err, StageError::Io(io) if io.kind() == io::ErrorKind::NotFound),
            "a root that exists as a file is not reported as missing: {err}"
        );
        assert_eq!(fs::read(&inbox.root).unwrap(), b"not a directory");
    }

    /// The root was created and canonicalised, then removed before its ancestors were
    /// walked: nothing under it exists, so the walk stops at the root boundary and
    /// reports the root as missing rather than the deepest existing ancestor outside
    /// it as an escape.
    #[test]
    fn a_root_removed_after_canonicalisation_is_not_found_not_an_escape() {
        let tmp = TempDir::new("inbox-root-vanished");
        let inbox = staging(&tmp);
        fs::create_dir_all(inbox.root.join(DEST32)).unwrap();
        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        fs::remove_dir_all(&inbox.root).unwrap();

        let rel = WirePath::parse("docs/a.md").unwrap();
        let err = InboxStaging::stage_under(&canonical_root, DEST32, &rel, &digest(b"x"), b"x")
            .unwrap_err();

        assert!(
            matches!(&err, StageError::Io(io) if io.kind() == io::ErrorKind::NotFound),
            "{err}"
        );
        assert!(!inbox.root.exists());
        assert!(tmp.path.exists());
    }

    #[test]
    fn the_publish_step_never_replaces_a_file_already_at_the_target() {
        let tmp = TempDir::new("inbox-no-clobber");
        let target = tmp.path.join("a.md");
        fs::write(&target, b"already here").unwrap();

        let err = write_staged(&target, b"new").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"already here");
        assert_eq!(files_under(&tmp.path), [target]);
    }

    /// The inbox is reopened per message; nothing on the way in may clear what an earlier
    /// message staged.
    #[test]
    fn reopening_the_inbox_for_the_instance_keeps_what_was_staged_before() {
        let tmp = TempDir::new("inbox-restage");
        let first = InboxStaging::for_instance_under(None, &tmp.path, "inst")
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"first"),
                b"first",
            )
            .unwrap();

        let second = InboxStaging::for_instance_under(None, &tmp.path, "inst")
            .stage(
                PEER,
                &WirePath::parse("docs/b.md").unwrap(),
                &digest(b"second"),
                b"second",
            )
            .unwrap();

        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        let mut found = files_under(&inbox_root(&tmp.path, "inst"));
        found.sort();
        assert_eq!(found, [first, second]);
    }

    #[test]
    fn a_file_named_like_a_temp_file_survives_the_next_stage_beside_it() {
        let tmp = TempDir::new("inbox-tmp-name");
        let inbox = staging(&tmp);
        let dot_tmp = WirePath::parse("x.tmp").unwrap();
        let bare = WirePath::parse("x").unwrap();

        let first = inbox
            .stage(PEER, &dot_tmp, &digest(b"first"), b"first")
            .unwrap();
        let second = inbox
            .stage(PEER, &bare, &digest(b"second"), b"second")
            .unwrap();

        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        let mut found = files_under(&inbox.root);
        found.sort();
        assert_eq!(found, [second, first]);
    }

    #[test]
    fn a_stage_leaves_no_temp_file_behind() {
        let tmp = TempDir::new("inbox-no-temp");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();

        inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap();

        let found = files_under(&inbox.root);
        assert_eq!(found.len(), 1);
        assert!(
            found.iter().all(|path| !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".tmp-"))),
            "{found:?}"
        );
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_staged_file_and_every_directory_the_stage_created_are_owner_only() {
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("inbox-owner-only");
        let inbox = staging(&tmp);

        let staged = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"x"),
                b"x",
            )
            .unwrap();

        assert_eq!(mode_of(&staged), 0o600);
        let peer_dir = inbox.root.join(DEST32);
        for dir in [&inbox.root, &peer_dir, &peer_dir.join("docs")] {
            assert_eq!(mode_of(dir), 0o700, "{}", dir.display());
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_directory_that_existed_before_the_stage_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("inbox-existing-mode");
        let inbox = staging(&tmp);
        fs::create_dir_all(&inbox.root).unwrap();
        fs::set_permissions(&inbox.root, fs::Permissions::from_mode(0o755)).unwrap();

        let staged = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"x"),
                b"x",
            )
            .unwrap();

        assert_eq!(mode_of(&inbox.root), 0o755);
        assert_eq!(mode_of(&inbox.root.join(DEST32)), 0o700);
        assert_eq!(mode_of(&inbox.root.join(DEST32).join("docs")), 0o700);
        assert_eq!(mode_of(&staged), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_leading_outside_the_root_is_refused_before_any_write() {
        let tmp = TempDir::new("inbox-symlink");
        let inbox = staging(&tmp);
        let outside = tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let peer_dir = inbox.root.join(DEST32);
        fs::create_dir_all(&peer_dir).unwrap();
        std::os::unix::fs::symlink(&outside, peer_dir.join("link")).unwrap();

        for text in ["link/a.md", "link/deep/a.md"] {
            let rel = WirePath::parse(text).unwrap();
            let err = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap_err();
            assert!(matches!(err, StageError::Escaped), "{text}: {err}");
            assert!(
                !err.to_string().contains(tmp.path.to_str().unwrap()),
                "{err}"
            );
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(files_under(&inbox.root), Vec::<PathBuf>::new());
    }

    /// An operator whose cache directory is itself a symlink (a relocated `~/.cache`)
    /// stages normally. The staged path is absolute, resolved through the link and under
    /// the real root, the file holds the bytes, and the same file reached through the
    /// link and through the real path is one file: a second stage of the same bytes
    /// either way reuses it.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_inbox_root_stages_normally_under_the_resolved_root() {
        let tmp = TempDir::new("inbox-symlinked-root");
        let real_cache = tmp.path.join("real-cache");
        fs::create_dir_all(&real_cache).unwrap();
        let linked_cache = tmp.path.join("cache");
        std::os::unix::fs::symlink(&real_cache, &linked_cache).unwrap();

        let through_link = InboxStaging::for_instance_under(None, &linked_cache, "inst");
        let rel = WirePath::parse("docs/a.md").unwrap();
        let staged = through_link
            .stage(PEER, &rel, &digest(b"x"), b"x")
            .expect("a symlinked root is a valid root");

        assert!(staged.is_absolute());
        assert_eq!(fs::read(&staged).unwrap(), b"x");
        let resolved_root = dunce::canonicalize(inbox_root(&real_cache, "inst")).unwrap();
        assert_eq!(
            staged,
            resolved_root.join(DEST32).join("docs").join("a.md"),
            "resolved through the link, under the real root"
        );
        assert!(
            !staged.starts_with(&linked_cache),
            "the returned path does not go through the link: {staged:?}"
        );
        assert_eq!(files_under(&resolved_root), vec![staged.clone()]);

        let through_real = InboxStaging::for_instance_under(None, &real_cache, "inst");
        assert_eq!(
            through_real.stage(PEER, &rel, &digest(b"x"), b"x").unwrap(),
            staged,
            "the same bytes under the same name are one file whichever way the root is named"
        );
        assert_eq!(
            through_link.stage(PEER, &rel, &digest(b"x"), b"x").unwrap(),
            staged
        );
        assert_eq!(files_under(&resolved_root), vec![staged]);
    }

    #[test]
    fn the_grammar_refuses_traversal_before_the_inbox_is_touched() {
        let tmp = TempDir::new("inbox-grammar");
        let inbox = staging(&tmp);
        fs::create_dir_all(inbox.root.join(DEST32)).unwrap();

        for (text, rule) in [
            ("../../.bashrc", "segment"),
            ("C:\\x", "backslash"),
            ("C:x", "drive_letter"),
            ("a\0b", "control"),
            ("docs/he\u{301}llo.md", "nfc"),
            ("con .txt", "reserved_name"),
        ] {
            assert_eq!(WirePath::parse(text).unwrap_err().rule, rule, "{text:?}");
            assert_eq!(files_under(&inbox.root), Vec::<PathBuf>::new());
        }
        assert_eq!(
            fs::read_dir(&inbox.root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            [DEST32]
        );
    }

    /// A peer's two names may clash as a file and a directory (`docs` after `docs/a.md`,
    /// or `a.md/b.md` after `a.md`). Neither direction may replace or remove what is
    /// already staged; the later stage is refused with an error that names no path, and
    /// the inbox holds exactly the files it held before.
    #[test]
    fn a_name_clashing_with_a_staged_directory_or_file_is_refused_without_touching_either() {
        let tmp = TempDir::new("inbox-file-dir-clash");
        let inbox = staging(&tmp);

        let nested = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/a.md").unwrap(),
                &digest(b"nested"),
                b"nested",
            )
            .unwrap();
        let err = inbox
            .stage(
                PEER,
                &WirePath::parse("docs").unwrap(),
                &digest(b"flat"),
                b"flat",
            )
            .unwrap_err();
        assert!(!matches!(err, StageError::Escaped), "{err}");
        assert!(!err.to_string().contains("docs"), "{err}");
        assert!(nested.parent().unwrap().is_dir());
        assert_eq!(fs::read(&nested).unwrap(), b"nested");

        let flat = inbox
            .stage(
                PEER,
                &WirePath::parse("b.md").unwrap(),
                &digest(b"flat"),
                b"flat",
            )
            .unwrap();
        let err = inbox
            .stage(
                PEER,
                &WirePath::parse("b.md/c.md").unwrap(),
                &digest(b"under"),
                b"under",
            )
            .unwrap_err();
        assert!(!matches!(err, StageError::Escaped), "{err}");
        assert!(flat.is_file());
        assert_eq!(fs::read(&flat).unwrap(), b"flat");

        let mut found = files_under(&inbox.root);
        found.sort();
        assert_eq!(found, [flat, nested]);
    }

    #[test]
    fn the_peer_directory_is_the_lower_cased_destination_hash() {
        assert_eq!(peer_dir(PEER), DEST32);
        assert_eq!(peer_dir(DEST32), DEST32);
    }

    /// A destination that is not a canonical 32-hex hash is a programming error at the
    /// call sites (both derive it from the proved identity), so a debug build refuses it
    /// loudly instead of quietly keying a directory on peer-shaped text.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "non-canonical destination")]
    fn a_non_canonical_destination_is_a_debug_assertion_failure() {
        let _ = peer_dir("abcdef01");
    }

    /// The second copy of a name with different bytes lands beside the first under the
    /// `<stem>-<hash8><ext>` suffix, and that file is owner-only too: every file the
    /// stage writes, not just the first, is mode 0600 under `umask 0`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_collision_suffixed_copy_is_owner_only_as_well() {
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("inbox-owner-only-suffix");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();

        let first = inbox.stage(PEER, &rel, &digest(b"one"), b"one").unwrap();
        let second = inbox.stage(PEER, &rel, &digest(b"two"), b"two").unwrap();

        assert_ne!(first, second);
        assert_eq!(second.parent(), first.parent());
        let name = second.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("a-") && name.ends_with(".md") && name.len() == "a-12345678.md".len(),
            "{name}"
        );
        assert_eq!(mode_of(&first), 0o600);
        assert_eq!(mode_of(&second), 0o600);
        assert_eq!(fs::read(&second).unwrap(), b"two");
        let leftovers: Vec<_> = files_under(&inbox.root)
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(".tmp-")
            })
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Layout `<root>/<32 lowercase hex>/<rel>`: the peer directory is exactly the
    /// canonical hash, whatever case the caller spelt it in, and nothing else sits
    /// between the root and it.
    #[test]
    fn the_staged_path_is_root_then_full_lowercase_hash_then_the_wire_path() {
        let tmp = TempDir::new("inbox-layout-shape");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/sub/a.md").unwrap();

        let staged = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap();

        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        let relative = staged.strip_prefix(&canonical_root).unwrap();
        let mut components = relative.components();
        let peer = components.next().unwrap().as_os_str().to_str().unwrap();
        assert_eq!(peer.len(), 32);
        assert!(
            peer.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(peer, PEER.to_ascii_lowercase());
        assert_eq!(components.as_path(), Path::new("docs/sub/a.md"));
        assert!(
            !canonical_root.join(&PEER[..8]).exists(),
            "no 8-char directory"
        );
    }

    mod inbox_relative_tests {
        use super::*;

        #[test]
        fn a_staged_path_reads_relative_to_the_root_from_the_peer_directory_on() {
            let tmp = TempDir::new("inbox-relative");
            let inbox = staging(&tmp);
            let rel = WirePath::parse("docs/sub/a.md").unwrap();

            let staged = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap();

            assert_eq!(
                inbox_relative(&staged, PEER).as_deref(),
                Some(format!("{DEST32}/docs/sub/a.md").as_str())
            );
        }

        #[test]
        fn a_path_outside_that_peer_s_directory_has_no_relative_form() {
            assert_eq!(
                inbox_relative(Path::new("/inbox/0123/docs/a.md"), PEER),
                None
            );
            assert_eq!(
                inbox_relative(&Path::new("/inbox").join(DEST32), PEER),
                None
            );
        }
    }

    /// A root that is "gone again" is reported as an I/O failure of the inbox, never as a
    /// path leading outside it. The deterministic shapes of a gone root are a symlink
    /// whose target does not exist and a symlink to a file: both are refused as `Io`,
    /// nothing appears at the link's target, and the file a link points at keeps its
    /// bytes.
    #[cfg(unix)]
    #[test]
    fn a_root_that_is_a_dangling_symlink_or_links_to_a_file_is_an_io_error_not_an_escape() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("inbox-root-dangling");
        let gone = tmp.path.join("gone");
        let root = tmp.path.join("inbox");
        symlink(&gone, &root).unwrap();
        let inbox = InboxStaging::new(root.clone());
        let rel = WirePath::parse("docs/a.md").unwrap();

        let err = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap_err();

        assert!(matches!(err, StageError::Io(_)), "{err}");
        assert!(
            !gone.exists(),
            "nothing may be created at the link's target"
        );
        assert!(root.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            fs::read_dir(&tmp.path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            ["inbox"],
            "the temp dir holds only the link itself"
        );

        let tmp = TempDir::new("inbox-root-links-file");
        let file = tmp.path.join("plain");
        fs::write(&file, b"not a directory").unwrap();
        let root = tmp.path.join("inbox");
        symlink(&file, &root).unwrap();
        let inbox = InboxStaging::new(root);

        let err = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap_err();

        assert!(matches!(err, StageError::Io(_)), "{err}");
        assert!(!err.to_string().contains("docs"), "{err}");
        assert_eq!(fs::read(&file).unwrap(), b"not a directory");
        let mut names = fs::read_dir(&tmp.path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["inbox", "plain"]);
    }

    /// The validated `rel` is joined lexically and `create_dir_all` runs on the parent:
    /// a name several directories deep lands into an empty peer directory with every
    /// intermediate directory created, and a second name whose parents only partly exist
    /// is written beside it. Both paths are absolute and under the resolved root; the
    /// inbox holds exactly those two files.
    #[test]
    fn a_deep_name_creates_every_missing_parent_and_reuses_the_ones_present() {
        let tmp = TempDir::new("inbox-deep");
        let inbox = staging(&tmp);

        let deep = inbox
            .stage(
                PEER,
                &WirePath::parse("a/b/c/d.txt").unwrap(),
                &digest(b"deep"),
                b"deep",
            )
            .unwrap();
        let beside = inbox
            .stage(
                PEER,
                &WirePath::parse("a/b/x/y/e.txt").unwrap(),
                &digest(b"beside"),
                b"beside",
            )
            .unwrap();

        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        let peer_dir = canonical_root.join(DEST32);
        assert!(deep.is_absolute() && beside.is_absolute());
        assert_eq!(deep, peer_dir.join("a").join("b").join("c").join("d.txt"));
        assert_eq!(
            beside,
            peer_dir
                .join("a")
                .join("b")
                .join("x")
                .join("y")
                .join("e.txt")
        );
        assert_eq!(fs::read(&deep).unwrap(), b"deep");
        assert_eq!(fs::read(&beside).unwrap(), b"beside");
        let mut found = files_under(&inbox.root);
        found.sort();
        assert_eq!(found, [deep, beside]);
    }

    /// Layout `<peer-dest32>/<rel>`: two peers staging the same name with different bytes
    /// do not collide: each lands under its own directory with no hash suffix and its
    /// own bytes, and a peer's directory is named by *its* destination, not the other's.
    #[test]
    fn two_peers_staging_the_same_name_land_in_their_own_directories_without_a_suffix() {
        const OTHER: &str = "FEDCBA9876543210fedcba9876543210";
        let tmp = TempDir::new("inbox-two-peers");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();

        let first = inbox.stage(PEER, &rel, &digest(b"mine"), b"mine").unwrap();
        let second = inbox
            .stage(OTHER, &rel, &digest(b"theirs"), b"theirs")
            .unwrap();

        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        assert_eq!(first, canonical_root.join(DEST32).join("docs").join("a.md"));
        assert_eq!(
            second,
            canonical_root
                .join("fedcba9876543210fedcba9876543210")
                .join("docs")
                .join("a.md")
        );
        assert_eq!(
            first.file_name(),
            second.file_name(),
            "no hash suffix on either"
        );
        assert_eq!(fs::read(&first).unwrap(), b"mine");
        assert_eq!(fs::read(&second).unwrap(), b"theirs");
        let mut found = files_under(&inbox.root);
        found.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(found, expected);
    }

    /// Two peers whose destinations share a prefix still get their own directories: the
    /// directory is the whole hash, so the same name from each lands apart and unsuffixed.
    #[test]
    fn two_peers_sharing_a_hash_prefix_stage_the_same_name_into_their_own_directories() {
        const NEAR: &str = "abcdef01FFFFFFFFffffffffffffffff";
        let tmp = TempDir::new("inbox-shared-prefix");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/a.md").unwrap();

        let first = inbox.stage(PEER, &rel, &digest(b"mine"), b"mine").unwrap();
        let second = inbox
            .stage(NEAR, &rel, &digest(b"theirs"), b"theirs")
            .unwrap();

        let canonical_root = dunce::canonicalize(&inbox.root).unwrap();
        assert_eq!(first, canonical_root.join(DEST32).join("docs").join("a.md"));
        assert_eq!(
            second,
            canonical_root
                .join("abcdef01ffffffffffffffffffffffff")
                .join("docs")
                .join("a.md")
        );
        assert_eq!(
            first.file_name(),
            second.file_name(),
            "no hash suffix on either"
        );
        assert_eq!(fs::read(&first).unwrap(), b"mine");
        assert_eq!(fs::read(&second).unwrap(), b"theirs");
    }

    /// Prefix check on the parent's canonical path: the guard holds at the shallowest
    /// level a peer-named path can reach. When the peer's own `<dest32>` directory is a
    /// symlink leading outside the root, a stage of any name (one level or deep) is
    /// `Escaped` before anything is created or written at the link's target, and the
    /// error names no path.
    #[cfg(unix)]
    #[test]
    fn a_peer_directory_that_is_itself_a_link_outside_the_root_is_refused_before_any_write() {
        let tmp = TempDir::new("inbox-peer-dir-link");
        let inbox = staging(&tmp);
        let outside = tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&inbox.root).unwrap();
        std::os::unix::fs::symlink(&outside, inbox.root.join(DEST32)).unwrap();

        for text in ["a.md", "docs/a.md", "docs/deep/er/a.md"] {
            let rel = WirePath::parse(text).unwrap();
            let err = inbox.stage(PEER, &rel, &digest(b"x"), b"x").unwrap_err();
            assert!(matches!(err, StageError::Escaped), "{text}: {err}");
            assert!(!err.to_string().contains("docs"), "{err}");
            assert!(
                !err.to_string().contains(tmp.path.to_str().unwrap()),
                "{err}"
            );
        }
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing created or written through the link"
        );
        assert!(
            inbox
                .root
                .join(DEST32)
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted link is left as it was"
        );
        assert_eq!(files_under(&inbox.root), Vec::<PathBuf>::new());
    }

    /// Same sha256 means reuse, at the degenerate size: an empty inline file stages to an
    /// empty file at its name, a second stage of the same empty content reuses that path,
    /// and other bytes under the same name take the hash-suffixed sibling rather than
    /// filling the empty file in.
    #[test]
    fn an_empty_inline_file_stages_and_is_reused_like_any_other() {
        let tmp = TempDir::new("inbox-empty");
        let inbox = staging(&tmp);
        let rel = WirePath::parse("docs/empty.md").unwrap();
        let empty_sha = digest(b"");

        let first = inbox.stage(PEER, &rel, &empty_sha, b"").unwrap();
        let again = inbox.stage(PEER, &rel, &empty_sha, b"").unwrap();

        assert_eq!(first, again);
        assert_eq!(fs::read(&first).unwrap(), b"");
        assert_eq!(
            first,
            dunce::canonicalize(&inbox.root)
                .unwrap()
                .join(DEST32)
                .join("docs")
                .join("empty.md")
        );

        let other_sha = digest(b"filled");
        let filled = inbox.stage(PEER, &rel, &other_sha, b"filled").unwrap();
        assert_eq!(
            filled,
            first.with_file_name(format!("empty-{}.md", hex_lower(&other_sha[..4])))
        );
        assert_eq!(
            fs::read(&first).unwrap(),
            b"",
            "the empty file is not filled in"
        );
        assert_eq!(fs::read(&filled).unwrap(), b"filled");
        let mut found = files_under(&inbox.root);
        found.sort();
        let mut expected = vec![first, filled];
        expected.sort();
        assert_eq!(found, expected);
    }

    /// The operator's `mesh.fetch.inbox_dir` and every missing parent of it: the first
    /// stage into `<override>/<instance_id>` where only the override's grandparent
    /// exists creates each directory on the way down owner-only, in the mkdir itself,
    /// under `umask 0`; the one directory that existed beforehand keeps its own mode.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_missing_inbox_dir_and_its_missing_parents_are_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("inbox-override-parents");
        let existing = tmp.path.join("existing");
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        let override_dir = existing.join("deeper").join("inbox");
        assert!(!override_dir.parent().unwrap().exists());

        let inbox = InboxStaging::for_instance_under(
            Some(&override_dir),
            &tmp.path.join("cache-unused"),
            "inst-01",
        );
        assert_eq!(inbox.root(), override_dir.join("inst-01"));

        let staged = inbox
            .stage(
                PEER,
                &WirePath::parse("docs/sub/a.md").unwrap(),
                &digest(b"x"),
                b"x",
            )
            .unwrap();

        assert_eq!(mode_of(&staged), 0o600);
        let peer_dir = inbox.root().join(DEST32);
        for dir in [
            override_dir.parent().unwrap().to_path_buf(),
            override_dir.clone(),
            inbox.root().to_path_buf(),
            peer_dir.clone(),
            peer_dir.join("docs"),
            peer_dir.join("docs").join("sub"),
        ] {
            assert_eq!(mode_of(&dir), 0o700, "{}", dir.display());
        }
        assert_eq!(
            mode_of(&existing),
            0o755,
            "a pre-existing parent is not touched"
        );
        assert!(
            !tmp.path.join("cache-unused").exists(),
            "the cache dir is not consulted when an override is set"
        );
    }

    #[test]
    fn staged_files_lists_every_file_under_each_peer_directory_sorted() {
        let tmp = TempDir::new("inbox-staged-files");
        let inbox = staging(&tmp);
        for (rel, bytes) in [("docs/sub/b.md", &b"bb"[..]), ("a.txt", b"a")] {
            inbox
                .stage(PEER, &WirePath::parse(rel).unwrap(), &digest(bytes), bytes)
                .unwrap();
        }
        let other = "0123456789abcdef0123456789abcdef";
        fs::create_dir_all(inbox.root.join(other)).unwrap();
        fs::write(inbox.root.join(other).join("c.md"), "ccc").unwrap();
        fs::write(inbox.root.join(DEST32).join(".tmp-0001"), "partial").unwrap();
        fs::write(inbox.root.join("stray.txt"), "not under a peer").unwrap();

        let files = inbox.staged_files().unwrap().files;

        let listed: Vec<(&str, &str, u64)> = files
            .iter()
            .map(|file| (file.peer_dir.as_str(), file.path.as_str(), file.size))
            .collect();
        assert_eq!(
            listed,
            [
                (other, "c.md", 3),
                (DEST32, "a.txt", 1),
                (DEST32, "docs/sub/b.md", 2),
            ]
        );
        assert!(files.iter().all(|file| file.modified.is_some()));
    }

    #[test]
    fn staged_files_of_a_root_not_created_yet_is_empty() {
        let tmp = TempDir::new("inbox-staged-missing");
        let inbox = staging(&tmp);

        assert!(inbox.staged_files().unwrap().files.is_empty());
        assert!(!inbox.root.exists(), "listing writes nothing");
    }

    #[test]
    fn staged_files_never_follows_a_link() {
        let tmp = TempDir::new("inbox-staged-links");
        let inbox = staging(&tmp);
        let outside = tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        let peer_dir = inbox.root.join(DEST32);
        fs::create_dir_all(&peer_dir).unwrap();
        fs::write(peer_dir.join("kept.txt"), "kept").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, peer_dir.join("dir-link")).unwrap();
            symlink(outside.join("secret.txt"), peer_dir.join("file-link")).unwrap();
            symlink(&outside, inbox.root.join("peer-link")).unwrap();
            let linked_root = tmp.path.join("linked-root");
            symlink(&inbox.root, &linked_root).unwrap();
            assert!(InboxStaging::new(linked_root).staged_files().is_err());
        }

        let paths: Vec<String> = inbox
            .staged_files()
            .unwrap()
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();

        assert_eq!(paths, ["kept.txt"]);
    }

    #[test]
    fn staged_files_stop_at_the_bound_and_say_so() {
        let tmp = TempDir::new("inbox-staged-bound");
        let inbox = staging(&tmp);
        let peer_dir = inbox.root.join(DEST32);
        fs::create_dir_all(&peer_dir).unwrap();
        let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
        for name in names {
            fs::write(peer_dir.join(name), name).unwrap();
        }

        let cut = inbox.staged_files_within(3).unwrap();
        assert!(cut.truncated);
        let read: Vec<&str> = cut.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(read.len(), 2, "the peer directory and two files: {read:?}");
        assert!(read.is_sorted(), "{read:?}");
        assert!(read.iter().all(|path| names.contains(path)), "{read:?}");

        let whole = inbox.staged_files_within(5).unwrap();
        assert!(!whole.truncated);
        let read: Vec<&str> = whole.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(read, names);
    }

    #[test]
    fn staged_files_stop_among_the_peer_directories_with_no_file_read() {
        let tmp = TempDir::new("inbox-staged-bound-peers");
        let inbox = staging(&tmp);
        for peer in ["a", "b", "c"] {
            let dir = inbox.root.join(peer.repeat(32));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file.txt"), peer).unwrap();
        }

        let cut = inbox.staged_files_within(2).unwrap();

        assert!(cut.truncated);
        assert!(cut.files.is_empty(), "{:?}", cut.files);
    }

    #[test]
    fn a_path_removed_mid_walk_is_skipped_and_other_errors_stand() {
        let tmp = TempDir::new("inbox-staged-vanished");
        let gone = tmp.path.join("gone");

        assert!(unless_vanished(fs::read_dir(&gone)).unwrap().is_none());
        assert!(
            unless_vanished(fs::symlink_metadata(&gone))
                .unwrap()
                .is_none()
        );
        assert_eq!(unless_vanished(Ok(7)).unwrap(), Some(7));
        let denied: io::Result<()> = Err(io::ErrorKind::PermissionDenied.into());
        assert_eq!(
            unless_vanished(denied).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
