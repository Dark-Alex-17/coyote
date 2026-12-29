//! Where a work session's files live: one directory per requesting identity under
//! `work_root`, one session directory below it that is the run's cwd, and the reserved
//! directories in it that only the node writes, so path params and output collection
//! can stay inside the identity's area without following a link out of it.

use crate::mesh::fsio::read_capped_nofollow;
use crate::mesh::redact_hashes;
use crate::mesh::trust::parse_hash;
use crate::mesh::wire_path::{WIRE_PATH_MAX_SEGMENTS, WirePath};
use crate::mesh::work::isolation::WorkSessionKey;
#[cfg(unix)]
use crate::utils::dir_fd;
use crate::worker_run::protocol::WorkerTaskId;

#[cfg(not(unix))]
use anyhow::bail;
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use rns_transport::hash::AddressHash;
use std::fmt;
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

/// Session-level directories the node writes: run state, and the task inputs it
/// provisioned, which collecting would echo back to the requester as artifacts.
pub(crate) const RESERVED_DIRS: [&str; 2] = [".coyote-work", "inputs"];
pub(crate) const RUN_STATE_DIR: &str = RESERVED_DIRS[0];
pub(crate) const INPUTS_DIR: &str = RESERVED_DIRS[1];

/// Directory entries `collect_outputs` looks at before it stops walking.
const WALK_MAX_ENTRIES: usize = 65_536;

/// The identity dir and its session dir sit above the deepest path a session holds.
#[cfg(unix)]
const IDENTITY_TREE_MAX_DEPTH: usize = WIRE_PATH_MAX_SEGMENTS + 2;

/// Whether the directory name `name` is one of the `RESERVED_DIRS`, as `names_dir` judges.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    RESERVED_DIRS.iter().any(|dir| names_dir(name, dir))
}

/// Whether the directory name `name` reaches `dir`: equal after full Unicode case folding,
/// because case-insensitive filesystems alias `.COYOTE-WORK`, or `inputs` spelled with a
/// LONG S, to the real directory; or shaped like the 8.3 short name a Windows volume
/// generates for it.
pub(crate) fn names_dir(name: &str, dir: &str) -> bool {
    name.to_uppercase().to_lowercase() == dir || is_short_name_of(name, dir)
}

/// Whether `name` is `<prefix>~<digits>`, with any extension, where the prefix is how
/// Windows starts the 8.3 short name of `dir`: leading dots, spaces and dots dropped,
/// upper-cased, and cut so prefix, tilde and digits fit in eight characters. The hashed
/// form Windows falls back to after a few collisions is not matched; canonicalizing a
/// path on Windows yields long names, so a resolved path never carries a short one.
fn is_short_name_of(name: &str, dir: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let Some((prefix, digits)) = stem.split_once('~') else {
        return false;
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let basis: String = dir
        .trim_start_matches('.')
        .chars()
        .filter(|c| !matches!(c, '.' | ' '))
        .collect();
    let length = basis.len().min(7usize.saturating_sub(digits.len()));
    length > 0
        && prefix.len() == length
        && basis
            .get(..length)
            .is_some_and(|start| prefix.eq_ignore_ascii_case(start))
}

/// A path param that is not a plain relative path inside the work area. The peer's text
/// is never part of the message: it is untrusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidParams;

impl InvalidParams {
    /// The refusal reason on the wire.
    pub(crate) fn as_str(self) -> &'static str {
        "invalid_params"
    }
}

impl fmt::Display for InvalidParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("A path param is not a plain relative path inside the work area")
    }
}

impl std::error::Error for InvalidParams {}

/// A task's `inputs/<task>` dir, made by `WorkArea::create_inputs_dir`. On unix it holds
/// the directory open, so files land in it even if its path is swapped for a link later.
pub(crate) struct TaskInputs {
    #[cfg(unix)]
    dir: OwnedFd,
    #[cfg(not(unix))]
    dir: PathBuf,
}

impl TaskInputs {
    /// A new file `name` in the dir, open for writing; anything already named `name`,
    /// a link included, fails it.
    #[cfg(unix)]
    pub(crate) fn create_file(&self, name: &str) -> io::Result<File> {
        dir_fd::create_file_at(self.dir.as_fd(), name)
    }

    #[cfg(not(unix))]
    pub(crate) fn create_file(&self, name: &str) -> io::Result<File> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.dir.join(name))
    }
}

/// A file a run left in its session directory that matched the profile's outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Artifact {
    /// Relative to the session dir.
    pub(crate) path: WirePath,
    pub(crate) bytes: u64,
}

/// What `collect_outputs` found: the outputs it can serve, and how many matched outputs it
/// left out, so a reply can say they were withheld.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Collected {
    pub(crate) artifacts: Vec<Artifact>,
    pub(crate) skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkArea {
    identity_dir: PathBuf,
    session_dir: PathBuf,
    /// `<identity>/<session>`: the session dir relative to the work root.
    share_prefix: String,
}

impl WorkArea {
    /// `work_root` is `WorkerConfig::work_root`, so the default stays in one place.
    pub(crate) fn new(work_root: &Path, identity: &AddressHash, session: &WorkSessionKey) -> Self {
        let identity_dir = Self::identity_dir(work_root, identity);
        let session_dir = identity_dir.join(session.as_str());
        let identity = identity.to_hex_string();
        Self {
            identity_dir,
            session_dir,
            share_prefix: format!("{identity}/{}", session.as_str()),
        }
    }

    /// The directory every session of `identity` lives under.
    pub(crate) fn identity_dir(work_root: &Path, identity: &AddressHash) -> PathBuf {
        work_root.join(identity.to_hex_string())
    }

    /// Removes `identity`'s directory and every session in it without following a link:
    /// a link in its place is removed itself. A directory already gone is no error.
    pub(crate) fn remove_identity_dir(work_root: &Path, identity: &AddressHash) -> Result<()> {
        let dir = Self::identity_dir(work_root, identity);
        // A run can fill its session past the walk's bounds, which would keep the dir
        // forever. std's `remove_dir_all` takes the rest without following a link either,
        // and is given only an entry that is still a real directory.
        #[cfg(unix)]
        let removed = dir_fd::open_dir(work_root)
            .and_then(|root| {
                dir_fd::remove_entry_at(
                    root.as_fd(),
                    &identity.to_hex_string(),
                    IDENTITY_TREE_MAX_DEPTH,
                    WALK_MAX_ENTRIES,
                )
            })
            .or_else(|err| match fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&dir),
                _ => Err(err),
            });
        #[cfg(not(unix))]
        let removed = match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&dir),
            Ok(_) => fs::remove_file(&dir),
            Err(err) => Err(err),
        };
        match removed {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed.with_context(|| format!("Failed to remove '{}'", dir.display())),
        }
    }

    /// Every identity with a directory of its own directly under `work_root`, as
    /// `identity_dir` names it. A link, a file or any other name is passed over, and the
    /// listing stops after `WALK_MAX_ENTRIES` entries. A missing work root holds none.
    pub(crate) fn identity_dirs(work_root: &Path) -> Result<Vec<AddressHash>> {
        let entries = match fs::read_dir(work_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to list '{}'", work_root.display()));
            }
        };
        let mut identities = Vec::new();
        for (visited, entry) in entries.enumerate() {
            if visited >= WALK_MAX_ENTRIES {
                warn!("The work root listing stopped after {WALK_MAX_ENTRIES} entries");
                break;
            }
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(identity) = name.to_str().and_then(parse_hash) else {
                continue;
            };
            // An upper-case name parses too, but it is not the dir `identity_dir` names.
            if name.to_str() == Some(identity.to_hex_string().as_str()) {
                identities.push(identity);
            }
        }
        Ok(identities)
    }

    pub(crate) fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// `relative`, a path under the session dir, as the wire path a requester fetches it
    /// by when the work root is the share root.
    pub(crate) fn share_path(&self, relative: &WirePath) -> Result<WirePath> {
        WirePath::parse(&format!("{}/{}", self.share_prefix, relative.as_str()))
            .context("A work output has no wire path under the work root")
    }

    /// The requester's own directory, which holds every session of theirs.
    pub(crate) fn identity_root(&self) -> &Path {
        &self.identity_dir
    }

    /// `name`, a file directly in `identity_root()`, as the wire path a requester fetches
    /// it by when the work root is the share root.
    pub(crate) fn identity_share_path(&self, name: &WirePath) -> Result<WirePath> {
        let identity = self.share_prefix.split('/').next().unwrap_or_default();
        WirePath::parse(&format!("{identity}/{}", name.as_str()))
            .context("A work file has no wire path under the work root")
    }

    pub(crate) fn inputs_dir(&self, task: &WorkerTaskId) -> PathBuf {
        self.session_dir.join(INPUTS_DIR).join(task.as_segment())
    }

    /// Makes `inputs/<task>` under the session dir, which an earlier run of the session
    /// could have planted links in, or a process still in the session's box can swap.
    /// `inputs` is made or reused only as a real directory, and the task's dir must not
    /// exist in any form, so nothing is created through a link.
    pub(crate) fn create_inputs_dir(&self, task: &WorkerTaskId) -> Result<TaskInputs> {
        let dir = self.inputs_dir(task);
        #[cfg(unix)]
        let handle = {
            let session = dir_fd::open_dir(&self.session_dir).with_context(|| {
                format!("Failed to open '{}'", self.session_dir.display())
            })?;
            let inputs = open_or_make_dir_at(session.as_fd(), INPUTS_DIR).with_context(|| {
                format!("Failed to open '{}'", self.session_dir.join(INPUTS_DIR).display())
            })?;
            dir_fd::make_dir_at(inputs.as_fd(), task.as_str())
                .and_then(|()| dir_fd::open_dir_at(inputs.as_fd(), task.as_str()))
                .with_context(|| format!("Failed to create '{}'", dir.display()))?
        };
        // Outside unix there is no openat, so here and in `remove_inputs_dir` each step
        // resolves the path again after the check; a link swapped in between is followed.
        #[cfg(not(unix))]
        let handle = {
            let inputs = self.session_dir.join(INPUTS_DIR);
            match fs::symlink_metadata(&inputs) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => bail!("'{}' is not a directory", inputs.display()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&inputs)
                        .with_context(|| format!("Failed to create '{}'", inputs.display()))?
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("Failed to inspect '{}'", inputs.display()));
                }
            }
            fs::create_dir(&dir)
                .with_context(|| format!("Failed to create '{}'", dir.display()))?;
            dir
        };
        Ok(TaskInputs { dir: handle })
    }

    /// Removes `inputs/<task>` without following a link: a link in its place is removed
    /// itself, and nothing is removed when `inputs` is not a real directory.
    pub(crate) fn remove_inputs_dir(&self, task: &WorkerTaskId) -> Result<()> {
        let dir = self.inputs_dir(task);
        #[cfg(unix)]
        let removed = dir_fd::open_dir(&self.session_dir)
            .and_then(|session| dir_fd::open_dir_at(session.as_fd(), INPUTS_DIR))
            .and_then(|inputs| {
                dir_fd::remove_entry_at(
                    inputs.as_fd(),
                    task.as_str(),
                    WIRE_PATH_MAX_SEGMENTS,
                    WALK_MAX_ENTRIES,
                )
            });
        #[cfg(not(unix))]
        let removed = {
            let inputs = self.session_dir.join(INPUTS_DIR);
            match fs::symlink_metadata(&inputs) {
                Ok(metadata) if metadata.is_dir() => match fs::symlink_metadata(&dir) {
                    Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&dir),
                    Ok(_) => fs::remove_file(&dir),
                    Err(err) => Err(err),
                },
                Ok(_) => bail!("'{}' is not a directory", inputs.display()),
                Err(err) => Err(err),
            }
        };
        match removed {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed.with_context(|| format!("Failed to remove '{}'", dir.display())),
        }
    }

    /// A directory only: callers join the outcome file name onto it.
    pub(crate) fn outcome_dir(&self, task: &WorkerTaskId) -> PathBuf {
        self.session_dir.join(RUN_STATE_DIR).join(task.as_segment())
    }

    /// Whether `path`, taken RELATIVE TO THE SESSION DIR, lies in a reserved directory:
    /// its first normal component is a name `is_reserved_name` accepts. A name that is
    /// not UTF-8 cannot fold to one.
    pub(crate) fn is_reserved(path: &Path) -> bool {
        path.components()
            .find_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .and_then(|first| first.to_str())
            .is_some_and(is_reserved_name)
    }

    /// Confines `param` within this area's session dir; see `confine_in`.
    pub(crate) fn confine(&self, param: &str) -> Result<WirePath, InvalidParams> {
        confine_in(&self.session_dir, param)
    }

    /// The regular files under the session dir whose `/`-joined relative path matches one
    /// of `globs`, sorted by path. Symlinks and reserved directories are never entered or
    /// read, and a file over `cap` bytes is skipped. An invalid glob is an error, so a
    /// broken profile is reported instead of silently collecting nothing.
    /// The walk visits at most `WALK_MAX_ENTRIES` entries and descends no deeper than the
    /// wire path segment limit.
    /// `skipped` counts the matched files over `cap`, changed, unreadable or with no wire
    /// path, and, when the walk stops at the entry limit, the matched files left in the
    /// directory it stopped in. Matches in directories the walk never reached cannot be
    /// counted without the walk the limit bounds, so they go uncounted.
    /// Call it only once the runs bridge reports the run finished or killed and, for a box
    /// run, after `kill_in_box` and `stop`, so no process of the run can still swap a path.
    /// A caller that opens a returned path again opens it no-follow.
    pub(crate) fn collect_outputs<'a>(
        &self,
        globs: impl IntoIterator<Item = &'a str>,
        cap: u64,
    ) -> Result<Collected> {
        self.collect_outputs_within(globs, cap, WALK_MAX_ENTRIES)
    }

    fn collect_outputs_within<'a>(
        &self,
        globs: impl IntoIterator<Item = &'a str>,
        cap: u64,
        max_entries: usize,
    ) -> Result<Collected> {
        let globs = compile(globs)?;
        let mut collected = Collected::default();
        let mut pending = vec![(self.session_dir.clone(), String::new(), 0usize)];
        let mut visited = 0usize;
        let mut depth_limit_logged = false;
        'walk: while let Some((dir, prefix, depth)) = pending.pop() {
            if depth > 0
                && !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_dir())
            {
                debug!("A work area directory changed type before it was walked");
                continue;
            }
            let mut entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) => {
                    debug!(
                        "A work area directory was not walked: {}",
                        redact_hashes(&err.kind().to_string())
                    );
                    continue;
                }
            };
            while let Some(entry) = entries.next() {
                visited += 1;
                if visited > max_entries {
                    warn!("The work area walk stopped after {max_entries} entries");
                    collected.skipped += std::iter::once(entry)
                        .chain(entries.by_ref())
                        .filter(|entry| Self::is_matched_file(entry, &prefix, depth, &globs))
                        .count();
                    break 'walk;
                }
                let Ok(entry) = entry else { continue };
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if file_type.is_symlink() || (depth == 0 && Self::is_reserved(Path::new(name))) {
                    continue;
                }
                let relative = join_relative(&prefix, name);
                if file_type.is_dir() {
                    if depth + 1 < WIRE_PATH_MAX_SEGMENTS {
                        pending.push((entry.path(), relative, depth + 1));
                    } else if !depth_limit_logged {
                        warn!(
                            "A work area directory was not walked: its entries would exceed \
                             {WIRE_PATH_MAX_SEGMENTS} path segments"
                        );
                        depth_limit_logged = true;
                    }
                } else if file_type.is_file() && globs.is_match(&relative) {
                    let Ok(path) = WirePath::parse(&relative) else {
                        collected.skipped += 1;
                        continue;
                    };
                    let probed = fs::symlink_metadata(entry.path());
                    if !probed.is_ok_and(|metadata| metadata.is_file() && metadata.len() <= cap) {
                        debug!("A work output was not collected: it is over the cap or changed");
                        collected.skipped += 1;
                        continue;
                    }
                    match read_capped_nofollow(&entry.path(), cap) {
                        Ok(bytes) => collected.artifacts.push(Artifact {
                            path,
                            bytes: bytes.len() as u64,
                        }),
                        Err(err) => {
                            debug!(
                                "A work output was not collected: {}",
                                redact_hashes(&err.to_string())
                            );
                            collected.skipped += 1;
                        }
                    }
                }
            }
        }
        collected
            .artifacts
            .sort_by(|a, b| a.path.segments().cmp(b.path.segments()));
        Ok(collected)
    }

    /// Whether `entry`, listed in the directory at `prefix` and `depth`, is a regular file
    /// the walk would have matched against `globs`.
    fn is_matched_file(
        entry: &io::Result<fs::DirEntry>,
        prefix: &str,
        depth: usize,
        globs: &GlobSet,
    ) -> bool {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        entry.file_type().is_ok_and(|file_type| file_type.is_file())
            && !(depth == 0 && Self::is_reserved(Path::new(name)))
            && globs.is_match(join_relative(prefix, name))
    }
}

fn join_relative(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// `param` as a path relative to `session_dir`, refused when it is not a wire path, lies
/// in a reserved directory, or passes through a symlink that exists now. A tail that does
/// not exist yet is accepted, since a param may name a file the run creates. Callers open
/// the confined path no-follow at use.
pub(crate) fn confine_in(session_dir: &Path, param: &str) -> Result<WirePath, InvalidParams> {
    let wire = WirePath::parse(param).map_err(|_| InvalidParams)?;
    if WorkArea::is_reserved(&wire.to_relative_path()) {
        return Err(InvalidParams);
    }
    let mut current = session_dir.to_path_buf();
    for segment in wire.segments() {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Err(InvalidParams),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err(InvalidParams),
        }
    }
    Ok(wire)
}

/// The directory `name` in `dir`, made private if missing; a link or a file in its place
/// is refused.
#[cfg(unix)]
fn open_or_make_dir_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    match dir_fd::make_dir_at(dir, name) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
        _ => {}
    }
    dir_fd::open_dir_at(dir, name)
}

fn compile<'a>(globs: impl IntoIterator<Item = &'a str>) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in globs {
        set.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .with_context(|| format!("Work output pattern `{pattern}` is not a valid glob"))?,
        );
    }
    set.build()
        .context("Failed to compile the work output patterns")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::WorkerConfig;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::work::isolation::IsolationKind;
    use crate::source_scan;

    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";
    const DESTINATION: &str = "00112233445566778899aabbccddeeff";
    const CAP: u64 = 64;

    fn session_key() -> WorkSessionKey {
        WorkSessionKey::new(
            &parse_hash(IDENTITY).unwrap(),
            &parse_hash(DESTINATION).unwrap(),
            "thread-one",
            IsolationKind::Box,
        )
    }

    fn area(tmp: &TempDir) -> WorkArea {
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        let area = WorkArea::new(&work_root, &parse_hash(IDENTITY).unwrap(), &session_key());
        fs::create_dir_all(area.session_dir()).unwrap();
        area
    }

    fn task(id: &str) -> WorkerTaskId {
        WorkerTaskId::parse(id).unwrap()
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn collected(area: &WorkArea, globs: &[&str]) -> Vec<(Vec<String>, u64)> {
        area.collect_outputs(globs.iter().copied(), CAP)
            .unwrap()
            .artifacts
            .into_iter()
            .map(|artifact| {
                let segments = artifact.path.segments().map(str::to_string).collect();
                (segments, artifact.bytes)
            })
            .collect()
    }

    fn production_hits(roots: &[&Path], needle: &str) -> Vec<(String, String)> {
        let mut hits = Vec::new();
        for path in source_scan::rust_files(roots) {
            for line in source_scan::production_code(&path) {
                if line.contains(needle) {
                    hits.push((source_scan::crate_relative(&path), line.trim().to_string()));
                }
            }
        }
        hits
    }

    #[test]
    fn the_layout_nests_session_under_identity_under_work_root() {
        let tmp = TempDir::new("work-area-layout");
        let area = area(&tmp);
        let key = session_key();
        let identity = tmp.path.join("mesh").join("work").join(IDENTITY);
        let session = identity.join(key.as_str());
        assert_eq!(
            WorkArea::identity_dir(
                &tmp.path.join("mesh").join("work"),
                &parse_hash(IDENTITY).unwrap()
            ),
            identity
        );
        assert_eq!(area.session_dir(), session);
        assert_eq!(
            area.inputs_dir(&task("abc123")),
            session.join("inputs").join("abc123")
        );
        assert_eq!(
            area.outcome_dir(&task("abc123")),
            session.join(".coyote-work").join("abc123")
        );
    }

    #[test]
    fn the_outcome_dir_ends_with_the_task_id() {
        let tmp = TempDir::new("work-area-outcome");
        let dir = area(&tmp).outcome_dir(&task("abc123"));
        assert_eq!(dir.file_name().unwrap(), "abc123");
    }

    #[test]
    fn a_component_windows_would_misread_is_no_task_id_and_no_param() {
        let tmp = TempDir::new("work-area-windows-components");
        let area = area(&tmp);
        for text in [
            "C:", "C:x", "t:x", "...", ".", "..", "CON", "nul.txt", "a.", "a ",
        ] {
            assert!(WirePath::parse(text).is_err(), "{text:?}");
            assert_eq!(area.confine(text), Err(InvalidParams), "{text:?}");
            assert_eq!(
                area.confine(&format!("out/{text}")),
                Err(InvalidParams),
                "{text:?}"
            );
        }
    }

    #[test]
    fn reserved_dirs_are_reserved_in_any_case_and_below() {
        for reserved in RESERVED_DIRS {
            assert!(WorkArea::is_reserved(Path::new(reserved)), "{reserved}");
            let upper = reserved.to_ascii_uppercase();
            assert!(WorkArea::is_reserved(Path::new(&upper)), "{upper}");
            let nested = Path::new(reserved).join("t").join("file");
            assert!(WorkArea::is_reserved(&nested), "{}", nested.display());
        }
        assert!(!WorkArea::is_reserved(Path::new("out/result.txt")));
        assert!(!WorkArea::is_reserved(Path::new("out/inputs/x")));
        assert!(!WorkArea::is_reserved(Path::new("out/.coyote-work")));
    }

    #[test]
    fn reserved_dirs_are_reserved_under_unicode_case_folding() {
        assert!(WorkArea::is_reserved(Path::new("input\u{17F}")));
        assert!(WorkArea::is_reserved(Path::new("input\u{17F}/t/x")));
        assert!(WorkArea::is_reserved(Path::new(".coyote-wor\u{212A}")));
        let tmp = TempDir::new("work-area-confine-fold");
        assert_eq!(area(&tmp).confine("input\u{17F}/t/x"), Err(InvalidParams));
    }

    #[test]
    fn reserved_dirs_are_reserved_under_their_windows_short_names() {
        for short in [
            "COYOTE~1",
            "coyote~2",
            "COYOT~10",
            "INPUTS~1",
            "Inputs~3.dir",
        ] {
            assert!(is_reserved_name(short), "{short}");
            assert!(
                WorkArea::is_reserved(&Path::new(short).join("t")),
                "{short}"
            );
        }
        for name in [
            "INPUT~1",
            "INPUTS~",
            "INPUTS~X",
            "INPUTS~12",
            "OUT~1",
            "~1",
            "INPUTS1",
        ] {
            assert!(!is_reserved_name(name), "{name}");
        }
    }

    #[test]
    fn confine_refuses_escapes_and_reserved_paths() {
        let tmp = TempDir::new("work-area-confine-refuse");
        let area = area(&tmp);
        for param in [
            "/etc/passwd",
            "a/../../x",
            ".coyote-work/t/outcome.json",
            "inputs/x",
            ".COYOTE-WORK/x",
        ] {
            assert_eq!(area.confine(param), Err(InvalidParams), "{param}");
        }
    }

    #[test]
    fn confine_accepts_existing_and_not_yet_existing_relative_paths() {
        let tmp = TempDir::new("work-area-confine-accept");
        let area = area(&tmp);
        write(&area.session_dir().join("data").join("in.csv"), b"x");
        for param in ["data/in.csv", "data/new/out.csv", "fresh.txt"] {
            assert_eq!(
                area.confine(param),
                Ok(WirePath::parse(param).unwrap()),
                "{param}"
            );
            assert_eq!(
                confine_in(area.session_dir(), param),
                area.confine(param),
                "{param}"
            );
        }
    }

    #[test]
    fn invalid_params_names_the_wire_reason_and_not_the_param() {
        let tmp = TempDir::new("work-area-invalid-params");
        let refusal = area(&tmp).confine("/etc/passwd").unwrap_err();
        assert_eq!(refusal.as_str(), "invalid_params");
        assert!(!refusal.to_string().contains("passwd"));
    }

    #[cfg(unix)]
    #[test]
    fn confine_refuses_a_path_through_a_symlink() {
        let tmp = TempDir::new("work-area-confine-symlink");
        let area = area(&tmp);
        let outside = tmp.path.join("outside");
        write(&outside.join("secret.txt"), b"secret");
        std::os::unix::fs::symlink(&outside, area.session_dir().join("escape")).unwrap();
        assert_eq!(area.confine("escape/secret.txt"), Err(InvalidParams));
        assert_eq!(area.confine("escape/new.txt"), Err(InvalidParams));
        assert_eq!(area.confine("escape"), Err(InvalidParams));
    }

    #[test]
    fn the_inputs_dir_is_made_new_and_removed_whole() {
        let tmp = TempDir::new("work-area-inputs");
        let area = area(&tmp);
        let made = area.inputs_dir(&task("t1"));
        let inputs = area.create_inputs_dir(&task("t1")).unwrap();
        inputs.create_file("00.txt").unwrap();
        write(&made.join("sub").join("01.txt"), b"notes");
        assert!(made.join("00.txt").is_file());
        assert!(inputs.create_file("00.txt").is_err());
        area.create_inputs_dir(&task("t2")).unwrap();

        assert!(area.create_inputs_dir(&task("t1")).is_err());
        area.remove_inputs_dir(&task("t1")).unwrap();
        assert!(!made.exists());
        assert!(area.inputs_dir(&task("t2")).is_dir());
        area.remove_inputs_dir(&task("t1")).unwrap();
    }

    #[test]
    fn removing_the_identity_dir_takes_every_session_and_leaves_other_identities() {
        let tmp = TempDir::new("work-area-identity-remove");
        let area = area(&tmp);
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        let identity = parse_hash(IDENTITY).unwrap();
        let other = work_root.join(DESTINATION);
        write(&area.session_dir().join("out").join("a.txt"), b"a");
        write(&other.join("kept.txt"), b"kept");

        WorkArea::remove_identity_dir(&work_root, &identity).unwrap();

        assert!(!WorkArea::identity_dir(&work_root, &identity).exists());
        assert!(other.join("kept.txt").is_file());
        WorkArea::remove_identity_dir(&work_root, &identity).unwrap();
        WorkArea::remove_identity_dir(&tmp.path.join("no-work-root"), &identity).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_identity_dir_that_is_a_symlink_is_removed_without_following_it() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("work-area-identity-symlink");
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        let identity = parse_hash(IDENTITY).unwrap();
        let outside = tmp.path.join("outside");
        write(&outside.join("kept.txt"), b"kept");
        fs::create_dir_all(&work_root).unwrap();
        symlink(&outside, WorkArea::identity_dir(&work_root, &identity)).unwrap();

        WorkArea::remove_identity_dir(&work_root, &identity).unwrap();

        assert!(fs::symlink_metadata(WorkArea::identity_dir(&work_root, &identity)).is_err());
        assert!(outside.join("kept.txt").is_file());
    }

    #[test]
    fn the_identity_dirs_are_the_dirs_named_by_an_identity_and_nothing_else() {
        let tmp = TempDir::new("work-area-identity-dirs");
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        assert_eq!(WorkArea::identity_dirs(&work_root).unwrap(), vec![]);
        let identity = parse_hash(IDENTITY).unwrap();
        fs::create_dir_all(WorkArea::identity_dir(&work_root, &identity)).unwrap();
        fs::create_dir_all(work_root.join("not-an-identity")).unwrap();
        fs::create_dir_all(work_root.join("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")).unwrap();
        write(&work_root.join(DESTINATION), b"a file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            tmp.path.join("outside"),
            work_root.join("ffffffffffffffffffffffffffffffff"),
        )
        .unwrap();

        assert_eq!(WorkArea::identity_dirs(&work_root).unwrap(), vec![identity]);
    }

    #[cfg(unix)]
    #[test]
    fn an_identity_dir_nested_deeper_than_the_walk_goes_is_still_removed() {
        let tmp = TempDir::new("work-area-identity-deep");
        let area = area(&tmp);
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        let identity = parse_hash(IDENTITY).unwrap();
        let deep = (0..IDENTITY_TREE_MAX_DEPTH)
            .fold(area.session_dir().to_path_buf(), |dir, _| dir.join("d"));
        write(&deep.join("a.txt"), b"a");

        WorkArea::remove_identity_dir(&work_root, &identity).unwrap();

        assert!(fs::symlink_metadata(WorkArea::identity_dir(&work_root, &identity)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inputs_are_never_made_or_removed_through_a_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("work-area-inputs-symlink");
        let area = area(&tmp);
        let outside = tmp.path.join("outside");
        write(&outside.join("t1").join("kept.txt"), b"kept");
        symlink(&outside, area.session_dir().join("inputs")).unwrap();

        assert!(area.create_inputs_dir(&task("t2")).is_err());
        assert!(area.remove_inputs_dir(&task("t1")).is_err());
        assert!(!outside.join("t2").exists());
        assert!(outside.join("t1").join("kept.txt").is_file());

        fs::remove_file(area.session_dir().join("inputs")).unwrap();
        fs::create_dir(area.session_dir().join("inputs")).unwrap();
        symlink(outside.join("t1"), area.inputs_dir(&task("t1"))).unwrap();
        assert!(area.create_inputs_dir(&task("t1")).is_err());
        area.remove_inputs_dir(&task("t1")).unwrap();
        assert!(fs::symlink_metadata(area.inputs_dir(&task("t1"))).is_err());
        assert!(outside.join("t1").join("kept.txt").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn staging_and_removal_stay_in_the_inputs_dir_after_it_is_swapped_for_a_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("work-area-inputs-swap");
        let area = area(&tmp);
        let outside = tmp.path.join("outside");
        write(&outside.join("t1").join("kept.txt"), b"kept");
        let staged = area.create_inputs_dir(&task("t1")).unwrap();
        let inputs = area.session_dir().join("inputs");
        let moved = area.session_dir().join("moved");
        fs::rename(&inputs, &moved).unwrap();
        symlink(&outside, &inputs).unwrap();

        staged.create_file("00.txt").unwrap();
        assert!(moved.join("t1").join("00.txt").is_file());
        assert!(area.remove_inputs_dir(&task("t1")).is_err());
        assert!(area.create_inputs_dir(&task("t2")).is_err());

        let entries = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(entries(&outside), ["t1"]);
        assert_eq!(entries(&outside.join("t1")), ["kept.txt"]);
    }

    #[test]
    fn collect_outputs_returns_matching_files_with_sizes_in_path_order() {
        let tmp = TempDir::new("work-area-collect");
        let area = area(&tmp);
        let session = area.session_dir();
        write(&session.join("out").join("result.txt"), b"hello");
        write(&session.join("a").join("b.txt"), b"abc");
        write(&session.join("notes.md"), b"not matched");
        assert_eq!(
            collected(&area, &["**/*.txt"]),
            vec![
                (vec!["a".to_string(), "b.txt".to_string()], 3),
                (vec!["out".to_string(), "result.txt".to_string()], 5),
            ]
        );
    }

    #[test]
    fn collect_outputs_skips_reserved_dirs_and_files_over_the_cap() {
        let tmp = TempDir::new("work-area-collect-skip");
        let area = area(&tmp);
        let session = area.session_dir();
        write(&session.join("kept.txt"), b"kept");
        write(&session.join("big.txt"), &[b'x'; CAP as usize + 1]);
        write(
            &session.join(".coyote-work").join("t").join("outcome.json"),
            b"{}",
        );
        write(&session.join("inputs").join("t").join("in.txt"), b"input");
        assert_eq!(
            collected(&area, &["**"]),
            vec![(vec!["kept.txt".to_string()], 4)]
        );
        assert_eq!(area.collect_outputs(["**"], CAP).unwrap().skipped, 1);
    }

    #[cfg(unix)]
    #[test]
    fn collect_outputs_never_follows_symlinked_files_or_dirs() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("work-area-collect-symlink");
        let area = area(&tmp);
        let session = area.session_dir();
        let outside = tmp.path.join("outside");
        write(&outside.join("secret.txt"), b"secret");
        write(&session.join("out").join("result.txt"), b"hello");
        symlink(outside.join("secret.txt"), session.join("leak.txt")).unwrap();
        symlink(&outside, session.join("leakdir")).unwrap();
        symlink(session.join("out"), session.join("again")).unwrap();
        symlink(
            session.join("out").join("result.txt"),
            session.join("copy.txt"),
        )
        .unwrap();
        assert_eq!(
            collected(&area, &["**"]),
            vec![(vec!["out".to_string(), "result.txt".to_string()], 5)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_outputs_skips_a_fifo_without_waiting_for_a_writer() {
        let tmp = TempDir::new("work-area-collect-fifo");
        let area = area(&tmp);
        let session = area.session_dir();
        write(&session.join("kept.txt"), b"kept");
        let made = std::process::Command::new("mkfifo")
            .arg(session.join("pipe.txt"))
            .status()
            .unwrap();
        assert!(made.success(), "{made}");

        assert_eq!(
            collected(&area, &["*.txt"]),
            vec![(vec!["kept.txt".to_string()], 4)]
        );
    }

    #[test]
    fn collect_outputs_refuses_an_invalid_glob() {
        let tmp = TempDir::new("work-area-collect-glob");
        assert!(area(&tmp).collect_outputs(["out/["], CAP).is_err());
    }

    #[test]
    fn collect_outputs_stops_after_the_entry_limit() {
        let tmp = TempDir::new("work-area-collect-entries");
        let area = area(&tmp);
        let planted: Vec<String> = (0..10).map(|n| format!("f{n}.txt")).collect();
        for name in &planted {
            write(&area.session_dir().join(name), b"x");
        }
        let Collected { artifacts, skipped } =
            area.collect_outputs_within(["**"], CAP, 4).unwrap();
        assert_eq!(artifacts.len(), 4);
        assert_eq!(skipped, planted.len() - 4);
        for artifact in &artifacts {
            let segments: Vec<&str> = artifact.path.segments().collect();
            assert_eq!(segments.len(), 1, "{segments:?}");
            assert!(
                planted.iter().any(|name| name == segments[0]),
                "{segments:?}"
            );
        }
    }

    #[test]
    fn collect_outputs_stops_at_the_wire_path_segment_limit() {
        let tmp = TempDir::new("work-area-collect-depth");
        let area = area(&tmp);
        let mut deepest_dir = area.session_dir().to_path_buf();
        for _ in 0..WIRE_PATH_MAX_SEGMENTS - 1 {
            deepest_dir.push("d");
        }
        write(&deepest_dir.join("f.txt"), b"at");
        write(&deepest_dir.join("d").join("g.txt"), b"below");
        let mut at_limit = vec!["d".to_string(); WIRE_PATH_MAX_SEGMENTS - 1];
        at_limit.push("f.txt".to_string());
        assert_eq!(collected(&area, &["**"]), vec![(at_limit, 2)]);
    }

    /// Two chains each reach the segment limit, and each one's deepest walkable directory
    /// holds a file and a too-deep directory full of entries. The entry budget is exactly
    /// what the walk needs when it never descends past the limit. A walk that descended
    /// would spend the budget in whichever chain it took first and never reach the other
    /// chain's file, in either read_dir order.
    #[test]
    fn collect_outputs_never_descends_past_the_segment_limit() {
        const TOO_DEEP_ENTRIES: usize = 20;
        let tmp = TempDir::new("work-area-collect-descent");
        let area = area(&tmp);
        let mut expected = Vec::new();
        for top in ["a", "b"] {
            let mut segments = vec![top.to_string()];
            segments.extend(vec!["d".to_string(); WIRE_PATH_MAX_SEGMENTS - 2]);
            let deepest_dir = area
                .session_dir()
                .join(segments.iter().collect::<PathBuf>());
            write(&deepest_dir.join("f.txt"), b"at");
            for n in 0..TOO_DEEP_ENTRIES {
                write(&deepest_dir.join("deep").join(format!("{n}")), b"x");
            }
            segments.push("f.txt".to_string());
            expected.push((segments, 2));
        }
        // The session root lists `a` and `b`; each chain lists one entry per directory
        // down to its deepest one, which lists `f.txt` and `deep`.
        let budget = 2 + 2 * WIRE_PATH_MAX_SEGMENTS;
        let collected: Vec<(Vec<String>, u64)> = area
            .collect_outputs_within(["**"], CAP, budget)
            .unwrap()
            .artifacts
            .into_iter()
            .map(|artifact| {
                let segments = artifact.path.segments().map(str::to_string).collect();
                (segments, artifact.bytes)
            })
            .collect();
        assert_eq!(collected, expected);
    }

    #[test]
    fn collect_outputs_sorts_by_path_segments_not_by_creation_order() {
        let tmp = TempDir::new("work-area-collect-sort");
        let area = area(&tmp);
        let session = area.session_dir();
        for relative in ["z.txt", "m/b.txt", "a.txt", "m/a.txt", "b/z.txt"] {
            write(&session.join(relative), b"x");
        }
        let paths: Vec<Vec<String>> = collected(&area, &["**"])
            .into_iter()
            .map(|(segments, _)| segments)
            .collect();
        let expected: Vec<Vec<String>> = [
            vec!["a.txt"],
            vec!["b", "z.txt"],
            vec!["m", "a.txt"],
            vec!["m", "b.txt"],
            vec!["z.txt"],
        ]
        .into_iter()
        .map(|segments| segments.into_iter().map(str::to_string).collect())
        .collect();
        assert_eq!(paths, expected);
    }

    #[test]
    fn collect_outputs_treats_reserved_names_as_reserved_only_at_the_session_root() {
        let tmp = TempDir::new("work-area-collect-reserved-depth");
        let area = area(&tmp);
        let session = area.session_dir();
        write(&session.join("out").join("inputs").join("x.txt"), b"in");
        write(&session.join("out").join(".coyote-work").join("x"), b"run");
        write(&session.join("INPUTS").join("y.txt"), b"y");
        write(&session.join(".COYOTE-WORK").join("y"), b"y");
        let long_s = session.join("input\u{17F}");
        if fs::create_dir(&long_s).is_ok() {
            write(&long_s.join("y.txt"), b"y");
        }
        assert_eq!(
            collected(&area, &["**"]),
            vec![
                (
                    vec![
                        "out".to_string(),
                        ".coyote-work".to_string(),
                        "x".to_string()
                    ],
                    3
                ),
                (
                    vec!["out".to_string(), "inputs".to_string(), "x.txt".to_string()],
                    2
                ),
            ]
        );
    }

    #[test]
    fn the_worker_box_prefix_is_spelled_only_in_its_constant() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let hits = production_hits(
            &[&root.join("src").join("mesh").join("work")],
            concat!("coy", "ote-work-"),
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].0, "src/mesh/work/isolation.rs");
        assert!(hits[0].1.contains("const WORKER_BOX_PREFIX"), "{hits:?}");
    }

    #[test]
    fn the_run_state_dir_is_spelled_only_in_reserved_dirs() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let hits = production_hits(&[&root.join("src")], concat!(".coyote", "-work"));
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].0, "src/mesh/work/area.rs");
        assert!(hits[0].1.contains("const RESERVED_DIRS"), "{hits:?}");
    }
}
