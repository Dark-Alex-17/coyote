//! Own and received artifact storage on disk.
//!
//! ```text
//! artifacts/
//!   own/<id>/meta.json                   OwnMeta, never sent
//!   own/<id>/v<N>/manifest.json          the manifest of version N
//!   own/<id>/v<N>/f<K>                   file K of that manifest
//!   received/<peer>/<id>/offer.json      the peer's latest offer
//!   received/<peer>/<id>/v<N>/...        at most one fetched copy, shaped like own/
//!   view/<hex>.html                      viewer pages, pruned after a day
//! ```
//!
//! Every name on disk is generated: a logical file name lives only inside manifest.json,
//! so a manifest cannot choose a path. A symlink at any component from the root down is
//! refused, and every existing path must resolve to exactly its own segments under the
//! canonical root. `write_version` is the one way versions get in and `load` and
//! `load_file` the only ways content gets out, and all verify each file against its
//! manifest.

use super::local::LocalCopy;
use super::manifest::{
    CheckedManifest, MANIFEST_FORMAT, ManifestRule, Origin, RawFile, RawManifest, VerifiedArtifact,
    VerifiedFile,
};
use super::{ArtifactId, Kind, Offer, OwnMeta, hex_lower};
use crate::mesh::fsio::{canonicalize, refuse_symlink, write_atomically};
use crate::mesh::identity::create_private_dir;
use crate::mesh::text::canonical_hash;
use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Most offers kept from one peer. Past it the oldest offer with no fetched copy goes.
pub(crate) const MAX_OFFERS_PER_PEER: usize = 256;
const OWN_VERSIONS_KEPT: usize = 5;
const RECEIVED_VERSIONS_KEPT: usize = 1;
/// Largest manifest.json, meta.json or offer.json read back; a manifest at every cap
/// stays well under it.
const JSON_MAX_BYTES: u64 = 64 * 1024;
/// A temp version directory older than this was left by an interrupted writer; a
/// younger one may still be filling in for another process and is left alone.
const STALE_TEMP_VERSION_AGE: Duration = Duration::from_secs(60 * 60);
const OWN: &str = "own";
const RECEIVED: &str = "received";
const VIEW: &str = "view";
const MANIFEST_FILE: &str = "manifest.json";
const META_FILE: &str = "meta.json";
const OFFER_FILE: &str = "offer.json";

pub(crate) struct Store {
    root: PathBuf,
}

/// One artifact's directory under the root, how many versions it keeps, and whose
/// manifests it holds.
struct ArtifactDir {
    id: ArtifactId,
    segments: Vec<String>,
    keep: usize,
    origin: Origin,
}

impl ArtifactDir {
    fn own(id: &ArtifactId) -> Self {
        Self {
            id: id.clone(),
            segments: vec![OWN.to_string(), id.to_string()],
            keep: OWN_VERSIONS_KEPT,
            origin: Origin::Local,
        }
    }

    fn received(peer: &str, id: &ArtifactId) -> Self {
        Self {
            id: id.clone(),
            segments: vec![RECEIVED.to_string(), peer.to_string(), id.to_string()],
            keep: RECEIVED_VERSIONS_KEPT,
            origin: Origin::Peer {
                dest: peer.to_string(),
            },
        }
    }

    fn child(&self, names: &[&str]) -> Vec<String> {
        let mut segments = self.segments.clone();
        segments.extend(names.iter().map(|name| name.to_string()));
        segments
    }
}

fn version_name(version: u32) -> String {
    format!("v{version}")
}

fn parse_version_name(name: &str) -> Option<u32> {
    let version: u32 = name.strip_prefix('v')?.parse().ok()?;
    (version >= 1 && version_name(version) == name).then_some(version)
}

/// Whether `name` has the shape `write_version` gives a version while it is written,
/// `v<digits>.tmp-<hex>`.
fn is_temp_version_name(name: &str) -> bool {
    let Some((version, suffix)) = name.split_once(".tmp-") else {
        return false;
    };
    let all = |text: &str, accept: fn(&u8) -> bool| {
        !text.is_empty() && text.bytes().all(|byte| accept(&byte))
    };
    version
        .strip_prefix('v')
        .is_some_and(|digits| all(digits, u8::is_ascii_digit))
        && all(suffix, u8::is_ascii_hexdigit)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn split_files(files: Vec<(String, Vec<u8>)>) -> (Vec<RawFile>, Vec<Vec<u8>>) {
    files
        .into_iter()
        .map(|(name, bytes)| {
            let listed = RawFile {
                name,
                size: bytes.len() as u64,
                sha256: hex_lower(&Sha256::digest(&bytes)),
            };
            (listed, bytes)
        })
        .unzip()
}

fn check_local(raw: RawManifest) -> Result<CheckedManifest> {
    CheckedManifest::check(raw, &Origin::Local)
        .map_err(|rule| anyhow!(rule.with_origin(Origin::Local)))
}

/// The rule an offer is held to both when it arrives and when it is read back, on top
/// of the ones its `Summary` already passed.
fn check_offer(offer: &Offer) -> Result<(), ManifestRule> {
    if chrono::DateTime::parse_from_rfc3339(offer.offered_at()).is_err() {
        return Err(ManifestRule::Timestamp);
    }
    Ok(())
}

fn create_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    create_private_file_with(path, |file| file.write_all(bytes))
}

/// Opened `create_new` and 0600 on unix, so nothing already at `path` is written through.
/// When `write` or the sync fails the file this call created is removed again.
pub(super) fn create_private_file_with(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<()> {
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut file = open
        .open(path)
        .with_context(|| format!("Failed to write '{}'", path.display()))?;
    let written = write(&mut file).and_then(|()| file.sync_all());
    if written.is_err() {
        // Windows cannot remove a file that is still open.
        drop(file);
        if let Err(err) = fs::remove_file(path) {
            log::warn!(
                "Could not remove the partly written '{}': {err}",
                path.display()
            );
        }
    }
    written.with_context(|| format!("Failed to write '{}'", path.display()))
}

/// Unlike `create_private_dir`, fails when anything already sits at `dir`, so a version
/// is never written into a directory or link made by someone else.
fn create_fresh_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("Failed to create directory '{}'", dir.display()))
}

fn write_version_files(dir: &Path, artifact: &VerifiedArtifact) -> Result<()> {
    let manifest = serde_json::to_vec_pretty(&artifact.manifest().to_raw())?;
    create_private_file(&dir.join(MANIFEST_FILE), &manifest)?;
    for (index, (_, bytes)) in artifact.files().enumerate() {
        create_private_file(&dir.join(format!("f{index}")), bytes)?;
    }
    Ok(())
}

impl Store {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn default_root() -> PathBuf {
        crate::config::paths::cache_dir().join("artifacts")
    }

    /// `segments` joined under the root, with a symlink at the root or at any segment
    /// refused. A path that exists must also resolve to exactly these segments under the
    /// canonical root.
    fn path<S: AsRef<str>>(&self, segments: &[S]) -> Result<PathBuf> {
        refuse_symlink(&self.root)?;
        let mut path = self.root.clone();
        for segment in segments {
            path.push(segment.as_ref());
            refuse_symlink(&path)?;
        }
        if fs::symlink_metadata(&path).is_ok() {
            self.ensure_contained(&path, segments)?;
        }
        Ok(path)
    }

    fn ensure_contained<S: AsRef<str>>(&self, path: &Path, segments: &[S]) -> Result<()> {
        let root = canonicalize(&self.root)
            .with_context(|| format!("Failed to resolve '{}'", self.root.display()))?;
        let resolved = canonicalize(path)
            .with_context(|| format!("Failed to resolve '{}'", path.display()))?;
        let contained = resolved.strip_prefix(&root).is_ok_and(|rest| {
            rest.iter()
                .eq(segments.iter().map(|segment| OsStr::new(segment.as_ref())))
        });
        if !contained {
            bail!(
                "'{}' resolves to '{}', outside the artifact store at '{}'. Remove it and try again.",
                path.display(),
                resolved.display(),
                root.display()
            );
        }
        Ok(())
    }

    /// The directory at `segments`, created owner-only when missing.
    fn prepare_dir(&self, segments: &[String]) -> Result<PathBuf> {
        let path = self.path(segments)?;
        create_private_dir(&path)?;
        self.ensure_contained(&path, segments)?;
        Ok(path)
    }

    /// Where viewer pages are written, created owner-only when missing.
    pub(crate) fn view_dir(&self) -> Result<PathBuf> {
        self.prepare_dir(&[VIEW.to_string()])
    }

    /// The file at `segments`, refused once it holds more than `limit` bytes so a planted
    /// huge file is never read whole, and refused unless it is a regular file so a planted
    /// FIFO or device is never opened.
    fn read_file(&self, segments: &[String], limit: u64) -> Result<Vec<u8>> {
        let path = self.path(segments)?;
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to read '{}'", path.display()))?;
        if !metadata.is_file() {
            bail!(
                "'{}' is not a regular file. Delete the artifact and try again.",
                path.display()
            );
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
            .with_context(|| format!("Failed to read '{}'", path.display()))?;
        if bytes.len() as u64 > limit {
            bail!(
                "'{}' is larger than the {limit} bytes expected there. Delete the artifact and try again.",
                path.display()
            );
        }
        Ok(bytes)
    }

    /// The artifact ids with a directory at `segments`, sorted. Entries that are not an
    /// id or not a plain directory are skipped.
    fn ids_under(&self, segments: &[String]) -> Result<Vec<ArtifactId>> {
        let path = self.path(segments)?;
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("Failed to read '{}'", path.display()));
            }
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("Failed to read '{}'", path.display()))?;
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let id = entry
                .file_name()
                .to_str()
                .and_then(|name| ArtifactId::parse(name).ok());
            if let (true, Some(id)) = (is_dir, id) {
                ids.push(id);
            }
        }
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        Ok(ids)
    }

    /// The versions stored in `dir`, oldest first; empty when `dir` does not exist. A
    /// symlink named like a version is refused rather than skipped.
    fn versions(&self, dir: &ArtifactDir) -> Result<Vec<u32>> {
        let path = self.path(&dir.segments)?;
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("Failed to read '{}'", path.display()));
            }
        };
        let mut versions = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("Failed to read '{}'", path.display()))?;
            let Some(version) = entry.file_name().to_str().and_then(parse_version_name) else {
                continue;
            };
            refuse_symlink(&entry.path())?;
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                versions.push(version);
            }
        }
        versions.sort_unstable();
        Ok(versions)
    }

    /// Removes the temp directories an interrupted `write_version` left in `dir_path`.
    /// Only plain directories named like one and older than `STALE_TEMP_VERSION_AGE`
    /// are touched; a symlink is never followed.
    fn sweep_temp_versions(dir: &ArtifactDir, dir_path: &Path) {
        let Ok(entries) = fs::read_dir(dir_path) else {
            return;
        };
        for entry in entries.flatten() {
            let is_temp = entry.file_name().to_str().is_some_and(is_temp_version_name);
            if !is_temp || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|age| age >= STALE_TEMP_VERSION_AGE)
                });
            if !stale {
                continue;
            }
            let path = entry.path();
            if let Err(err) = fs::remove_dir_all(&path) {
                log::warn!(
                    "Could not remove the leftover temp version of artifact {} at '{}': {err}",
                    dir.id,
                    path.display()
                );
            }
        }
    }

    /// The one way a version gets into the store. The files are verified against the
    /// manifest and the entry against its kind before anything is written, the version
    /// is written under a temp name and renamed into place, and then only the newest
    /// `dir.keep` versions stay. Pruning is best-effort: once the new version is in place
    /// a version that cannot be removed is logged and the write still succeeds, so
    /// callers record the version they wrote.
    fn write_version(
        &self,
        dir: &ArtifactDir,
        checked: CheckedManifest,
        files: Vec<Vec<u8>>,
    ) -> Result<()> {
        let artifact = VerifiedArtifact::verify(checked, files)?;
        let entry = artifact
            .file(artifact.manifest().entry())
            .context("The artifact's entry file is not among its files.")?;
        artifact
            .kind()
            .check_content(entry)
            .map_err(|rule| anyhow!(ManifestRule::Content(rule).with_origin(dir.origin.clone())))?;
        let version = artifact.manifest().version();
        let existing = self.versions(dir)?;
        if existing.contains(&version) {
            bail!(
                "Version {version} of artifact {} is already stored. Delete it and try again.",
                dir.id
            );
        }
        let dir_path = self.prepare_dir(&dir.segments)?;
        Self::sweep_temp_versions(dir, &dir_path);
        let name = version_name(version);
        let target = dir_path.join(&name);
        let tmp = dir_path.join(format!("{name}.tmp-{:016x}", rand::random::<u64>()));
        create_fresh_dir(&tmp)?;
        let written = write_version_files(&tmp, &artifact).and_then(|()| {
            fs::rename(&tmp, &target)
                .with_context(|| format!("Failed to write '{}'", target.display()))
        });
        if written.is_err() {
            let _ = fs::remove_dir_all(&tmp);
        }
        written?;

        let mut kept = existing;
        kept.push(version);
        kept.sort_unstable();
        let stale = kept.len().saturating_sub(dir.keep);
        for old in &kept[..stale] {
            let old_path = dir_path.join(version_name(*old));
            if let Err(err) = fs::remove_dir_all(&old_path) {
                log::warn!(
                    "Could not remove old version {old} of artifact {} at '{}': {err}",
                    dir.id,
                    old_path.display()
                );
            }
        }
        Ok(())
    }

    /// The checked manifest of `version`, or of the newest version when `None`.
    fn read_manifest(&self, dir: &ArtifactDir, version: Option<u32>) -> Result<CheckedManifest> {
        let versions = self.versions(dir)?;
        let Some(&newest) = versions.last() else {
            bail!("No artifact {} is stored.", dir.id);
        };
        let version = version.unwrap_or(newest);
        if !versions.contains(&version) {
            bail!("Artifact {} has no version {version}.", dir.id);
        }
        let segments = dir.child(&[&version_name(version), MANIFEST_FILE]);
        let bytes = self.read_file(&segments, JSON_MAX_BYTES)?;
        let invalid = || {
            format!(
                "The manifest of version {version} of artifact {} is not valid JSON. Delete the artifact and try again.",
                dir.id
            )
        };
        let raw: RawManifest = serde_json::from_slice(&bytes).with_context(invalid)?;
        let manifest = CheckedManifest::check(raw, &dir.origin)
            .map_err(|rule| anyhow!(rule.with_origin(dir.origin.clone())))?;
        if manifest.id() != &dir.id || manifest.version() != version {
            bail!(
                "The manifest stored as version {version} of artifact {} names version {} of artifact {}. Delete the artifact and try again.",
                dir.id,
                manifest.version(),
                manifest.id()
            );
        }
        Ok(manifest)
    }

    /// Every file read back and verified against its re-checked manifest.
    fn load_dir(&self, dir: &ArtifactDir, version: Option<u32>) -> Result<VerifiedArtifact> {
        let manifest = self.read_manifest(dir, version)?;
        let name = version_name(manifest.version());
        let files = manifest
            .files()
            .iter()
            .enumerate()
            .map(|(index, listed)| {
                self.read_file(&dir.child(&[&name, &format!("f{index}")]), listed.size)
            })
            .collect::<Result<Vec<_>>>()?;
        VerifiedArtifact::verify(manifest, files)
    }

    /// The file `name` alone, read back and verified against its re-checked manifest;
    /// no other file of the version is opened.
    fn load_file_dir(
        &self,
        dir: &ArtifactDir,
        version: Option<u32>,
        name: &str,
    ) -> Result<VerifiedFile> {
        let manifest = self.read_manifest(dir, version)?;
        let index = manifest
            .files()
            .iter()
            .position(|listed| listed.name == name)
            .with_context(|| format!("Artifact {} has no file named '{name}'.", dir.id))?;
        let segments = dir.child(&[&version_name(manifest.version()), &format!("f{index}")]);
        let bytes = self.read_file(&segments, manifest.files()[index].size)?;
        VerifiedFile::verify(manifest, name, bytes)
    }

    fn remove_dir(&self, dir: &ArtifactDir) -> Result<()> {
        let path = self.path(&dir.segments)?;
        if fs::symlink_metadata(&path).is_err() {
            bail!("No artifact {} is stored.", dir.id);
        }
        fs::remove_dir_all(&path).with_context(|| format!("Failed to remove '{}'", path.display()))
    }

    fn read_meta(&self, id: &ArtifactId) -> Result<OwnMeta> {
        let segments = ArtifactDir::own(id).child(&[META_FILE]);
        let bytes = self.read_file(&segments, JSON_MAX_BYTES)?;
        serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "The settings of artifact {id} are not valid. Delete the artifact and try again."
            )
        })
    }

    fn write_meta(&self, id: &ArtifactId, meta: &OwnMeta) -> Result<()> {
        let dir = self.prepare_dir(&ArtifactDir::own(id).segments)?;
        write_atomically(&dir.join(META_FILE), &serde_json::to_vec_pretty(meta)?)
    }

    /// A new artifact at version 1, unpublished. `files` pairs each logical name with its
    /// bytes, in manifest order.
    pub(crate) fn create(
        &self,
        title: &str,
        kind: Kind,
        language: Option<String>,
        entry: &str,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<CheckedManifest> {
        self.create_as(ArtifactId::generate(), title, kind, language, entry, files)
    }

    /// `create` under a given id. meta.json goes first and the directory is removed if the
    /// version then fails, so no own artifact is ever left without its settings.
    fn create_as(
        &self,
        id: ArtifactId,
        title: &str,
        kind: Kind,
        language: Option<String>,
        entry: &str,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<CheckedManifest> {
        let created = now();
        let (listed, bytes) = split_files(files);
        let checked = check_local(RawManifest {
            format: MANIFEST_FORMAT,
            id: id.to_string(),
            version: 1,
            title: title.to_string(),
            kind: kind.as_str().to_string(),
            language,
            entry: entry.to_string(),
            files: listed,
            created: created.clone(),
            updated: created.clone(),
        })?;
        let meta = OwnMeta {
            published: false,
            created: created.clone(),
            updated: created,
        };
        self.write_meta(&id, &meta)?;
        let dir = ArtifactDir::own(&id);
        if let Err(err) = self.write_version(&dir, checked.clone(), bytes) {
            if let Err(cleanup) = self.remove_dir(&dir) {
                log::warn!("Could not remove the partly created artifact {id}: {cleanup:#}");
            }
            return Err(err);
        }
        Ok(checked)
    }

    /// The next version of `id`, keeping its kind, language and creation time. `title`
    /// and `entry` stay as they were when `None`.
    pub(crate) fn update(
        &self,
        id: &ArtifactId,
        files: Vec<(String, Vec<u8>)>,
        title: Option<&str>,
        entry: Option<&str>,
    ) -> Result<CheckedManifest> {
        self.read_meta(id)?;
        let dir = ArtifactDir::own(id);
        let newest = self.read_manifest(&dir, None)?;
        let version = newest
            .version()
            .checked_add(1)
            .with_context(|| format!("Artifact {id} has no version number left."))?;
        let updated = now();
        let (listed, bytes) = split_files(files);
        let checked = check_local(RawManifest {
            format: MANIFEST_FORMAT,
            id: id.to_string(),
            version,
            title: title.unwrap_or(newest.title()).to_string(),
            kind: newest.kind().as_str().to_string(),
            language: newest.language().map(str::to_string),
            entry: entry.unwrap_or(newest.entry()).to_string(),
            files: listed,
            created: newest.created().to_string(),
            updated: updated.clone(),
        })?;
        self.write_version(&dir, checked.clone(), bytes)?;
        // Read again so a `set_published` made while the version was written survives.
        let mut meta = self.read_meta(id)?;
        meta.updated = updated;
        self.write_meta(id, &meta)?;
        Ok(checked)
    }

    /// The newest manifest of each own artifact with its settings, most recently updated
    /// first. An artifact that fails to read is left out rather than failing the list.
    pub(crate) fn list(&self) -> Result<Vec<(CheckedManifest, OwnMeta)>> {
        let mut artifacts: Vec<(CheckedManifest, OwnMeta)> = self
            .ids_under(&[OWN.to_string()])?
            .iter()
            .filter_map(|id| {
                let manifest = self.read_manifest(&ArtifactDir::own(id), None).ok()?;
                Some((manifest, self.read_meta(id).ok()?))
            })
            .collect();
        artifacts.sort_by(|(_, a), (_, b)| b.updated.cmp(&a.updated));
        Ok(artifacts)
    }

    /// The newest manifest of `id` with its settings. No content file is read.
    pub(crate) fn own(&self, id: &ArtifactId) -> Result<(CheckedManifest, OwnMeta)> {
        let manifest = self.read_manifest(&ArtifactDir::own(id), None)?;
        Ok((manifest, self.read_meta(id)?))
    }

    /// The verified manifest of `version` (the newest when `None`) and the bytes of the
    /// file `name`, or of the entry file when `None`.
    pub(crate) fn read(
        &self,
        id: &ArtifactId,
        version: Option<u32>,
        name: Option<&str>,
    ) -> Result<(CheckedManifest, Vec<u8>)> {
        let artifact = self.load(id, version)?;
        let manifest = artifact.manifest();
        let name = name.unwrap_or(manifest.entry());
        let bytes = artifact
            .file(name)
            .with_context(|| format!("Artifact {id} has no file named '{name}'."))?
            .to_vec();
        Ok((manifest.clone(), bytes))
    }

    pub(crate) fn delete(&self, id: &ArtifactId) -> Result<()> {
        self.remove_dir(&ArtifactDir::own(id))
    }

    pub(crate) fn set_published(&self, id: &ArtifactId, published: bool) -> Result<()> {
        let mut meta = self.read_meta(id)?;
        meta.published = published;
        self.write_meta(id, &meta)
    }

    /// `version` of an own artifact, or its newest when `None`, verified.
    pub(crate) fn load(&self, id: &ArtifactId, version: Option<u32>) -> Result<VerifiedArtifact> {
        self.load_dir(&ArtifactDir::own(id), version)
    }

    /// The file `name` of `version` of an own artifact, or of its newest when `None`,
    /// verified.
    pub(crate) fn load_file(
        &self,
        id: &ArtifactId,
        version: Option<u32>,
        name: &str,
    ) -> Result<VerifiedFile> {
        self.load_file_dir(&ArtifactDir::own(id), version, name)
    }

    /// The offers and fetched copies from `peer`, a 32-hex-digit destination.
    pub(crate) fn received(&self, peer: &str) -> Result<Received<'_>> {
        let peer = canonical_hash(peer)
            .context("A peer destination must be 32 hex digits. Check the peer and try again.")?;
        Ok(Received { store: self, peer })
    }
}

/// One peer's corner of the store.
pub(crate) struct Received<'a> {
    store: &'a Store,
    peer: String,
}

impl Received<'_> {
    fn dir(&self, id: &ArtifactId) -> ArtifactDir {
        ArtifactDir::received(&self.peer, id)
    }

    fn peer_segments(&self) -> Vec<String> {
        vec![RECEIVED.to_string(), self.peer.clone()]
    }

    /// Stores a fetched copy, replacing any older one. Refused with nothing written
    /// unless a valid offer of at least this version is held, so every copy belongs to
    /// an offer counted against `MAX_OFFERS_PER_PEER`, and unless it is newer than the
    /// copy already held.
    pub(crate) fn commit(&self, checked: CheckedManifest, files: Vec<Vec<u8>>) -> Result<()> {
        let id = checked.id().clone();
        let version = checked.version();
        let offered = self.offer(&id).map(|offer| offer.summary().version());
        if offered.is_none_or(|offered| offered < version) {
            bail!(
                "Peer {} has not offered version {version} of artifact {id}. Fetch an offered version instead.",
                self.peer
            );
        }
        let dir = self.dir(&id);
        if let Some(&have) = self.store.versions(&dir)?.last()
            && have >= version
        {
            bail!(
                "Version {have} of artifact {id} from peer {} is already stored, so version {version} is not newer.",
                self.peer
            );
        }
        self.store.write_version(&dir, checked, files)
    }

    /// Stores `offer` when it is valid and newer than the one held; whether it was
    /// stored. An invalid offer is refused with nothing written. Past
    /// `MAX_OFFERS_PER_PEER` a new offer evicts the oldest offer with no fetched copy,
    /// and is refused when every held offer has one, since a fetched copy is the user's
    /// and is never dropped to make room.
    pub(crate) fn record_offer(&self, offer: Offer) -> Result<bool> {
        check_offer(&offer).map_err(|rule| {
            rule.with_origin(Origin::Peer {
                dest: self.peer.clone(),
            })
        })?;
        let id = offer.summary().id();
        match self.offer(id) {
            Some(held) if held.summary().version() >= offer.summary().version() => {
                return Ok(false);
            }
            Some(_) => {}
            None => self.make_room()?,
        }
        let dir = self.store.prepare_dir(&self.dir(id).segments)?;
        write_atomically(&dir.join(OFFER_FILE), &serde_json::to_vec_pretty(&offer)?)?;
        Ok(true)
    }

    /// Only ids with a valid offer count as held. A directory with neither a valid offer
    /// nor any version is garbage and is removed. An offer is evictable only when its
    /// directory lists cleanly with no version: a listing error might hide the user's
    /// copy, so it keeps the offer.
    fn make_room(&self) -> Result<()> {
        let ids = self.store.ids_under(&self.peer_segments())?;
        if ids.len() < MAX_OFFERS_PER_PEER {
            return Ok(());
        }
        let mut held = 0;
        let mut evictable = Vec::new();
        for id in &ids {
            let no_copy = self
                .store
                .versions(&self.dir(id))
                .is_ok_and(|versions| versions.is_empty());
            match self.offer(id) {
                Some(offer) => {
                    held += 1;
                    if no_copy {
                        evictable.push(offer);
                    }
                }
                None if no_copy => self.delete(id)?,
                None => {}
            }
        }
        if held < MAX_OFFERS_PER_PEER {
            return Ok(());
        }
        let excess = held + 1 - MAX_OFFERS_PER_PEER;
        if evictable.len() < excess {
            bail!(
                "Peer {} already has {MAX_OFFERS_PER_PEER} artifact offers, each with a fetched copy. Delete a fetched copy to make room.",
                self.peer
            );
        }
        evictable.sort_by_cached_key(|offer| {
            (
                chrono::DateTime::parse_from_rfc3339(offer.offered_at()).ok(),
                offer.summary().id().to_string(),
            )
        });
        for offer in &evictable[..excess] {
            self.delete(offer.summary().id())?;
        }
        Ok(())
    }

    /// The held offer for `id`, read back under the same rules it arrived under; an
    /// unreadable or invalid offer.json is treated as absent.
    fn offer(&self, id: &ArtifactId) -> Option<Offer> {
        let segments = self.dir(id).child(&[OFFER_FILE]);
        let bytes = self.store.read_file(&segments, JSON_MAX_BYTES).ok()?;
        let offer: Offer = serde_json::from_slice(&bytes).ok()?;
        (check_offer(&offer).is_ok() && offer.summary().id() == id).then_some(offer)
    }

    pub(crate) fn local_copy(&self, id: &ArtifactId) -> Option<(Offer, LocalCopy)> {
        let offer = self.offer(id)?;
        let have = self
            .store
            .versions(&self.dir(id))
            .ok()
            .and_then(|versions| versions.last().copied());
        let copy = LocalCopy::derive(offer.summary().version(), have);
        Some((offer, copy))
    }

    fn offers(&self) -> Result<Vec<(Offer, LocalCopy)>> {
        Ok(self
            .store
            .ids_under(&self.peer_segments())?
            .iter()
            .filter_map(|id| self.local_copy(id))
            .collect())
    }

    /// The fetched copy of `id`, verified.
    pub(crate) fn load(&self, id: &ArtifactId) -> Result<VerifiedArtifact> {
        self.store.load_dir(&self.dir(id), None)
    }

    /// The file `name` of the fetched copy of `id`, verified.
    pub(crate) fn load_file(&self, id: &ArtifactId, name: &str) -> Result<VerifiedFile> {
        self.store.load_file_dir(&self.dir(id), None, name)
    }

    /// Removes the offer for `id` and any fetched copy.
    pub(crate) fn delete(&self, id: &ArtifactId) -> Result<()> {
        self.store.remove_dir(&self.dir(id))
    }

    /// Every valid offer from this peer with its local copy, by id; empty when the
    /// peer's directory cannot be read.
    pub(crate) fn list(&self) -> Vec<(Offer, LocalCopy)> {
        self.offers().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::Summary;
    use crate::mesh::test_support::TempDir;
    use std::time::{SystemTime, UNIX_EPOCH};

    const PEER: &str = "ab0123456789abcdef0123456789abcd";
    const TIME: &str = "2025-01-02T03:04:05Z";
    const OFFER_FIXTURE: &str = "{\n  \"id\": \"0123456789abcdef\",\n  \"title\": \"Notes\",\n  \"kind\": \"markdown\",\n  \"version\": 1,\n  \"offered_at\": \"2025-01-02T03:04:05Z\"\n}";

    fn store(tmp: &TempDir) -> Store {
        Store::new(tmp.path.join("artifacts"))
    }

    fn bundle() -> Vec<(String, Vec<u8>)> {
        vec![
            ("index.html".to_string(), b"<h1>Hi</h1>".to_vec()),
            ("style.css".to_string(), b"h1 { color: red }".to_vec()),
            ("app.js".to_string(), b"console.log(1)".to_vec()),
        ]
    }

    fn create_bundle(store: &Store) -> CheckedManifest {
        store
            .create("Site", Kind::Html, None, "index.html", bundle())
            .unwrap()
    }

    fn peer_manifest(id: &ArtifactId, version: u32, bytes: &[u8]) -> CheckedManifest {
        let (files, _) = split_files(vec![("notes.md".to_string(), bytes.to_vec())]);
        let raw = RawManifest {
            format: MANIFEST_FORMAT,
            id: id.to_string(),
            version,
            title: "Notes".to_string(),
            kind: "markdown".to_string(),
            language: None,
            entry: "notes.md".to_string(),
            files,
            created: TIME.to_string(),
            updated: TIME.to_string(),
        };
        CheckedManifest::check(raw, &Origin::Local).unwrap()
    }

    fn offer(id: &ArtifactId, version: u32, offered_at: &str) -> Offer {
        let summary = Summary::new(id.clone(), "Notes", Kind::Markdown, version).unwrap();
        Offer::new(summary, offered_at.to_string())
    }

    fn peer_bundle(id: &ArtifactId) -> (CheckedManifest, Vec<Vec<u8>>) {
        let (files, bytes) = split_files(bundle());
        let raw = RawManifest {
            format: MANIFEST_FORMAT,
            id: id.to_string(),
            version: 1,
            title: "Site".to_string(),
            kind: "html".to_string(),
            language: None,
            entry: "index.html".to_string(),
            files,
            created: TIME.to_string(),
            updated: TIME.to_string(),
        };
        (CheckedManifest::check(raw, &Origin::Local).unwrap(), bytes)
    }

    fn version_dirs(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| parse_version_name(name).is_some())
            .collect();
        names.sort();
        names
    }

    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
            }
            found.push(path);
        }
    }

    #[test]
    fn an_invalid_offer_is_refused_and_nothing_is_written() {
        let tmp = TempDir::new("artifacts-offer-invalid");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        for case in [offer(&id, 1, "yesterday"), offer(&id, 1, "")] {
            assert!(received.record_offer(case.clone()).is_err(), "{case:?}");
        }
        assert!(!store.root.join(RECEIVED).exists());
        assert!(received.list().is_empty());
    }

    #[test]
    fn a_refused_offer_names_the_peer_and_the_rule() {
        let tmp = TempDir::new("artifacts-offer-wording");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let error = received
            .record_offer(offer(&ArtifactId::generate(), 1, "yesterday"))
            .unwrap_err()
            .to_string();
        let expected = ManifestRule::Timestamp.with_origin(Origin::Peer {
            dest: PEER.to_string(),
        });
        assert_eq!(error, expected.to_string());
        assert!(error.contains(PEER), "{error}");
        assert!(
            error.contains(&ManifestRule::Timestamp.to_string()),
            "{error}"
        );
    }

    #[test]
    fn a_refused_local_manifest_names_the_rule() {
        let tmp = TempDir::new("artifacts-local-wording");
        let store = store(&tmp);
        let error = store
            .create(" padded", Kind::Html, None, "index.html", bundle())
            .unwrap_err()
            .to_string();
        let expected = ManifestRule::Title.with_origin(Origin::Local);
        assert_eq!(error, expected.to_string());
        assert!(error.contains(&ManifestRule::Title.to_string()), "{error}");
    }

    #[test]
    fn an_offer_file_written_before_summary_still_loads_and_serializes_the_same() {
        let tmp = TempDir::new("artifacts-offer-fixture");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::parse("0123456789abcdef").unwrap();
        let dir = store.root.join(RECEIVED).join(PEER).join(id.as_str());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(OFFER_FILE), OFFER_FIXTURE).unwrap();

        let (held, copy) = received.local_copy(&id).unwrap();
        assert_eq!(held, offer(&id, 1, TIME));
        assert_eq!(copy, LocalCopy::None);
        assert_eq!(
            serde_json::to_vec_pretty(&held).unwrap(),
            OFFER_FIXTURE.as_bytes()
        );
    }

    #[test]
    fn an_offer_with_an_unknown_field_is_refused() {
        assert!(serde_json::from_str::<Offer>(OFFER_FIXTURE).is_ok());
        let extra = OFFER_FIXTURE.replace("\"version\": 1,", "\"version\": 1,\n  \"extra\": 1,");
        assert_ne!(extra, OFFER_FIXTURE);
        assert!(serde_json::from_str::<Offer>(&extra).is_err());
    }

    #[test]
    fn an_offer_made_from_a_manifest_lets_its_copy_commit() {
        let tmp = TempDir::new("artifacts-offer-from-manifest");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        let checked = peer_manifest(&id, 1, b"# Hi");
        let at = UNIX_EPOCH + Duration::from_secs(1_735_787_045);
        let made = Offer::from_manifest(&checked, at);
        assert_eq!(made.summary(), &Summary::from(&checked));
        assert_eq!(made.offered_at(), "2025-01-02T03:04:05.000Z");

        assert!(
            received
                .record_offer(Offer::from_manifest(&checked, SystemTime::now()))
                .unwrap()
        );
        received.commit(checked, vec![b"# Hi".to_vec()]).unwrap();
        assert_eq!(
            received.local_copy(&id).map(|(_, copy)| copy),
            Some(LocalCopy::Current(1))
        );
    }

    #[cfg(unix)]
    #[test]
    fn own_reads_the_newest_manifest_and_settings_without_content() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = TempDir::new("artifacts-own");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let updated = store.update(&id, bundle(), Some("Renamed"), None).unwrap();
        let f0 = store.root.join(OWN).join(id.as_str()).join("v2").join("f0");
        set_mode(&f0, 0o000);
        let owned = store.own(&id);
        set_mode(&f0, 0o600);
        let (manifest, meta) = owned.unwrap();
        assert_eq!(manifest, updated);
        assert_eq!(meta.updated, updated.updated());
        assert!(!meta.published);
    }

    #[test]
    fn own_of_an_unknown_id_reads_as_not_found() {
        let tmp = TempDir::new("artifacts-own-unknown");
        let store = store(&tmp);
        create_bundle(&store);
        let unknown = ArtifactId::generate();
        let error = store.own(&unknown).unwrap_err().to_string();
        assert!(error.contains("No artifact"), "{error}");
        assert_eq!(
            error,
            store.read(&unknown, None, None).unwrap_err().to_string()
        );
    }

    fn assert_loads_one_file(version_dir: &Path, load: impl Fn(&str) -> Result<VerifiedFile>) {
        let file = load("style.css").unwrap();
        assert_eq!(
            (file.name(), file.bytes()),
            ("style.css", &b"h1 { color: red }"[..])
        );
        assert_eq!(file.sha256(), file.manifest().files()[1].sha256);
        let error = load("missing.js").unwrap_err().to_string();
        assert!(error.contains("has no file named 'missing.js'"), "{error}");

        for other in [&b"console.log(2)"[..], b"console.log(22)"] {
            fs::write(version_dir.join("f2"), other).unwrap();
            assert!(load("style.css").is_ok());
            assert!(load("app.js").is_err());
        }
        for altered in [&b"h1 { color: blue }"[..], b"h1 { color: red }!"] {
            fs::write(version_dir.join("f1"), altered).unwrap();
            assert!(load("style.css").is_err());
        }
    }

    #[test]
    fn one_own_file_loads_verified_on_its_own() {
        let tmp = TempDir::new("artifacts-load-file");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let v1 = store.root.join(OWN).join(id.as_str()).join("v1");
        assert_loads_one_file(&v1, |name| store.load_file(&id, None, name));
        assert!(store.load_file(&id, Some(2), "index.html").is_err());
    }

    #[test]
    fn one_received_file_loads_verified_on_its_own() {
        let tmp = TempDir::new("artifacts-load-received-file");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        let (checked, files) = peer_bundle(&id);
        received
            .record_offer(Offer::from_manifest(&checked, SystemTime::now()))
            .unwrap();
        received.commit(checked, files).unwrap();
        let v1 = store
            .root
            .join(RECEIVED)
            .join(PEER)
            .join(id.as_str())
            .join("v1");
        assert_loads_one_file(&v1, |name| received.load_file(&id, name));
    }

    #[test]
    fn a_tampered_offer_file_is_treated_as_absent() {
        let tmp = TempDir::new("artifacts-offer-tampered");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        assert!(received.record_offer(offer(&id, 1, TIME)).unwrap());
        assert!(received.local_copy(&id).is_some());

        let path = store.root.join(RECEIVED).join(PEER).join(id.as_str());
        let path = path.join(OFFER_FILE);
        let good = fs::read_to_string(&path).unwrap();
        let other = ArtifactId::generate();
        for tampered in [
            good.replace("\"Notes\"", "\"a\\u001b[2Jb\""),
            good.replace("\"markdown\"", "\"mermaid\""),
            good.replace(TIME, "yesterday"),
            good.replace(id.as_str(), other.as_str()),
            good.replace("\"version\": 1", "\"version\": 0"),
            "not json".to_string(),
        ] {
            assert_ne!(tampered, good);
            fs::write(&path, &tampered).unwrap();
            assert_eq!(received.local_copy(&id), None, "{tampered}");
            assert!(received.list().is_empty(), "{tampered}");
        }
    }

    #[test]
    fn a_peer_destination_must_be_32_hex_digits() {
        let tmp = TempDir::new("artifacts-peer");
        let store = store(&tmp);
        assert!(store.received(&PEER.to_ascii_uppercase()).is_ok());
        for bad in ["", "ab", "../../own", &"g".repeat(32)] {
            assert!(store.received(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_default_root_sits_in_the_cache_dir() {
        assert_eq!(
            Store::default_root(),
            crate::config::paths::cache_dir().join("artifacts")
        );
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_created_bundle_is_written_under_generated_names_and_loads_verified() {
        let tmp = TempDir::new("artifacts-create");
        let store = store(&tmp);
        let checked = create_bundle(&store);
        let id = checked.id();
        let dir = store.root.join(OWN).join(id.as_str());
        let v1 = dir.join("v1");
        let mut names: Vec<String> = fs::read_dir(&v1)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["f0", "f1", "f2", MANIFEST_FILE]);
        #[cfg(unix)]
        {
            for name in &names {
                assert_eq!(mode(&v1.join(name)), 0o600, "{name}");
            }
            for path in [&store.root, &store.root.join(OWN), &dir, &v1] {
                assert_eq!(mode(path), 0o700, "{}", path.display());
            }
        }

        let artifact = store.load(id, None).unwrap();
        assert_eq!(artifact.manifest(), &checked);
        assert_eq!(artifact.file("style.css"), Some(&b"h1 { color: red }"[..]));
        let (manifest, entry) = store.read(id, None, None).unwrap();
        assert_eq!((manifest.version(), entry), (1, b"<h1>Hi</h1>".to_vec()));
        assert!(store.read(id, None, Some("missing.js")).is_err());

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, checked);
        assert!(!listed[0].1.published);
        store.set_published(id, true).unwrap();
        assert!(store.list().unwrap()[0].1.published);
    }

    #[test]
    fn only_the_five_newest_own_versions_are_kept() {
        let tmp = TempDir::new("artifacts-retention");
        let store = store(&tmp);
        let checked = create_bundle(&store);
        let id = checked.id();
        for round in 0..6 {
            let mut files = bundle();
            files[0].1 = format!("<h1>{round}</h1>").into_bytes();
            let updated = store.update(id, files, None, None).unwrap();
            assert_eq!(updated.created(), checked.created());
        }
        let dir = store.root.join(OWN).join(id.as_str());
        assert_eq!(version_dirs(&dir), ["v3", "v4", "v5", "v6", "v7"]);
        assert_eq!(store.load(id, None).unwrap().manifest().version(), 7);
        assert!(store.load(id, Some(2)).is_err());
        let (_, entry) = store.read(id, Some(3), None).unwrap();
        assert_eq!(entry, b"<h1>1</h1>");
    }

    #[test]
    fn bytes_altered_on_disk_make_load_fail() {
        let tmp = TempDir::new("artifacts-tamper");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let file = store.root.join(OWN).join(id.as_str()).join("v1").join("f1");
        fs::write(&file, b"h1 { color: blue }").unwrap();
        assert!(store.load(&id, None).is_err());
        assert!(store.read(&id, None, Some("index.html")).is_err());
        fs::write(&file, b"h1 { color: red }!").unwrap();
        assert!(store.load(&id, None).is_err());
    }

    #[test]
    fn files_that_do_not_match_the_manifest_are_never_written() {
        let tmp = TempDir::new("artifacts-mismatch");
        let store = store(&tmp);
        let id = ArtifactId::generate();
        let received = store.received(PEER).unwrap();
        let checked = peer_manifest(&id, 1, b"# Hi");
        assert!(received.commit(checked, vec![b"# Ho".to_vec()]).is_err());
        assert!(!store.root.exists());
    }

    #[cfg(unix)]
    fn assert_empty(dir: &Path) {
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0, "{}", dir.display());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_artifact_dir_is_refused() {
        let tmp = TempDir::new("artifacts-symlink-id");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let target = tmp.path.join("target");
        fs::create_dir(&target).unwrap();
        let dir = store.root.join(OWN).join(id.as_str());
        fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();

        assert!(store.update(&id, bundle(), None, None).is_err());
        assert!(store.set_published(&id, true).is_err());
        assert!(store.load(&id, None).is_err());
        assert!(store.read(&id, Some(1), None).is_err());
        assert!(store.list().unwrap().is_empty());
        assert_empty(&target);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_version_dir_is_refused() {
        let tmp = TempDir::new("artifacts-symlink-version");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let target = tmp.path.join("target");
        fs::create_dir(&target).unwrap();
        let v1 = store.root.join(OWN).join(id.as_str()).join("v1");
        fs::remove_dir_all(&v1).unwrap();
        std::os::unix::fs::symlink(&target, &v1).unwrap();

        assert!(store.update(&id, bundle(), None, None).is_err());
        assert!(store.load(&id, None).is_err());
        assert!(store.load(&id, Some(1)).is_err());
        assert_empty(&target);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_received_copy_is_refused() {
        let tmp = TempDir::new("artifacts-symlink-received");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        received.record_offer(offer(&id, 1, TIME)).unwrap();
        let target = tmp.path.join("target");
        fs::create_dir(&target).unwrap();
        let dir = store.root.join(RECEIVED).join(PEER).join(id.as_str());
        fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();

        let checked = peer_manifest(&id, 1, b"# Hi");
        assert!(received.commit(checked, vec![b"# Hi".to_vec()]).is_err());
        assert!(received.record_offer(offer(&id, 2, TIME)).is_err());
        assert!(received.load(&id).is_err());
        assert_empty(&target);
    }

    #[test]
    fn the_view_dir_is_a_private_dir_under_the_root() {
        let tmp = TempDir::new("artifacts-view-dir");
        let store = store(&tmp);
        let dir = store.view_dir().unwrap();
        assert_eq!(dir, store.root.join(VIEW));
        assert!(dir.is_dir());
        #[cfg(unix)]
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(store.view_dir().unwrap(), dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_view_dir_is_refused() {
        let tmp = TempDir::new("artifacts-symlink-view");
        let store = store(&tmp);
        let target = tmp.path.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&store.root).unwrap();
        std::os::unix::fs::symlink(&target, store.root.join(VIEW)).unwrap();

        assert!(store.view_dir().is_err());
        assert_empty(&target);
    }

    #[test]
    fn a_private_file_whose_write_fails_is_removed() {
        let tmp = TempDir::new("artifacts-partial-file");
        fs::create_dir_all(&tmp.path).unwrap();
        let path = tmp.path.join("page.html");
        let err = create_private_file_with(&path, |file| {
            file.write_all(b"<p>half")?;
            Err(io::Error::other("disk full"))
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert!(fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn a_private_file_never_removes_what_was_already_there() {
        let tmp = TempDir::new("artifacts-existing-file");
        fs::create_dir_all(&tmp.path).unwrap();
        let path = tmp.path.join("page.html");
        fs::write(&path, "theirs").unwrap();
        assert!(create_private_file(&path, b"ours").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs");
    }

    #[test]
    fn no_path_under_the_root_carries_a_logical_name() {
        let tmp = TempDir::new("artifacts-names");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        store.update(&id, bundle(), None, None).unwrap();
        let received = store.received(PEER).unwrap();
        let peer_id = ArtifactId::generate();
        received.record_offer(offer(&peer_id, 1, TIME)).unwrap();
        received
            .commit(peer_manifest(&peer_id, 1, b"# Hi"), vec![b"# Hi".to_vec()])
            .unwrap();

        let mut found = Vec::new();
        walk(&store.root, &mut found);
        assert!(found.len() > 10, "{found:?}");
        for path in &found {
            let name = path.file_name().unwrap().to_str().unwrap();
            for logical in ["index.html", "style.css", "app.js", "notes.md"] {
                assert_ne!(name, logical, "{}", path.display());
            }
        }
    }

    #[test]
    fn a_received_copy_keeps_one_version_and_compares_with_the_offer() {
        let tmp = TempDir::new("artifacts-received");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        assert!(received.record_offer(offer(&id, 2, TIME)).unwrap());
        assert_eq!(
            received.local_copy(&id).map(|(_, copy)| copy),
            Some(LocalCopy::None)
        );
        for (version, bytes) in [(1, &b"# One"[..]), (2, &b"# Two"[..])] {
            let checked = peer_manifest(&id, version, bytes);
            received.commit(checked, vec![bytes.to_vec()]).unwrap();
        }
        let dir = store.root.join(RECEIVED).join(PEER).join(id.as_str());
        assert_eq!(version_dirs(&dir), ["v2"]);
        assert_eq!(
            received.local_copy(&id).map(|(_, copy)| copy),
            Some(LocalCopy::Current(2))
        );
        assert_eq!(
            received.load(&id).unwrap().file("notes.md"),
            Some(&b"# Two"[..])
        );

        assert!(received.record_offer(offer(&id, 3, TIME)).unwrap());
        assert_eq!(
            received.local_copy(&id).map(|(_, copy)| copy),
            Some(LocalCopy::Outdated {
                have: 2,
                offered: 3
            })
        );
        assert!(!received.record_offer(offer(&id, 1, TIME)).unwrap());
        assert!(!received.record_offer(offer(&id, 3, TIME)).unwrap());
        let (held, _) = received.local_copy(&id).unwrap();
        assert_eq!(held.summary().version(), 3);
        assert_eq!(received.list().len(), 1);

        received.delete(&id).unwrap();
        assert!(!dir.exists());
        assert!(received.load(&id).is_err());
    }

    fn offered_at(index: usize) -> String {
        format!("2025-01-01T00:{:02}:{:02}Z", index / 60, index % 60)
    }

    #[test]
    fn past_the_cap_the_oldest_offer_without_a_copy_is_evicted() {
        let tmp = TempDir::new("artifacts-offer-cap");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let ids: Vec<ArtifactId> = (0..=MAX_OFFERS_PER_PEER)
            .map(|_| ArtifactId::generate())
            .collect();
        for (index, id) in ids.iter().take(MAX_OFFERS_PER_PEER).enumerate() {
            received
                .record_offer(offer(id, 1, &offered_at(index)))
                .unwrap();
        }
        received
            .commit(peer_manifest(&ids[0], 1, b"# Hi"), vec![b"# Hi".to_vec()])
            .unwrap();
        assert_eq!(received.list().len(), MAX_OFFERS_PER_PEER);

        let newest = &ids[MAX_OFFERS_PER_PEER];
        let at = offered_at(MAX_OFFERS_PER_PEER);
        assert!(received.record_offer(offer(newest, 1, &at)).unwrap());

        assert_eq!(received.list().len(), MAX_OFFERS_PER_PEER);
        assert_eq!(
            received.local_copy(&ids[0]).map(|(_, copy)| copy),
            Some(LocalCopy::Current(1)),
            "an offer with a local copy is never evicted"
        );
        assert_eq!(received.local_copy(&ids[1]), None, "the oldest without one");
        assert!(received.local_copy(&ids[2]).is_some());
        assert!(received.local_copy(newest).is_some());
    }

    #[test]
    fn a_commit_needs_a_held_offer_of_at_least_its_version() {
        let tmp = TempDir::new("artifacts-commit-offer");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        let dir = store.root.join(RECEIVED).join(PEER).join(id.as_str());

        let checked = peer_manifest(&id, 1, b"# Hi");
        assert!(received.commit(checked, vec![b"# Hi".to_vec()]).is_err());
        assert!(!dir.exists());

        received.record_offer(offer(&id, 1, TIME)).unwrap();
        let checked = peer_manifest(&id, 2, b"# Hi");
        assert!(received.commit(checked, vec![b"# Hi".to_vec()]).is_err());
        assert!(version_dirs(&dir).is_empty());

        fs::write(dir.join(OFFER_FILE), b"{}").unwrap();
        let checked = peer_manifest(&id, 1, b"# Hi");
        assert!(received.commit(checked, vec![b"# Hi".to_vec()]).is_err());
        assert!(version_dirs(&dir).is_empty());
    }

    #[test]
    fn a_received_commit_that_is_not_newer_is_refused() {
        let tmp = TempDir::new("artifacts-commit-older");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let id = ArtifactId::generate();
        received.record_offer(offer(&id, 2, TIME)).unwrap();
        received
            .commit(peer_manifest(&id, 2, b"# Two"), vec![b"# Two".to_vec()])
            .unwrap();

        for version in [1, 2] {
            let checked = peer_manifest(&id, version, b"# Old");
            assert!(received.commit(checked, vec![b"# Old".to_vec()]).is_err());
        }
        let dir = store.root.join(RECEIVED).join(PEER).join(id.as_str());
        assert_eq!(version_dirs(&dir), ["v2"]);
        assert_eq!(
            received.load(&id).unwrap().file("notes.md"),
            Some(&b"# Two"[..])
        );
    }

    #[test]
    fn directories_without_a_valid_offer_do_not_take_offer_slots() {
        let tmp = TempDir::new("artifacts-offer-garbage");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let peer_dir = store.root.join(RECEIVED).join(PEER);
        let garbage: Vec<PathBuf> = (0..MAX_OFFERS_PER_PEER)
            .map(|_| peer_dir.join(ArtifactId::generate().as_str()))
            .collect();
        for (index, dir) in garbage.iter().enumerate() {
            fs::create_dir_all(dir).unwrap();
            if index % 2 == 0 {
                fs::write(dir.join(OFFER_FILE), b"not an offer").unwrap();
            }
        }
        let orphan_copy = peer_dir.join(ArtifactId::generate().as_str());
        fs::create_dir_all(orphan_copy.join("v1")).unwrap();

        let id = ArtifactId::generate();
        assert!(received.record_offer(offer(&id, 1, TIME)).unwrap());

        assert!(garbage.iter().all(|dir| !dir.exists()));
        assert!(orphan_copy.exists(), "a directory holding a version stays");
        assert_eq!(received.list().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_offer_whose_copy_cannot_be_listed_is_never_evicted() {
        let tmp = TempDir::new("artifacts-offer-unlisted");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let ids: Vec<ArtifactId> = (0..=MAX_OFFERS_PER_PEER)
            .map(|_| ArtifactId::generate())
            .collect();
        for (index, id) in ids.iter().take(MAX_OFFERS_PER_PEER).enumerate() {
            received
                .record_offer(offer(id, 1, &offered_at(index)))
                .unwrap();
        }
        let target = tmp.path.join("target");
        fs::create_dir(&target).unwrap();
        let oldest = store.root.join(RECEIVED).join(PEER).join(ids[0].as_str());
        std::os::unix::fs::symlink(&target, oldest.join("v1")).unwrap();

        let newest = &ids[MAX_OFFERS_PER_PEER];
        let at = offered_at(MAX_OFFERS_PER_PEER);
        assert!(received.record_offer(offer(newest, 1, &at)).unwrap());

        assert!(oldest.join(OFFER_FILE).exists());
        assert_eq!(received.local_copy(&ids[1]), None, "the next oldest goes");
        assert!(received.local_copy(newest).is_some());
    }

    #[test]
    fn a_deleted_artifact_reads_as_not_found() {
        let tmp = TempDir::new("artifacts-delete");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        store.delete(&id).unwrap();
        assert!(!store.root.join(OWN).join(id.as_str()).exists());
        let error = store.read(&id, None, None).unwrap_err().to_string();
        assert!(error.contains("No artifact"), "{error}");
        assert!(store.delete(&id).is_err());
        assert!(store.list().unwrap().is_empty());
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_old_version_that_cannot_be_pruned_does_not_fail_the_update() {
        let tmp = TempDir::new("artifacts-prune-fails");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        for _ in 0..4 {
            store.update(&id, bundle(), None, None).unwrap();
        }
        let dir = store.root.join(OWN).join(id.as_str());
        let v1 = dir.join("v1");
        set_mode(&v1, 0o500);
        let updated = store.update(&id, bundle(), None, None);
        set_mode(&v1, 0o700);

        let updated = updated.unwrap();
        assert_eq!(updated.version(), 6);
        assert_eq!(version_dirs(&dir), ["v1", "v2", "v3", "v4", "v5", "v6"]);
        let (newest, meta) = store.list().unwrap().remove(0);
        assert_eq!(newest, updated);
        assert_eq!(meta.updated, updated.updated());
    }

    #[test]
    fn a_create_whose_version_fails_leaves_no_artifact() {
        let tmp = TempDir::new("artifacts-create-fails");
        let store = store(&tmp);
        let id = ArtifactId::generate();
        let dir = store.root.join(OWN).join(id.as_str());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("v1"), b"not a directory").unwrap();

        let created = store.create_as(id, "Site", Kind::Html, None, "index.html", bundle());
        assert!(created.is_err());
        assert!(!dir.exists());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn a_new_offer_is_refused_when_every_held_offer_has_a_copy() {
        let tmp = TempDir::new("artifacts-offer-cap-full");
        let store = store(&tmp);
        let received = store.received(PEER).unwrap();
        let ids: Vec<ArtifactId> = (0..=MAX_OFFERS_PER_PEER)
            .map(|_| ArtifactId::generate())
            .collect();
        for (index, id) in ids.iter().take(MAX_OFFERS_PER_PEER).enumerate() {
            received
                .record_offer(offer(id, 1, &offered_at(index)))
                .unwrap();
            received
                .commit(peer_manifest(id, 1, b"# Hi"), vec![b"# Hi".to_vec()])
                .unwrap();
        }

        let newest = &ids[MAX_OFFERS_PER_PEER];
        let at = offered_at(MAX_OFFERS_PER_PEER);
        assert!(received.record_offer(offer(newest, 1, &at)).is_err());

        assert_eq!(received.local_copy(newest), None);
        let held = received.list();
        assert_eq!(held.len(), MAX_OFFERS_PER_PEER);
        assert!(held.iter().all(|(_, copy)| *copy == LocalCopy::Current(1)));
    }

    #[test]
    fn an_update_keeps_the_settings_and_fields_it_does_not_change() {
        let tmp = TempDir::new("artifacts-update-keeps");
        let store = store(&tmp);
        let code = |name: &str, body: &[u8]| vec![(name.to_string(), body.to_vec())];
        let created = store
            .create(
                "Tool",
                Kind::Code,
                Some("rust".to_string()),
                "main.rs",
                code("main.rs", b"fn main() {}"),
            )
            .unwrap();
        let id = created.id();
        store.set_published(id, true).unwrap();

        let renamed = store
            .update(
                id,
                code("lib.rs", b"pub fn f() {}"),
                Some("Renamed"),
                Some("lib.rs"),
            )
            .unwrap();
        assert_eq!(renamed.title(), "Renamed");
        assert_eq!(renamed.entry(), "lib.rs");

        let kept = store
            .update(id, code("lib.rs", b"pub fn g() {}"), None, None)
            .unwrap();
        assert_eq!(kept.version(), 3);
        assert_eq!(kept.title(), "Renamed");
        assert_eq!(kept.entry(), "lib.rs");
        assert_eq!(kept.kind(), Kind::Code);
        assert_eq!(kept.language(), Some("rust"));
        assert_eq!(kept.created(), created.created());

        let (_, meta) = store.list().unwrap().remove(0);
        assert!(meta.published);
        assert_eq!(meta.created, created.created());
        assert_eq!(meta.updated, kept.updated());
    }

    #[test]
    fn a_directory_planted_as_a_file_is_refused() {
        let tmp = TempDir::new("artifacts-file-dir");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let f0 = store.root.join(OWN).join(id.as_str()).join("v1").join("f0");
        fs::remove_file(&f0).unwrap();
        fs::create_dir(&f0).unwrap();
        let error = store.load(&id, None).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_planted_as_a_file_is_refused_without_blocking() {
        let tmp = TempDir::new("artifacts-file-fifo");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let f0 = store.root.join(OWN).join(id.as_str()).join("v1").join("f0");
        fs::remove_file(&f0).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&f0)
            .status()
            .unwrap();
        assert!(made.success(), "{made}");
        let error = store.load(&id, None).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn leftover_temp_versions_are_swept_on_the_next_write() {
        let tmp = TempDir::new("artifacts-sweep");
        let store = store(&tmp);
        let id = create_bundle(&store).id().clone();
        let dir = store.root.join(OWN).join(id.as_str());
        let leftover = dir.join("v2.tmp-00ff");
        fs::create_dir(&leftover).unwrap();
        fs::write(leftover.join("f0"), b"partial").unwrap();
        fs::File::open(&leftover)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - STALE_TEMP_VERSION_AGE - Duration::from_secs(60),
            )
            .unwrap();
        let in_flight = "v2.tmp-abcd";
        let kept = [
            "v2.tmp-xyz",
            "w2.tmp-00ff",
            "v.tmp-00ff",
            "v2.tmp-",
            in_flight,
        ];
        for name in kept {
            fs::create_dir(dir.join(name)).unwrap();
        }
        fs::write(dir.join("v3.tmp-abcd"), b"a file").unwrap();
        #[cfg(unix)]
        let target = {
            let target = tmp.path.join("target");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("keep"), b"keep").unwrap();
            std::os::unix::fs::symlink(&target, dir.join("v4.tmp-abcd")).unwrap();
            target
        };

        store.update(&id, bundle(), None, None).unwrap();

        assert!(!leftover.exists());
        for name in kept {
            assert!(dir.join(name).is_dir(), "{name}");
        }
        assert!(dir.join("v3.tmp-abcd").is_file());
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(dir.join("v4.tmp-abcd")).is_ok());
            assert!(target.join("keep").exists());
        }
        assert_eq!(version_dirs(&dir), ["v1", "v2"]);
    }
}
