//! The share set: which files under a workspace root a trusted peer may fetch. Two YAML
//! files make it up, the global `<config_dir>/mesh/shares.yaml` and the workspace
//! `<workspace_root>/<workspace config dir>/mesh-shares.yaml`. A mutation lands in the
//! workspace file when it exists and in the global one otherwise, unless the caller picks
//! a layer. Both files are the user's own, so one this build cannot read fails closed the
//! way the trust list does: the whole set serves nothing, nothing is written over it, and
//! the load says so once.
//!
//! Evaluation is deny-first and judged on the file that is actually on disk. A candidate
//! inside either config directory, the workspace's or the global one, or under a `.git`
//! directory at any depth, is refused before any list is consulted, and nothing lifts
//! that; so is run state, and under a configured work root every identity's area but the
//! requester's own and the reserved directories of its sessions; then a user deny from
//! either layer; then the built-in deny of secret names, which an `override` lifts for one
//! exact resolved file; only then does an allow serve it. Deny
//! and built-in deny are judged on both the name the peer sent, a parsed `WirePath`, and
//! the path it resolved to under the share root; allow and override are judged on the
//! resolved path alone. An override grants nothing on its own: an allow must still match,
//! and only the global file's overrides count, since the workspace file arrives with a
//! cloned repository and must not be able to lift the deny on `.env` by itself. Patterns
//! are globs anchored at the share root where `**` alone crosses a `/`. The root is the
//! caller's, never the current directory. A grant from the `GrantStore` lets one peer
//! fetch a named file no allow reaches, after every deny has had its say.

use crate::config::paths;
use crate::mesh::grants::GrantStore;
use crate::mesh::lock::acquire_mesh_lock;
use crate::mesh::notify::{NoticeText, QuotingError};
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::trust::same_hash;
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::{RUN_STATE_DIR, is_reserved_name, names_dir};
use crate::mesh::write_atomically;
use crate::mesh::{
    canonical_hash, canonicalize, display_text, hex_lower, mesh_cache_dir, mesh_config_dir,
    redact_hashes, short,
};
use crate::utils::fs::EXCLUSIVE_LOCK_WAIT;

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SHARES_FILE_VERSION: u64 = 1;
/// The share list is the human's own decisions, so a refusal says what starting fresh costs.
const SHARES_STORE: Store = Store {
    store: "share list",
    record: "share list",
    version: SHARES_FILE_VERSION,
    remedy: Remedy::UserFile("is the share list, and a fresh one shares nothing"),
};
/// How many entries, files and directories alike, one listing visits before it stops
/// and says it was cut short; a workspace with a `node_modules` under `**` would otherwise
/// hash for minutes on a peer's request.
pub(crate) const DEFAULT_LIST_WALK_BOUND: usize = 100_000;
/// Entries per listing page, the wire's cap.
pub(crate) const LIST_PAGE_SIZE: usize = 1_000;
/// Rows the owner's `--all` view of the share root shows before it says it was cut.
pub(crate) const ALL_LIST_ROWS: usize = 200;

/// What no allow reaches, at any depth. The secret names are liftable by an `override`
/// naming the exact file. `.git` and `.git/**` sit here only so the text match, the
/// `builtin_denies` teaching and the completion filter catch them by name: anything under
/// a `.git` directory is `Protected` in `verdict` before an override is consulted, and
/// nothing lifts it. The workspace config directory joins at runtime under its own name.
const BUILTIN_DENY: [&str; 7] = [
    ".env", ".env.*", "*.pem", "*.key", "id_*", ".git", ".git/**",
];

/// The built-in deny patterns as written, for a view that lists them beside the rules.
pub(crate) fn builtin_deny_list() -> &'static [&'static str] {
    &BUILTIN_DENY
}

pub(crate) const GLOB_METACHARACTERS: [char; 6] = ['*', '?', '[', ']', '{', '}'];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharesFile {
    version: u64,
    #[serde(default)]
    allow: Vec<AllowEntry>,
    #[serde(default)]
    deny: Vec<DenyEntry>,
    #[serde(default, rename = "override")]
    overrides: Vec<OverrideEntry>,
}

impl Default for SharesFile {
    fn default() -> Self {
        Self {
            version: SHARES_FILE_VERSION,
            allow: Vec::new(),
            deny: Vec::new(),
            overrides: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AllowEntry {
    pub pattern: String,
    /// Canonical 32-hex identity or destination hash; absent means every trusted peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

impl AllowEntry {
    /// A `peer` that is not canonical 32-hex matches nobody rather than everybody.
    fn applies_to(&self, peer: &PeerRef<'_>) -> bool {
        match &self.peer {
            None => true,
            Some(scoped) => {
                is_canonical_peer(scoped)
                    && (same_hash(scoped, peer.identity) || same_hash(scoped, peer.destination))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DenyEntry {
    pub pattern: String,
}

/// One exact relative file path in the wire grammar, never a pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OverrideEntry {
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layer {
    Global,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub pattern: String,
    pub peer: Option<String>,
    pub layer: Layer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteScope {
    Auto,
    Global,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mutation {
    Allow {
        pattern: String,
        peer: Option<String>,
    },
    Deny {
        pattern: String,
    },
    /// Removes every allow and deny entry with exactly this pattern text, and every
    /// override naming exactly this path, from the target layer.
    Unshare {
        pattern: String,
    },
    Override {
        path: String,
    },
}

impl Mutation {
    fn kind(&self) -> &'static str {
        match self {
            Self::Allow { .. } => "allow",
            Self::Deny { .. } => "deny",
            Self::Unshare { .. } => "unshare",
            Self::Override { .. } => "override",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Applied {
    pub path: PathBuf,
    pub changed: bool,
}

/// A share-list write refused over text a share file or the human wrote, kept apart from
/// the sentence around it so a caller can quote that text as it stands.
#[derive(Debug)]
pub(crate) enum ShareWriteError {
    /// The list was refused at load, or the target file when read again under the lock.
    Refused(String),
    /// The target file, read again under the lock, holds no entry with the pattern.
    NoSuchPattern { file: PathBuf, pattern: String },
}

impl std::fmt::Display for ShareWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "{refusal} Nothing was written."),
            Self::NoSuchPattern { file, pattern } => write!(
                f,
                "No share entry in '{}' has the pattern `{pattern}`; nothing was changed.",
                file.display()
            ),
        }
    }
}

impl std::error::Error for ShareWriteError {}

/// A load refusal as the human sees it: it quotes the file's own text, so escapes are
/// stripped the way a pattern's are.
pub(crate) fn shown_refusal(refusal: &str) -> String {
    display_text(refusal, 4096).unwrap_or_default()
}

/// A `.mesh` error that quotes a share file refused at load; the file's words keep
/// their bytes whatever the prefix.
pub(crate) fn refused_at_load(refusal: &str, tail: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .peer(shown_refusal(refusal))
            .frame(tail),
    )
}

/// A refused share-list write with the share file's words and the human's pattern quoted
/// as they stand; any other error is passed on unchanged.
pub(crate) fn quoted_share_write(err: anyhow::Error) -> anyhow::Error {
    match err.downcast::<ShareWriteError>() {
        Ok(ShareWriteError::Refused(refusal)) => refused_at_load(&refusal, " Nothing was written."),
        Ok(ShareWriteError::NoSuchPattern { file, pattern }) => QuotingError::wrap(
            NoticeText::default()
                .frame("No share entry in '")
                .peer(file.display().to_string())
                .frame("' has the pattern `")
                .peer(pattern)
                .frame("`; nothing was changed."),
        ),
        Err(err) => err,
    }
}

/// Both hashes canonical lowercase 32-hex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PeerRef<'a> {
    pub identity: &'a str,
    pub destination: &'a str,
}

impl PeerRef<'static> {
    /// The reference no scoped allow applies to, so `effective` and the walks answer for
    /// every trusted peer at once: a canonical 32-hex hash never equals an empty string.
    pub(crate) const fn unscoped() -> Self {
        Self {
            identity: "",
            destination: "",
        }
    }
}

/// The verdict on one fetch. `NotShared` covers a file that does not exist, one outside
/// every allow and one a deny refuses alike, so a peer learns nothing about the tree from
/// the answer; only a name the grammar refuses is told which rule it broke, and only a
/// file the peer could otherwise fetch is told it is too large, so a size never leaks
/// for a file the rules would not serve.
#[derive(Debug)]
pub(crate) enum Served {
    File(ServedFile),
    NotShared,
    InvalidPath { rule: &'static str },
    TooLarge { size: u64 },
}

/// The open handle the verdict was reached on, so the reader reads the very file that was
/// judged and not whatever the path names by then.
#[derive(Debug)]
pub(crate) struct ServedFile {
    pub file: fs::File,
    #[cfg(test)]
    pub canonical: PathBuf,
    pub size: u64,
    pub via: Via,
}

/// `Grant` means the serve spent the grant's use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Via {
    Allow,
    Grant,
}

/// Where a candidate stands against the policy: `Denied` is what nothing lifts, `Allowed`
/// is served, and `NotAllowed` is a file no rule names, which only a grant lets through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judgement {
    Denied,
    Allowed,
    NotAllowed,
}

/// `Judgement` with the reason a denial hides, for the human's own listing rather than a
/// peer's answer. `Protected` is a file under a directory nothing lifts, a config
/// directory, a `.git` or run state at any depth, or a work area closed to the requester,
/// and also one that did not resolve to plain segments under the share root, since no
/// rule can serve either; `Denied` is a user deny; `BuiltinDenied` the built-in deny no
/// override lifts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Shared,
    Protected,
    Denied,
    BuiltinDenied,
    NotAllowed,
}

/// One file in a listing, named by the wire path a peer fetches it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    pub path: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub mtime: SystemTime,
}

/// One page of a listing. `truncated` says the walk hit its bound, so files may be
/// missing from every page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Listing {
    pub entries: Vec<Listed>,
    pub truncated: bool,
    pub next: Option<String>,
}

/// The human's view of what `list` serves a peer and what it holds back: every regular
/// file an allow names with its verdict, so a deny that swallows an allow is visible.
/// `truncated` says the walk hit its bound; `capped` that entries past `cap` were cut,
/// and `total` how many there were before the cut.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Resolved {
    pub entries: Vec<ResolvedEntry>,
    pub truncated: bool,
    pub capped: bool,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedEntry {
    pub path: String,
    pub verdict: Verdict,
}

/// How many regular files a walk kept, counted up to `cap`: `capped` says the count
/// stopped there, `truncated` that the walk hit its bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchCount {
    pub files: usize,
    pub capped: bool,
    pub truncated: bool,
}

/// Why the built-in deny names a relative file: by its text, which an override of that
/// text lifts; by what it resolves to on disk, which an override of the text never
/// reaches since overrides are judged on the resolved name; or by its text alone while it
/// is a link to a file the deny does not name, so there is nothing to lift. A link named
/// like a secret that resolves to nothing under the root is told apart too: no fetch
/// through it can succeed, so an override of its text would lift nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuiltinHit {
    ByText,
    ByResolution {
        /// The `/`-separated path under the root the file resolved to.
        resolved: String,
    },
    LinkNamedLikeASecret {
        /// The `/`-separated path under the root the link resolved to.
        resolved: String,
    },
    UnresolvableLink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawEntry {
    pub layer: Layer,
    pub kind: RawKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RawKind {
    Allow {
        pattern: String,
        peer: Option<String>,
    },
    Deny {
        pattern: String,
    },
    Override {
        path: String,
    },
}

/// Where the two files live for one share root, and the directories nothing may serve out
/// of. Path arithmetic only; nothing is read. The workspace config directory's names are
/// taken from the process once, here, so every rule derived from them agrees with where
/// the workspace file was looked up: the first name is the runtime one, where that file
/// lives; every name is protected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShareLocations {
    pub global: PathBuf,
    pub workspace: PathBuf,
    config_dir: PathBuf,
    workspace_root: PathBuf,
    workspace_config_dir_names: Vec<String>,
    mesh_cache_dir: Option<PathBuf>,
    protected: Vec<PathBuf>,
    work_root: Option<PathBuf>,
    serves_work_artifacts: bool,
}

impl ShareLocations {
    pub(crate) fn new(config_dir: &Path, workspace_root: &Path) -> Self {
        let workspace_config_dir_names = paths::workspace_config_dirs();
        Self {
            global: mesh_config_dir(config_dir).join("shares.yaml"),
            workspace: workspace_root
                .join(&workspace_config_dir_names[0])
                .join("mesh-shares.yaml"),
            config_dir: config_dir.to_path_buf(),
            workspace_root: workspace_root.to_path_buf(),
            workspace_config_dir_names,
            mesh_cache_dir: None,
            protected: Vec::new(),
            work_root: None,
            serves_work_artifacts: false,
        }
    }

    /// `new` with the names given rather than read from the process, so a test does not
    /// depend on the env override another test may be holding.
    #[cfg(test)]
    pub(crate) fn with_dir_names(
        config_dir: &Path,
        workspace_root: &Path,
        workspace_config_dir_names: Vec<String>,
    ) -> Self {
        debug_assert!(
            !workspace_config_dir_names.is_empty(),
            "share locations given no workspace config directory name"
        );
        Self {
            global: mesh_config_dir(config_dir).join("shares.yaml"),
            workspace: workspace_root
                .join(&workspace_config_dir_names[0])
                .join("mesh-shares.yaml"),
            config_dir: config_dir.to_path_buf(),
            workspace_root: workspace_root.to_path_buf(),
            workspace_config_dir_names,
            mesh_cache_dir: None,
            protected: Vec::new(),
            work_root: None,
            serves_work_artifacts: false,
        }
    }

    pub(crate) fn with_cache_dir(mut self, cache_dir: &Path) -> Self {
        self.mesh_cache_dir = Some(mesh_cache_dir(cache_dir));
        self
    }

    pub(crate) fn with_protected(mut self, dir: &Path) -> Self {
        self.protected.push(dir.to_path_buf());
        self
    }

    /// The `WorkerConfig::work_root` whose identity areas `ShareRules` keeps from every
    /// requester but their owner.
    pub(crate) fn with_work_root(mut self, work_root: &Path) -> Self {
        self.work_root = Some(work_root.to_path_buf());
        self
    }

    /// Lets a grant serve the requester's own artifacts when the share root is the work
    /// root inside the mesh cache dir. Only a worker sets it; any other node sharing that
    /// directory keeps it protected.
    pub(crate) fn serving_work_artifacts(mut self) -> Self {
        self.serves_work_artifacts = true;
        self
    }

    /// The directories the walk never enters, as they resolve on disk, so a view of the
    /// root can leave out what no rule could ever share.
    pub(crate) fn protected_dirs(&self) -> Vec<PathBuf> {
        protected_dirs(self)
    }
}

/// Both files as loaded. A missing file is an empty layer; a file that cannot be read as
/// this version poisons the whole set: `effective` is empty, `rules` refuses, and so
/// does `apply`, so a corrupt file is never served around nor written over. Refusing
/// the rules outright, rather than serving on empty allows, is what keeps a grant from
/// slipping past a deny the refused file carried.
pub(crate) struct ShareSet {
    locations: ShareLocations,
    global: SharesFile,
    workspace: SharesFile,
    workspace_exists: bool,
    poisoned: Option<String>,
}

impl ShareSet {
    /// Never fails and never creates a file; a refused file is warned about once here and
    /// its refusal kept for `apply` to repeat. The warning is the outer context alone, the
    /// file and the remedy; the offending entry is the user's own text and stays in the
    /// refusal.
    #[cfg(test)]
    pub(crate) fn load(locations: ShareLocations) -> Self {
        let (set, warning) = Self::load_quietly(locations);
        if let Some(warning) = warning {
            warn!("{warning}");
        }
        set
    }

    /// `load` with the warning returned instead of logged, for a caller that loads per
    /// request and must not let a peer make the operator's log repeat itself.
    pub(crate) fn load_quietly(locations: ShareLocations) -> (Self, Option<String>) {
        let mut refusals = Vec::new();
        let mut warnings = Vec::new();
        let mut read = |path: &Path| match read_shares_file(path) {
            Ok(Some(file)) => (file, true),
            Ok(None) => (SharesFile::default(), false),
            Err(err) => {
                refusals.push(redact_hashes(&format!("{err:#}")));
                warnings.push(redact_hashes(&format!("{err}")));
                (SharesFile::default(), true)
            }
        };
        let (global, _) = read(&locations.global);
        let workspace = read(&locations.workspace);
        let poisoned = (!refusals.is_empty()).then(|| refusals.join(" "));
        let warning = (!warnings.is_empty())
            .then(|| format!("{} Nothing is shared until then.", warnings.join(" ")));
        (
            Self {
                locations,
                global,
                workspace: workspace.0,
                workspace_exists: workspace.1,
                poisoned,
            },
            warning,
        )
    }

    /// The allow entries of both layers that apply to `peer`; empty while poisoned.
    pub(crate) fn effective(&self, peer: &PeerRef<'_>) -> Vec<Entry> {
        if self.poisoned.is_some() {
            return Vec::new();
        }
        [
            (Layer::Global, &self.global),
            (Layer::Workspace, &self.workspace),
        ]
        .into_iter()
        .flat_map(|(layer, file)| {
            file.allow
                .iter()
                .filter(|entry| entry.applies_to(peer))
                .map(move |entry| Entry {
                    pattern: entry.pattern.clone(),
                    peer: entry.peer.clone(),
                    layer,
                })
        })
        .collect()
    }

    /// The override entries the workspace file carries, which lift nothing: a repository
    /// can ship that file, so an override there is read and kept but never applied. The
    /// REPL shows them so the human knows to move one to the global file.
    #[cfg(test)]
    pub(crate) fn inert_overrides(&self) -> &[OverrideEntry] {
        if self.poisoned.is_some() {
            return &[];
        }
        &self.workspace.overrides
    }

    /// The compiled policy for `peer`. `case_insensitive` must be the probe result for the
    /// share root's filesystem: `false` is only safe on a case-sensitive root, since a
    /// folding one serves `DOCS/x` past a deny on `docs/**`. A pattern on disk that is not
    /// a glob is an error here rather than a silently dropped rule, and so is a share root
    /// that does not resolve, since every allow is judged under it. A work root that does
    /// not exist has nothing under it to keep back, but one that fails to resolve for any
    /// other reason is an error too, since its areas could not be told apart. Nothing in
    /// this type caches: a `ShareSet` is loaded per evaluation or REPL verb, and a caller
    /// that holds one must reload to see a repaired file.
    pub(crate) fn rules(&self, peer: &PeerRef<'_>, case_insensitive: bool) -> Result<ShareRules> {
        if self.poisoned.is_some() {
            // The refusal itself quotes the hand-edited entry, which `apply` may show the
            // human but a per-request log line must not carry; `load` already warned.
            bail!(
                "A mesh share list was refused when it was loaded, so nothing is shared until it is fixed."
            );
        }
        let canonical_root = self.canonical_root()?;
        let allow = compile(
            self.effective(peer)
                .iter()
                .map(|entry| entry.pattern.as_str()),
            case_insensitive,
        )?;
        let deny = compile(
            self.global
                .deny
                .iter()
                .chain(&self.workspace.deny)
                .map(|entry| entry.pattern.as_str()),
            case_insensitive,
        )?;
        let builtin = self.builtin(case_insensitive)?;
        let overrides = self
            .global
            .overrides
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let work_root = self.canonical_work_root()?;
        let artifact_root = self.artifact_root(&canonical_root, work_root.as_ref());
        Ok(ShareRules {
            allow,
            deny,
            builtin,
            overrides,
            case_insensitive,
            protected_dirs: protected_dirs(&self.locations),
            canonical_root,
            work_root,
            artifact_root,
            requester: peer.identity.to_string(),
        })
    }

    fn canonical_root(&self) -> Result<PathBuf> {
        canonicalize(&self.locations.workspace_root).context("Failed to resolve the share root")
    }

    fn canonical_work_root(&self) -> Result<Option<PathBuf>> {
        let Some(dir) = &self.locations.work_root else {
            return Ok(None);
        };
        match canonicalize(dir) {
            Ok(resolved) => Ok(Some(resolved)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("Failed to resolve the work root"),
        }
    }

    /// The work root and the protected directories that still hold under it, when the
    /// locations serve work artifacts and the share root is the work root strictly inside
    /// the mesh cache dir and inside no other protected directory. The others are resolved
    /// afresh without the cache dir rather than filtered out of the full list, so a
    /// directory configured at the cache dir's own path stays protected.
    fn artifact_root(
        &self,
        canonical_root: &Path,
        work_root: Option<&PathBuf>,
    ) -> Option<(PathBuf, Vec<PathBuf>)> {
        if !self.locations.serves_work_artifacts {
            return None;
        }
        let work_root = work_root.filter(|dir| dir.as_path() == canonical_root)?;
        let cache_dir = canonicalize(self.locations.mesh_cache_dir.as_ref()?).ok()?;
        if *work_root == cache_dir || !work_root.starts_with(&cache_dir) {
            return None;
        }
        let others = protected_dirs(&ShareLocations {
            mesh_cache_dir: None,
            ..self.locations.clone()
        });
        if others.iter().any(|dir| work_root.starts_with(dir)) {
            return None;
        }
        Some((work_root.clone(), others))
    }

    fn builtin(&self, case_insensitive: bool) -> Result<GlobSet> {
        compile(
            builtin_deny_patterns(&self.locations.workspace_config_dir_names)
                .iter()
                .map(String::as_str),
            case_insensitive,
        )
    }

    /// Whether `peer` may fetch `wire_text`, judged on the file as it is on disk and
    /// before it is opened. The grammar is checked before anything is resolved, so a
    /// traversal never reaches the filesystem. A grant serves a file no rule names and
    /// never lifts a deny. The stat comes before the grant's use is spent, so a file too
    /// large to carry keeps its use; the use is reserved before the open, so two fetches
    /// racing for one use cannot both be served, and goes back when the open fails or the
    /// handle turns out larger than the stat said. Only a verdict of served opens the
    /// file, since opening a FIFO waits for a writer that never comes. Every error on the
    /// way is `NotShared`, the same answer an unshared file gets.
    pub(crate) fn is_served(
        &self,
        peer: &PeerRef<'_>,
        wire_text: &str,
        case_insensitive: bool,
        max_bytes: u64,
        grants: Option<(&GrantStore, SystemTime)>,
    ) -> Served {
        let wire = match WirePath::parse(wire_text) {
            Ok(wire) => wire,
            Err(invalid) => return Served::InvalidPath { rule: invalid.rule },
        };
        let candidate = self.locations.workspace_root.join(wire.to_relative_path());
        let Ok(canonical) = canonicalize(&candidate) else {
            return Served::NotShared;
        };
        let rules = match self.rules(peer, case_insensitive) {
            Ok(rules) => rules,
            Err(err) => {
                debug!(
                    "Mesh share rules could not be built, so nothing is served: {}",
                    redact_hashes(&format!("{err}"))
                );
                return Served::NotShared;
            }
        };
        if rules.resolved(&canonical).is_none() {
            return Served::NotShared;
        }
        let grant = match rules.judge(&wire, &canonical) {
            Judgement::Denied => return Served::NotShared,
            Judgement::Allowed => None,
            Judgement::NotAllowed => {
                let Some((store, now)) = grants else {
                    return Served::NotShared;
                };
                match store.is_granted(peer, wire_text, now) {
                    Ok(true) => Some((store, now)),
                    Ok(false) => return Served::NotShared,
                    Err(err) => {
                        debug!(
                            "Mesh grant store could not be read, so no grant applies: {}",
                            redact_hashes(&format!("{err}"))
                        );
                        return Served::NotShared;
                    }
                }
            }
        };
        let Ok(metadata) = fs::metadata(&canonical) else {
            return Served::NotShared;
        };
        if !metadata.is_file() {
            return Served::NotShared;
        }
        if metadata.len() > max_bytes {
            return Served::TooLarge {
                size: metadata.len(),
            };
        }
        if let Some((store, now)) = grant {
            match store.consume(peer, wire_text, now) {
                Ok(true) => {}
                Ok(false) => return Served::NotShared,
                Err(err) => {
                    debug!(
                        "Mesh grant store could not be read, so no grant applies: {}",
                        redact_hashes(&format!("{err}"))
                    );
                    return Served::NotShared;
                }
            }
        }
        let refund = || {
            if let Some((store, now)) = grant
                && let Err(err) = store.refund(peer, wire_text, now)
            {
                debug!(
                    "Mesh grant use could not be refunded: {}",
                    redact_hashes(&format!("{err}"))
                );
            }
        };
        let Some((file, metadata)) = open_regular(&canonical) else {
            refund();
            return Served::NotShared;
        };
        let size = metadata.len();
        if size > max_bytes {
            refund();
            return Served::TooLarge { size };
        }
        let via = if grant.is_some() {
            Via::Grant
        } else {
            Via::Allow
        };
        debug!(
            "Mesh share served: {} ({} bytes)",
            short(&hex_lower(&Sha256::digest(
                canonical.as_os_str().as_encoded_bytes()
            ))),
            size
        );
        Served::File(ServedFile {
            file,
            #[cfg(test)]
            canonical,
            size,
            via,
        })
    }

    /// The resolve, judge and regular-file half of `is_served`, without the grant store,
    /// the size rule or the open, so an access request for a path the rules serve can be
    /// answered without spending or touching anything. A directory an allow matches is
    /// not allowed, since a fetch of it would not be served. Every error reads as not
    /// allowed.
    pub(crate) fn is_allowed(
        &self,
        peer: &PeerRef<'_>,
        wire_text: &str,
        case_insensitive: bool,
    ) -> bool {
        let Ok(wire) = WirePath::parse(wire_text) else {
            return false;
        };
        let candidate = self.locations.workspace_root.join(wire.to_relative_path());
        let Ok(canonical) = canonicalize(&candidate) else {
            return false;
        };
        if !fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file()) {
            return false;
        }
        let Ok(rules) = self.rules(peer, case_insensitive) else {
            return false;
        };
        rules.resolved(&canonical).is_some() && rules.judge(&wire, &canonical) == Judgement::Allowed
    }

    /// The resolve and judge half of `is_served` with nothing stat'ed, opened or spent, so
    /// a verb can tell the human whether a grant or a reference would ever be served
    /// before it commits one. `None` is a name the grammar refuses or one that resolves
    /// to nothing: there is nothing to judge. Rules that cannot be built are the error
    /// `rules` gives, since a set that serves nothing must not read as one with nothing
    /// to lift.
    pub(crate) fn verdict_for(
        &self,
        peer: &PeerRef<'_>,
        wire_text: &str,
        case_insensitive: bool,
    ) -> Result<Option<(Verdict, PathBuf)>> {
        let rules = self.rules(peer, case_insensitive)?;
        let Ok(wire) = WirePath::parse(wire_text) else {
            return Ok(None);
        };
        let candidate = self.locations.workspace_root.join(wire.to_relative_path());
        let Ok(canonical) = canonicalize(&candidate) else {
            return Ok(None);
        };
        Ok(Some((rules.verdict(&wire, &canonical), canonical)))
    }

    /// The files `peer` may fetch, one page at a time. The walk starts at the literal head
    /// of each allow pattern rather than at the root, so a share of `docs/**` never reads
    /// the rest of the tree. Only the page returned is opened and hashed, so a listing of
    /// a large tree costs one walk, not one read of every file. Grants never appear: a
    /// listing is what the share set says, not what one peer was handed once. `next`
    /// names the last entry returned, so a client resumes after what it saw; only when
    /// every candidate on a page fell off during hydration does it name the last
    /// candidate instead, so the client can still move past them.
    pub(crate) fn list(
        &self,
        peer: &PeerRef<'_>,
        prefix: Option<&str>,
        cursor: Option<&str>,
        case_insensitive: bool,
        walk_bound: usize,
    ) -> Listing {
        let rules = match self.rules(peer, case_insensitive) {
            Ok(rules) => rules,
            Err(err) => {
                debug!(
                    "Mesh share rules could not be built, so nothing is listed: {}",
                    redact_hashes(&format!("{err}"))
                );
                return Listing::default();
            }
        };
        let walk = self.walk_allows(&rules, peer, walk_bound);
        let truncated = walk.truncated;
        let mut candidates = walk.sorted();
        candidates.retain(|candidate| candidate.verdict == Verdict::Shared);
        if let Some(prefix) = prefix {
            candidates.retain(|candidate| candidate.path.starts_with(prefix));
        }
        let (page, next) = paginate(candidates, cursor, LIST_PAGE_SIZE);
        let entries = hydrate(page);
        let next = next.map(|cursor| {
            entries
                .last()
                .map_or(cursor, |last| list_cursor(&last.path))
        });
        debug!(
            "Mesh share listed: {} entries on this page, truncated: {truncated}",
            entries.len()
        );
        Listing {
            entries,
            truncated,
            next,
        }
    }

    fn walk_allows<'r>(
        &self,
        rules: &'r ShareRules,
        peer: &PeerRef<'_>,
        walk_bound: usize,
    ) -> Walk<'r> {
        let mut walk = Walk::new(rules, walk_bound, usize::MAX);
        let patterns = self.allow_patterns(peer);
        walk.run_from(patterns.iter().map(String::as_str));
        walk
    }

    fn allow_patterns(&self, peer: &PeerRef<'_>) -> Vec<String> {
        self.effective(peer)
            .into_iter()
            .map(|entry| entry.pattern)
            .collect()
    }

    pub(crate) fn write_target(&self, scope: WriteScope) -> Layer {
        write_target(self.workspace_exists, scope)
    }

    /// Validates `mutation`, writes the target file atomically and only then updates
    /// memory. A mutation the file already holds is `Ok` without a write, and `Applied`
    /// says which. Refused while poisoned, with the load's refusal, so a corrupt file is
    /// never replaced by a fresh one.
    ///
    /// The write is a read-modify-write under `<config_dir>/mesh/shares.yaml.lock`: the
    /// target file is read again under the lock and the mutation applied to that copy,
    /// so two REPLs editing at the same moment keep both edits. One lock guards both
    /// layers, so no lock file lands in the user's workspace config dir; two config dirs
    /// editing one workspace file are two identities and are not serialised. A target
    /// file that is refused when read again is left alone, with its refusal.
    pub(crate) fn apply(&mut self, mutation: Mutation, scope: WriteScope) -> Result<Applied> {
        if let Some(refusal) = &self.poisoned {
            return Err(ShareWriteError::Refused(refusal.clone()).into());
        }
        let layer = self.write_target(scope);
        let (path, file) = match layer {
            Layer::Global => (&self.locations.global, &mut self.global),
            Layer::Workspace => (&self.locations.workspace, &mut self.workspace),
        };
        let _held = acquire_mesh_lock(
            &self.locations.global.with_added_extension("lock"),
            "mesh share list",
            EXCLUSIVE_LOCK_WAIT,
        )?;
        let on_disk = read_shares_file(path)
            .map_err(|err| ShareWriteError::Refused(redact_hashes(&format!("{err:#}"))))?;
        let existed = on_disk.is_some();
        let mut next = on_disk.unwrap_or_default();
        let changed = mutate(&mut next, path, &mutation)?;
        if changed {
            let yaml =
                serde_yaml::to_string(&next).context("Failed to serialize the mesh share list")?;
            // The workspace config dir is shared with the rest of Coyote, which creates it
            // under the umask, so its mode must not depend on which feature made it first.
            if layer == Layer::Workspace
                && let Some(parent) = path.parent()
            {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create directory '{}'", parent.display())
                })?;
            }
            write_atomically(path, yaml.as_bytes())?;
            debug!(
                "Mesh share list '{}' updated: {}",
                path.display(),
                mutation.kind()
            );
        }
        *file = next;
        if layer == Layer::Workspace && (existed || changed) {
            self.workspace_exists = true;
        }
        Ok(Applied {
            path: path.clone(),
            changed,
        })
    }
}

impl ShareSet {
    /// Every entry of both files as written, global first, in file order; empty while
    /// poisoned, like `effective`.
    pub(crate) fn entries(&self) -> Vec<RawEntry> {
        if self.poisoned.is_some() {
            return Vec::new();
        }
        [
            (Layer::Global, &self.global),
            (Layer::Workspace, &self.workspace),
        ]
        .into_iter()
        .flat_map(|(layer, file)| {
            let allow = file.allow.iter().map(|entry| RawKind::Allow {
                pattern: entry.pattern.clone(),
                peer: entry.peer.clone(),
            });
            let deny = file.deny.iter().map(|entry| RawKind::Deny {
                pattern: entry.pattern.clone(),
            });
            let overrides = file.overrides.iter().map(|entry| RawKind::Override {
                path: entry.path.clone(),
            });
            allow
                .chain(deny)
                .chain(overrides)
                .map(move |kind| RawEntry { layer, kind })
        })
        .collect()
    }

    pub(crate) fn locations(&self) -> &ShareLocations {
        &self.locations
    }

    pub(crate) fn workspace_exists(&self) -> bool {
        self.workspace_exists
    }

    pub(crate) fn refusal(&self) -> Option<&str> {
        self.poisoned.as_deref()
    }

    /// `list` with the reasons: every regular file an allow for `peer` names, with the
    /// verdict a fetch of it would get, so the human sees which of their allows a deny or
    /// the built-in list holds back. Nothing is opened or hashed. A set whose rules cannot
    /// be built resolves nothing; `refusal` says why when a file was refused.
    pub(crate) fn resolve(
        &self,
        peer: &PeerRef<'_>,
        case_insensitive: bool,
        walk_bound: usize,
        cap: usize,
    ) -> Resolved {
        let rules = match self.rules(peer, case_insensitive) {
            Ok(rules) => rules,
            Err(err) => {
                debug!(
                    "Mesh share rules could not be built, so nothing is resolved: {}",
                    redact_hashes(&format!("{err}"))
                );
                return Resolved::default();
            }
        };
        self.walk_allows(&rules, peer, walk_bound).resolved(cap)
    }

    /// `resolve` for every file under the share root, whether an allow names it or not,
    /// for the owner's own view; nothing here reaches a peer. Symlinked directories and
    /// names the wire grammar refuses are left out, as no peer could fetch them. A
    /// protected directory is entered one level: its own files get their verdict, and
    /// each directory in it is one `<dir>/` row marked `Protected`, its contents never
    /// read.
    pub(crate) fn resolve_all(
        &self,
        peer: &PeerRef<'_>,
        case_insensitive: bool,
        walk_bound: usize,
        cap: usize,
    ) -> Resolved {
        let rules = match self.rules(peer, case_insensitive) {
            Ok(rules) => rules,
            Err(err) => {
                debug!(
                    "Mesh share rules could not be built, so nothing is resolved: {}",
                    redact_hashes(&format!("{err}"))
                );
                return Resolved::default();
            }
        };
        let mut walk = Walk::new(&rules, walk_bound, usize::MAX).including_unallowed();
        walk.run(rules.canonical_root.clone());
        walk.resolved(cap)
    }

    /// Counts only the `Shared` verdicts, up to `cap` and no further, so a thousand denied
    /// files sorting ahead of one shared file still count as one.
    pub(crate) fn count_shared(
        &self,
        peer: &PeerRef<'_>,
        case_insensitive: bool,
        walk_bound: usize,
        cap: usize,
    ) -> MatchCount {
        let Ok(rules) = self.rules(peer, case_insensitive) else {
            return MatchCount {
                files: 0,
                capped: false,
                truncated: false,
            };
        };
        let mut walk = Walk::new(&rules, walk_bound, cap).keeping_only(Verdict::Shared);
        let patterns = self.allow_patterns(peer);
        walk.run_from(patterns.iter().map(String::as_str));
        let (capped, truncated) = (walk.capped, walk.truncated);
        MatchCount {
            files: walk.sorted().len(),
            capped,
            truncated,
        }
    }

    /// How many regular files under the share root `pattern` alone reaches, counting up
    /// to `cap` and no further, so a verb can ask whether the pattern a human is about to
    /// write is broad before it writes it. Independent of every allow and deny on disk;
    /// `.git` and the protected directories are never entered and a symlinked directory
    /// never followed, as in `list`. Fails only for a pattern the files would refuse or a
    /// root that does not resolve.
    pub(crate) fn count_matches(
        &self,
        pattern: &str,
        case_insensitive: bool,
        walk_bound: usize,
        cap: usize,
    ) -> Result<MatchCount> {
        self.sample_matches(pattern, case_insensitive, walk_bound, cap, 0)
            .map(|(count, _)| count)
    }

    /// `count_matches`, with the first `sample` of the matched paths in path order.
    pub(crate) fn sample_matches(
        &self,
        pattern: &str,
        case_insensitive: bool,
        walk_bound: usize,
        cap: usize,
        sample: usize,
    ) -> Result<(MatchCount, Vec<String>)> {
        validate_pattern(pattern)?;
        let rules = ShareRules {
            allow: compile([pattern], case_insensitive)?,
            deny: GlobSet::empty(),
            builtin: GlobSet::empty(),
            overrides: Vec::new(),
            case_insensitive,
            protected_dirs: protected_dirs(&self.locations),
            canonical_root: self.canonical_root()?,
            work_root: None,
            artifact_root: None,
            requester: String::new(),
        };
        let mut walk = Walk::new(&rules, walk_bound, cap);
        walk.run_from([pattern]);
        let count = MatchCount {
            files: walk.candidates.len(),
            capped: walk.capped,
            truncated: walk.truncated,
        };
        let paths = walk
            .sorted()
            .into_iter()
            .take(sample)
            .map(|candidate| candidate.path)
            .collect();
        Ok((count, paths))
    }

    /// The directory nothing may serve out of that `pattern` names or lands in, so
    /// `allow` and `deny` refuse it before anything is walked or written: `.git` or the
    /// workspace config directory, under either name it goes by, as any segment, even
    /// one behind a glob; or a literal prefix that resolves into a `.git` anywhere on its
    /// path, or into any directory the walk skips, such as a configured inbox under the
    /// root. Names the protected directory, not the pattern's first segment.
    pub(crate) fn protected_head(&self, pattern: &str) -> Option<String> {
        if let Some(segment) =
            protected_segment(pattern, &self.locations.workspace_config_dir_names)
        {
            return Some(segment.to_string());
        }
        let root = self.canonical_root().ok()?;
        let literal = literal_segments(pattern);
        // The deepest literal prefix that resolves: a tail that does not exist still sits
        // under whatever the prefix lands in.
        let resolved = (1..=literal.len())
            .rev()
            .find_map(|depth| canonicalize(&root.join(literal[..depth].join("/"))).ok())?;
        // The walk skips `.git` by name, so a link into one is not among `protected_dirs`.
        if resolved
            .strip_prefix(&root)
            .is_ok_and(|relative| relative.components().any(|part| part.as_os_str() == ".git"))
        {
            return Some(".git".to_string());
        }
        let dir = protected_dirs(&self.locations)
            .into_iter()
            .find(|dir| resolved.starts_with(dir))?;
        segments_under(&root, &dir)
            .map(|segments| segments.join("/"))
            .or_else(|| Some(dir.file_name()?.to_string_lossy().into_owned()))
    }

    /// Whether the built-in deny, with the workspace config directory, names this one
    /// relative file: by its text, and by what it resolves to under the root when it
    /// exists, so a link to a secret is caught as a fetch of it would be. This is what a
    /// forced allow of such a file has to be told about; `BuiltinHit` says what each kind
    /// of hit means for an override.
    pub(crate) fn builtin_denies(
        &self,
        path: &str,
        case_insensitive: bool,
    ) -> Result<Option<BuiltinHit>> {
        let builtin = self.builtin(case_insensitive)?;
        let by_text = builtin.is_match(path);
        let Some(resolved) = self.resolved_name(path) else {
            if by_text && self.has_link(path) {
                return Ok(Some(BuiltinHit::UnresolvableLink));
            }
            return Ok(by_text.then_some(BuiltinHit::ByText));
        };
        let same_name = if case_insensitive {
            path.to_lowercase() == resolved.to_lowercase()
        } else {
            path == resolved
        };
        if same_name {
            return Ok(by_text.then_some(BuiltinHit::ByText));
        }
        if builtin.is_match(&resolved) {
            return Ok(Some(BuiltinHit::ByResolution { resolved }));
        }
        Ok(by_text.then_some(BuiltinHit::LinkNamedLikeASecret { resolved }))
    }

    /// The `/`-separated path under the root that `root/path` resolves to on disk; `None`
    /// when it does not exist or lands outside the root.
    fn resolved_name(&self, path: &str) -> Option<String> {
        let root = self.canonical_root().ok()?;
        let canonical = canonicalize(&root.join(path)).ok()?;
        Some(segments_under(&root, &canonical)?.join("/"))
    }

    /// Whether any leading run of `path`'s segments is itself a symlink.
    fn has_link(&self, path: &str) -> bool {
        let mut prefix = self.locations.workspace_root.clone();
        path.split('/').any(|segment| {
            prefix.push(segment);
            fs::symlink_metadata(&prefix).is_ok_and(|meta| meta.file_type().is_symlink())
        })
    }
}

pub(crate) fn write_target(workspace_exists: bool, scope: WriteScope) -> Layer {
    match scope {
        WriteScope::Auto if workspace_exists => Layer::Workspace,
        WriteScope::Auto | WriteScope::Global => Layer::Global,
        WriteScope::Workspace => Layer::Workspace,
    }
}

/// The compiled policy, applied after the caller has resolved `root/path` on disk. Deny
/// always wins: a protected directory, run state, or a work area closed to the requester
/// first, which nothing lifts; then a user deny from either layer; then the built-in deny
/// unless a global override names this exact file; and only then does an allow serve the
/// file. Deny is judged on both the name the peer sent and the path it resolved to under
/// the share root, so no alias dodges one; allow and override are judged on the resolved
/// path alone, so a symlink serves only what an allow names on disk. An override lifts
/// the built-in layer alone and grants nothing. A worker sharing its own work root inside
/// the mesh cache dir is the one exception to the cache dir's protection: there only a
/// grant serves, never an allow.
pub(crate) struct ShareRules {
    allow: GlobSet,
    deny: GlobSet,
    builtin: GlobSet,
    overrides: Vec<String>,
    case_insensitive: bool,
    protected_dirs: Vec<PathBuf>,
    canonical_root: PathBuf,
    /// `None` when no work root is configured or it does not exist, so nothing is under it.
    work_root: Option<PathBuf>,
    /// The work root that is also the share root, inside the mesh cache dir, with the
    /// protected directories other than that cache dir; `None` everywhere else.
    artifact_root: Option<(PathBuf, Vec<PathBuf>)>,
    /// The identity hash naming the one area under `work_root` the requester may be served
    /// from; empty for `PeerRef::unscoped`, which owns none.
    requester: String,
}

impl ShareRules {
    #[cfg(test)]
    pub(crate) fn permits(&self, wire: &WirePath, canonical: &Path) -> bool {
        self.judge(wire, canonical) == Judgement::Allowed
    }

    /// `wire` is the path as the peer sent it; `canonical` is `crate::mesh::canonicalize`
    /// of `root/wire`, which a symlink may have taken anywhere. The caller resolves with
    /// that helper so root and file share one spelling on Windows, where a `\\?\` path
    /// would fail the root prefix check. A candidate outside the share root, the root
    /// itself, or one whose resolved path is not UTF-8, is `Denied` like anything a deny
    /// names, so no grant reaches it either.
    pub(crate) fn judge(&self, wire: &WirePath, canonical: &Path) -> Judgement {
        match self.verdict(wire, canonical) {
            Verdict::Shared => Judgement::Allowed,
            Verdict::NotAllowed => Judgement::NotAllowed,
            Verdict::Protected | Verdict::Denied | Verdict::BuiltinDenied => Judgement::Denied,
        }
    }

    /// `judge` with the reason kept; the one place the order of the rules is written.
    pub(crate) fn verdict(&self, wire: &WirePath, canonical: &Path) -> Verdict {
        let lifted = self
            .artifact_root
            .as_ref()
            .filter(|(root, _)| canonical.starts_with(root));
        let protected = match lifted {
            Some((_, others)) => others.iter().any(|dir| canonical.starts_with(dir)),
            None => self.is_protected(canonical),
        };
        if protected {
            return Verdict::Protected;
        }
        let Some(resolved) = self.resolved(canonical) else {
            return Verdict::Protected;
        };
        if resolved.split('/').any(|segment| segment == ".git") {
            return Verdict::Protected;
        }
        if is_run_state(wire, &resolved) || self.in_closed_work_area(wire, canonical) {
            return Verdict::Protected;
        }
        let alias = wire.segments().collect::<Vec<_>>().join("/");
        if self.deny.is_match(&alias) || self.deny.is_match(&resolved) {
            return Verdict::Denied;
        }
        if (self.builtin.is_match(&alias) || self.builtin.is_match(&resolved))
            && !self.overridden(&resolved)
        {
            return Verdict::BuiltinDenied;
        }
        if lifted.is_some() {
            return Verdict::NotAllowed;
        }
        if self.allow.is_match(&resolved) {
            Verdict::Shared
        } else {
            Verdict::NotAllowed
        }
    }

    /// Whether an allow names what `canonical` resolved to, whatever the denies say.
    fn allow_names(&self, canonical: &Path) -> bool {
        self.resolved(canonical)
            .is_some_and(|resolved| self.allow.is_match(&resolved))
    }

    fn is_protected(&self, canonical: &Path) -> bool {
        self.protected_dirs
            .iter()
            .any(|dir| canonical.starts_with(dir))
    }

    /// Whether the file, or the name the peer sent, lies under the work root outside the
    /// requester's own identity area, or in a reserved directory of one of its sessions.
    /// The name is judged too, so a link inside another identity's area that leads back out
    /// of it is refused as the area itself is.
    fn in_closed_work_area(&self, wire: &WirePath, canonical: &Path) -> bool {
        let Some(work_root) = &self.work_root else {
            return false;
        };
        let named = self.canonical_root.join(wire.to_relative_path());
        [canonical, named.as_path()].into_iter().any(|path| {
            let segments = if self.case_insensitive {
                segments_under_folded(work_root, path)
            } else {
                segments_under(work_root, path)
            };
            segments.is_some_and(|segments| match segments.as_slice() {
                [] => true,
                [identity, ..] if *identity != self.requester => true,
                [_identity, _session, first, ..] => is_reserved_name(first),
                _ => false,
            })
        })
    }

    /// The `/`-separated path of `canonical` under the share root; `None` for a path that
    /// is not plain segments below it: the root itself is no file to serve, and `..` or
    /// a root here means the caller did not resolve it.
    fn resolved(&self, canonical: &Path) -> Option<String> {
        let segments = segments_under(&self.canonical_root, canonical)?;
        (!segments.is_empty()).then(|| segments.join("/"))
    }

    fn overridden(&self, resolved: &str) -> bool {
        self.overrides.iter().any(|path| {
            if self.case_insensitive {
                path.to_lowercase() == resolved.to_lowercase()
            } else {
                path == resolved
            }
        })
    }
}

/// Whether `root`'s filesystem folds case, learned by creating a file there and looking
/// for it under the other case. The answer is what `rules` and `is_served` take as
/// `case_insensitive`, so a caller that cannot learn it fails closed rather than guessing
/// `false`. The probe is the one file this module ever removes, and it refuses to touch a
/// file that was already there under its name.
pub(crate) fn probe_case_insensitive(root: &Path) -> Result<bool> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!(".coyote-case-probe-{}-{nanos}", std::process::id());
    let probe = root.join(&name);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .context("Failed to create a case probe file under the share root")?;
    let folds = fs::symlink_metadata(root.join(name.to_ascii_uppercase())).is_ok();
    let _ = fs::remove_file(&probe);
    Ok(folds)
}

/// A read-only stand-in for `probe_case_insensitive` where nothing may be created under
/// the root yet, as in the views shown before the human consents to serving the tree:
/// the first entry of `root` with an ASCII letter in its name is looked up under the
/// other case. `None` when the directory cannot be read or holds no such entry. A root
/// holding both spellings of a name reads as folding, which over-states at consent;
/// that is the safe direction, since the denies are then judged across case too.
pub(crate) fn case_folding_hint(root: &Path) -> Option<bool> {
    let name = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .find(|name| name.chars().any(|c| c.is_ascii_alphabetic()))?;
    let swapped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    Some(fs::symlink_metadata(root.join(swapped)).is_ok())
}

/// The directory walk behind `list`, `resolve`, `resolve_all` and `count_matches`: an
/// explicit stack, a budget of entries to visit, a cap on the files kept, and every
/// regular file an allow names (every file, for the `--all` walk), unopened and with its
/// verdict, so one traversal serves a peer's listing and the human's view of what the
/// denies hold back. Symlinked directories are never entered, since a link can take the
/// walk anywhere and `**` is the user's promise about this tree alone; a symlinked file
/// is judged on what it resolves to, as a fetch of it would be. `.git` and the protected
/// directories are never entered by served reads; the `--all` walk lists a protected
/// directory's own files and never descends further.
struct Walk<'a> {
    rules: &'a ShareRules,
    remaining: usize,
    truncated: bool,
    /// Rows kept before the walk stops (collapsed `<dir>/` rows count); `usize::MAX`
    /// keeps them all.
    cap: usize,
    capped: bool,
    /// When set, only files with this verdict are kept and counted against `cap`.
    only: Option<Verdict>,
    /// Keeps files no allow names and enters protected directories one level, for the
    /// owner's `--all` view.
    all: bool,
    candidates: Vec<Candidate>,
}

/// Kept unopened until `hydrate` reads the page it lands on.
struct Candidate {
    path: String,
    canonical: PathBuf,
    verdict: Verdict,
}

impl<'a> Walk<'a> {
    fn new(rules: &'a ShareRules, walk_bound: usize, cap: usize) -> Self {
        Self {
            rules,
            remaining: walk_bound,
            truncated: false,
            cap,
            capped: false,
            only: None,
            all: false,
            candidates: Vec::new(),
        }
    }

    fn keeping_only(mut self, verdict: Verdict) -> Self {
        self.only = Some(verdict);
        self
    }

    fn including_unallowed(mut self) -> Self {
        self.all = true;
        self
    }

    /// Walks from the literal head of each pattern rather than from the root, so a share
    /// of `docs/**` never reads the rest of the tree.
    fn run_from<'p>(&mut self, patterns: impl IntoIterator<Item = &'p str>) {
        for start in start_dirs(patterns) {
            let start = start
                .split('/')
                .filter(|segment| !segment.is_empty())
                .fold(self.rules.canonical_root.clone(), |path, segment| {
                    path.join(segment)
                });
            // A pattern's literal head may itself pass through a link, and the walk only
            // refuses links it meets on the way down; so the start is resolved and must
            // still lie in the root, or there is nothing under it an allow could name.
            let Ok(start) = canonicalize(&start) else {
                continue;
            };
            if !start.starts_with(&self.rules.canonical_root) || self.rules.is_protected(&start) {
                continue;
            }
            self.run(start);
        }
    }

    fn run(&mut self, start: PathBuf) {
        let mut stack = vec![(start, false)];
        while let Some((path, in_protected)) = stack.pop() {
            if self.capped {
                return;
            }
            if self.remaining == 0 {
                self.truncated = true;
                return;
            }
            self.remaining -= 1;
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                if in_protected {
                    self.collapsed(&path);
                    continue;
                }
                let protected = path.file_name().is_some_and(|name| name == ".git")
                    || self.rules.is_protected(&path);
                if protected && !self.all {
                    continue;
                }
                let Ok(children) = fs::read_dir(&path) else {
                    continue;
                };
                stack.extend(children.flatten().map(|child| (child.path(), protected)));
            } else if metadata.is_file() || metadata.file_type().is_symlink() {
                self.file(&path);
            }
        }
    }

    /// Keeps `path` if its name under the root is a wire path and an allow names what it
    /// resolves to, a regular file; the `--all` walk does not ask for the allow. A name
    /// the grammar refuses is left out, since no peer could fetch it.
    fn file(&mut self, path: &Path) {
        let Some(wire_text) = self.wire_text(path) else {
            return;
        };
        let Ok(wire) = WirePath::parse(&wire_text) else {
            return;
        };
        let Ok(canonical) = canonicalize(path) else {
            return;
        };
        if !self.all && !self.rules.allow_names(&canonical) {
            return;
        }
        if !fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file()) {
            return;
        }
        let verdict = self.rules.verdict(&wire, &canonical);
        self.keep(Candidate {
            path: wire_text,
            canonical,
            verdict,
        });
    }

    /// A directory inside a protected one, kept as a single `<dir>/` row so the owner
    /// sees it exists without the walk reading what it holds. A name the grammar refuses
    /// is left out, as in `file`, so a raw name never reaches the terminal.
    fn collapsed(&mut self, path: &Path) {
        let Some(wire_text) = self.wire_text(path) else {
            return;
        };
        if WirePath::parse(&wire_text).is_err() {
            return;
        }
        self.keep(Candidate {
            path: format!("{wire_text}/"),
            canonical: path.to_path_buf(),
            verdict: Verdict::Protected,
        });
    }

    fn keep(&mut self, candidate: Candidate) {
        if self.only.is_some_and(|only| only != candidate.verdict) {
            return;
        }
        self.candidates.push(candidate);
        self.capped = self.candidates.len() >= self.cap;
    }

    fn wire_text(&self, path: &Path) -> Option<String> {
        Some(segments_under(&self.rules.canonical_root, path)?.join("/"))
    }

    fn sorted(self) -> Vec<Candidate> {
        let mut candidates = self.candidates;
        candidates.sort_by(|left, right| left.path.cmp(&right.path));
        candidates.dedup_by(|left, right| left.path == right.path);
        candidates
    }

    fn resolved(self, cap: usize) -> Resolved {
        let truncated = self.truncated;
        let mut entries: Vec<ResolvedEntry> = self
            .sorted()
            .into_iter()
            .map(|candidate| ResolvedEntry {
                path: candidate.path,
                verdict: candidate.verdict,
            })
            .collect();
        let total = entries.len();
        entries.truncate(cap);
        Resolved {
            entries,
            truncated,
            capped: total > cap,
            total,
        }
    }
}

/// The plain segments of `path` below `root`; `None` when `path` is not under `root` or
/// has anything but UTF-8 normal segments there, since `..` or a root prefix means the
/// caller did not resolve it.
fn segments_under<'a>(root: &Path, path: &'a Path) -> Option<Vec<&'a str>> {
    path.strip_prefix(root)
        .ok()?
        .components()
        .map(|component| match component {
            Component::Normal(segment) => segment.to_str(),
            _ => None,
        })
        .collect()
}

/// `segments_under` matching `root`'s own segments without regard to case, since on some
/// case-folding filesystems canonicalizing keeps the spelling a peer asked for.
fn segments_under_folded<'a>(root: &Path, path: &'a Path) -> Option<Vec<&'a str>> {
    let mut rest = path.components();
    for expected in root.components() {
        let found = rest.next()?;
        if found != expected
            && fold(found.as_os_str().to_str()?) != fold(expected.as_os_str().to_str()?)
        {
            return None;
        }
    }
    segments_under(Path::new(""), rest.as_path())
}

/// The full case fold `names_dir` applies, under which a long s matches `s`.
fn fold(segment: &str) -> String {
    segment.to_uppercase().to_lowercase()
}

/// Whether the peer's name or the resolved file passes through a run state directory at
/// any depth, under any spelling `names_dir` accepts: outcome files are never served.
/// Only directory segments count, so a plain file named like a short name stays shared.
fn is_run_state(wire: &WirePath, resolved: &str) -> bool {
    let wire = wire.segments().collect::<Vec<_>>();
    let resolved = resolved.split('/').collect::<Vec<_>>();
    [wire, resolved].iter().any(|segments| {
        segments
            .split_last()
            .is_some_and(|(_, dirs)| dirs.iter().any(|segment| names_dir(segment, RUN_STATE_DIR)))
    })
}

/// `canonical` opened, with the metadata of that very handle, or `None` for anything but
/// a regular file. The path is checked before the open because opening a FIFO waits for a
/// writer that never comes, and the handle after it so a swap between the two changes
/// nothing.
fn open_regular(canonical: &Path) -> Option<(fs::File, fs::Metadata)> {
    if !fs::metadata(canonical).ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(canonical).ok()?;
    let metadata = file.metadata().ok()?;
    metadata.is_file().then_some((file, metadata))
}

/// Opens and hashes the one page a peer will see. A candidate that is no longer a regular
/// file, or cannot be read, is left off the page rather than failing it.
fn hydrate(page: Vec<Candidate>) -> Vec<Listed> {
    page.into_iter()
        .filter_map(|candidate| {
            let (file, metadata) = open_regular(&candidate.canonical)?;
            let sha256 = sha256_of(file).ok()?;
            Some(Listed {
                path: candidate.path,
                size: metadata.len(),
                sha256,
                mtime: metadata.modified().unwrap_or(UNIX_EPOCH),
            })
        })
        .collect()
}

/// Streams `file` through the hasher rather than reading it whole, since a listing may
/// meet files far larger than anything the wire would carry.
fn sha256_of(file: fs::File) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    io::copy(&mut io::BufReader::new(file), &mut hasher)?;
    Ok(hasher.finalize().into())
}

/// Where the walk for each pattern begins: the longest run of leading segments with no
/// glob metacharacter, so `docs/**` starts at `docs` and `**` at the root. A start under
/// another start is dropped, since the outer walk reaches it.
fn start_dirs<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut starts: Vec<String> = patterns
        .into_iter()
        .map(|pattern| {
            pattern
                .split('/')
                .take_while(|segment| !segment.contains(GLOB_METACHARACTERS))
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect();
    starts.sort();
    starts.dedup();
    let all = starts.clone();
    starts.retain(|start| {
        !all.iter().any(|outer| {
            outer != start
                && (outer.is_empty()
                    || start
                        .strip_prefix(outer.as_str())
                        .is_some_and(|rest| rest.starts_with('/')))
        })
    });
    starts
}

/// The page of `candidates` after the one `cursor` ends, or the first page when there is no
/// cursor or none matches: a cursor from a listing that has since changed starts over
/// rather than skipping an unknown amount.
fn paginate(
    candidates: Vec<Candidate>,
    cursor: Option<&str>,
    page_size: usize,
) -> (Vec<Candidate>, Option<String>) {
    let from = cursor
        .and_then(|cursor| {
            candidates
                .iter()
                .position(|candidate| list_cursor(&candidate.path) == cursor)
        })
        .map_or(0, |at| at + 1);
    let mut page: Vec<Candidate> = candidates.into_iter().skip(from).collect();
    let next = if page.len() > page_size {
        page.truncate(page_size);
        page.last().map(|candidate| list_cursor(&candidate.path))
    } else {
        None
    };
    (page, next)
}

/// The cursor that names the page ending at `path`: a hash rather than the path itself,
/// so a cursor on the wire never carries a file name.
pub(crate) fn list_cursor(path: &str) -> String {
    hex_lower(&Sha256::digest(path.as_bytes()))[..32].to_string()
}

/// Every built-in pattern at the share root and at any depth below it, plus the workspace
/// config directory under each name it goes by, escaped so a name is matched literally.
fn builtin_deny_patterns(workspace_config_dir_names: &[String]) -> Vec<String> {
    BUILTIN_DENY
        .iter()
        .map(|pattern| (*pattern).to_string())
        .chain(
            workspace_config_dir_names
                .iter()
                .map(|name| format!("{}/**", globset::escape(name))),
        )
        .flat_map(|pattern| [format!("**/{pattern}"), pattern])
        .collect()
}

/// The first segment of `pattern`, at any depth and behind any glob, that names a
/// directory nothing may serve out of by name alone: `.git`, or the workspace config
/// directory under any name it goes by. Whole-segment equality, so `.github` and
/// `foo.git` are ordinary, and a glob segment never matches. The walk never enters such a
/// directory, so a rule under one is dead at any depth. Needs no root, so a verb can say
/// so before the gate.
pub(crate) fn protected_segment<'a>(
    pattern: &'a str,
    workspace_config_dir_names: &[String],
) -> Option<&'a str> {
    pattern.split('/').find(|segment| {
        *segment == ".git"
            || workspace_config_dir_names
                .iter()
                .any(|name| name == segment)
    })
}

fn literal_segments(pattern: &str) -> Vec<&str> {
    pattern
        .split('/')
        .take_while(|segment| !segment.contains(GLOB_METACHARACTERS))
        .collect()
}

/// The directories nothing lifts, as they resolve on disk: the workspace config directory
/// under each name it goes by, since an absolute env override lands where a name glob
/// would miss, and the global config directory, which a share root above it would
/// otherwise serve, the mesh cache directory when the caller named one, and whatever else
/// `with_protected` added. A directory that does not resolve holds nothing to protect.
fn protected_dirs(locations: &ShareLocations) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = locations
        .workspace_config_dir_names
        .iter()
        .map(|name| locations.workspace_root.join(name))
        .chain([locations.config_dir.clone()])
        .chain(locations.mesh_cache_dir.clone())
        .chain(locations.protected.iter().cloned())
        .filter_map(|dir| canonicalize(&dir).ok())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn glob(pattern: &str, case_insensitive: bool) -> Result<Glob> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .case_insensitive(case_insensitive)
        .build()
        .with_context(|| format!("Share pattern `{pattern}` is not a valid glob"))
}

fn compile<'a>(
    patterns: impl IntoIterator<Item = &'a str>,
    case_insensitive: bool,
) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(glob(pattern, case_insensitive)?);
    }
    set.build().context("Failed to compile the share patterns")
}

/// Any text that is not canonical lowercase 32-hex scopes an allow entry to nobody.
pub(crate) fn is_canonical_peer(peer: &str) -> bool {
    canonical_hash(peer).as_deref() == Some(peer)
}

/// Whether `pattern` reaches the whole tree: its first segment is `**`, so `**`,
/// `**/*.md` and `**/x` are broad where `docs/**` is not.
pub(crate) fn is_broad_pattern(pattern: &str) -> bool {
    pattern.split('/').next() == Some("**")
}

/// What a completion for `allow` or `deny` must not offer: `.git`, the workspace config
/// directory under every name it goes by, or anything the built-in deny matches by name,
/// judged across case when the root folds it so nothing is offered that the verb then
/// refuses. Built once per completion. No I/O. The built-in set is this module's own
/// constants, so one that fails to compile is a bug and hides everything.
pub(crate) struct CompletionFilter {
    config_dir_names: Vec<String>,
    builtin: BuiltinDeny,
}

impl CompletionFilter {
    pub(crate) fn new(workspace_config_dir_names: &[String], case_insensitive: bool) -> Self {
        Self {
            config_dir_names: workspace_config_dir_names.to_vec(),
            builtin: BuiltinDeny::new(workspace_config_dir_names, case_insensitive),
        }
    }

    pub(crate) fn is_hidden(&self, relative: &str) -> bool {
        self.config_dir_names.iter().any(|name| name == relative) || self.builtin.names(relative)
    }
}

/// The built-in deny judged by name alone, for a caller with no `ShareSet` to ask. No
/// I/O. The patterns are this module's own constants, so a set that fails to compile is
/// a bug and names everything.
pub(crate) struct BuiltinDeny(Option<GlobSet>);

impl BuiltinDeny {
    pub(crate) fn new(workspace_config_dir_names: &[String], case_insensitive: bool) -> Self {
        let patterns = builtin_deny_patterns(workspace_config_dir_names);
        Self(compile(patterns.iter().map(String::as_str), case_insensitive).ok())
    }

    pub(crate) fn names(&self, relative: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|builtin| builtin.is_match(relative))
    }
}

/// `Ok(false)` means the file already says so and nothing needs writing.
fn mutate(file: &mut SharesFile, path: &Path, mutation: &Mutation) -> Result<bool> {
    match mutation {
        Mutation::Allow { pattern, peer } => {
            validate_pattern(pattern)?;
            let peer = peer.as_deref().map(canonical_peer).transpose()?;
            let entry = AllowEntry {
                pattern: pattern.clone(),
                peer,
            };
            Ok(push_unless_present(&mut file.allow, entry))
        }
        Mutation::Deny { pattern } => {
            validate_pattern(pattern)?;
            let entry = DenyEntry {
                pattern: pattern.clone(),
            };
            Ok(push_unless_present(&mut file.deny, entry))
        }
        Mutation::Unshare { pattern } => {
            let before = (file.allow.len(), file.deny.len(), file.overrides.len());
            file.allow.retain(|entry| entry.pattern != *pattern);
            file.deny.retain(|entry| entry.pattern != *pattern);
            file.overrides.retain(|entry| entry.path != *pattern);
            if (file.allow.len(), file.deny.len(), file.overrides.len()) == before {
                return Err(ShareWriteError::NoSuchPattern {
                    file: path.to_path_buf(),
                    pattern: pattern.clone(),
                }
                .into());
            }
            Ok(true)
        }
        Mutation::Override { path: file_path } => {
            validate_override(file_path)?;
            let entry = OverrideEntry {
                path: file_path.clone(),
            };
            Ok(push_unless_present(&mut file.overrides, entry))
        }
    }
}

fn push_unless_present<T: PartialEq>(entries: &mut Vec<T>, entry: T) -> bool {
    if entries.contains(&entry) {
        return false;
    }
    entries.push(entry);
    true
}

/// The teaching refusal for a token that is not a peer hash lives here so the verbs say
/// it in one place.
pub(crate) fn canonical_peer(peer: &str) -> Result<String> {
    canonical_hash(peer).ok_or_else(|| {
        anyhow!(
            "`{peer}` is not a user ID or session address; scope a share to one by the 32-hex user ID or session address `.mesh people list` shows."
        )
    })
}

fn has_drive_prefix(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':')
}

/// The teaching refusals for a pattern as the share files take it; the verbs run them
/// before anything is walked so the human hears the rule, not a glob error.
pub(crate) fn validate_pattern(pattern: &str) -> Result<()> {
    if pattern.contains('\\') {
        bail!(
            "Share patterns use `/` between segments on every platform; `{pattern}` carries a `\\`. Write it with `/`."
        );
    }
    if pattern.starts_with('/') || has_drive_prefix(pattern) {
        bail!(
            "Share patterns are relative to the workspace root; `docs/**` means docs under whichever workspace is open. `{pattern}` starts at the filesystem root: drop that prefix."
        );
    }
    if pattern
        .split('/')
        .any(|segment| matches!(segment, "" | "." | ".."))
    {
        bail!(
            "Share pattern `{pattern}` has an empty, `.` or `..` segment; name the path from the workspace root down, like `docs/**`."
        );
    }
    glob(pattern, false)?;
    Ok(())
}

pub(crate) fn validate_override(path: &str) -> Result<()> {
    if path.contains(GLOB_METACHARACTERS) {
        bail!(
            "An override lifts the built-in deny for one exact file; `{path}` is a pattern. Name the file."
        );
    }
    WirePath::parse(path).with_context(|| {
        format!(
            "An override names one exact file by its `/`-separated path from the workspace root; `{path}` is not one"
        )
    })?;
    Ok(())
}

fn read_shares_file(path: &Path) -> Result<Option<SharesFile>> {
    match fs::read_to_string(path) {
        Ok(text) => parse_shares_file(path, &text).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(err).with_context(|| format!("Failed to read mesh share list '{}'", path.display()))
        }
    }
}

/// Refuses in place, setting nothing aside, a list it cannot read at this version or with an entry to fix.
fn parse_shares_file(path: &Path, text: &str) -> Result<SharesFile> {
    let file: SharesFile = SHARES_STORE
        .decode_versioned(text.as_bytes(), Format::Yaml)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                anyhow!(err).context(SHARES_STORE.unversioned_refusal(path, None))
            }
            Undecoded::Version(found) => anyhow!(SHARES_STORE.version_refusal(path, None, found)),
            Undecoded::Malformed(err) => anyhow!(err).context(format!(
                "Mesh share list '{}' could not be parsed as version {SHARES_FILE_VERSION}. {}",
                path.display(),
                SHARES_STORE.remedy.sentence()
            )),
        })?;
    // A hand-edited pattern or override path the write path would have refused is refused
    // here too, so neither is ever inert; a `peer` that is not canonical can only narrow an
    // allow, so it loads and matches nobody.
    validate_entries(&file).with_context(|| {
        format!(
            "Mesh share list '{}' has an entry to fix or remove. {}",
            path.display(),
            SHARES_STORE.remedy.sentence()
        )
    })?;
    Ok(file)
}

fn validate_entries(file: &SharesFile) -> Result<()> {
    let allow = file.allow.iter().map(|entry| entry.pattern.as_str());
    let deny = file.deny.iter().map(|entry| entry.pattern.as_str());
    allow.chain(deny).try_for_each(validate_pattern)?;
    file.overrides
        .iter()
        .try_for_each(|entry| validate_override(&entry.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WORKSPACE_COYOTE_DIR_NAME;
    use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
    use crate::mesh::grants::DEFAULT_GRANT_USES;
    use crate::mesh::hex_lower;
    use crate::mesh::test_support::{TempDir, fake_hash};
    use crate::mesh::work::area::RESERVED_DIRS;
    use crate::source_scan;
    use crate::testing::{EnvVarGuard, debug_snapshot, install_log_collector, warn_snapshot};
    use crate::utils::get_env_name;

    struct Fixture {
        _tmp: TempDir,
        config_dir: PathBuf,
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let config_dir = tmp.path.join("config");
            let root = tmp.path.join("workspace");
            Self::at(tmp, config_dir, root)
        }

        /// The global config dir inside the share root, as a REPL started from `$HOME`
        /// has it.
        fn enclosing(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let root = tmp.path.join("workspace");
            Self::at(tmp, root.join("config"), root)
        }

        fn at(tmp: TempDir, config_dir: PathBuf, root: PathBuf) -> Self {
            fs::create_dir_all(&root).unwrap();
            Self {
                _tmp: tmp,
                config_dir,
                root,
            }
        }

        /// Hard-codes the default directory name so these tests neither read nor depend
        /// on the env override another test may be holding; the override itself is
        /// exercised under `serial` below.
        fn locations(&self) -> ShareLocations {
            ShareLocations::with_dir_names(
                &self.config_dir,
                &self.root,
                vec![WORKSPACE_COYOTE_DIR_NAME.to_string()],
            )
        }

        fn load(&self) -> ShareSet {
            ShareSet::load(self.locations())
        }

        fn write(&self, layer: Layer, text: &str) -> PathBuf {
            let path = match layer {
                Layer::Global => self.locations().global,
                Layer::Workspace => self.locations().workspace,
            };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        /// Creates `relative` under the share root and returns where it resolved to.
        fn file(&self, relative: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, relative).unwrap();
            dunce::canonicalize(path).unwrap()
        }

        /// Creates a symlink at `relative` under the share root pointing at `target` as
        /// written, and returns where the link resolved to.
        #[cfg(unix)]
        fn link(&self, relative: &str, target: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &path).unwrap();
            dunce::canonicalize(path).unwrap()
        }
    }

    fn allow(pattern: &str) -> Mutation {
        Mutation::Allow {
            pattern: pattern.to_string(),
            peer: None,
        }
    }

    fn deny(pattern: &str) -> Mutation {
        Mutation::Deny {
            pattern: pattern.to_string(),
        }
    }

    fn lift(path: &str) -> Mutation {
        Mutation::Override {
            path: path.to_string(),
        }
    }

    fn patterns(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.pattern.as_str()).collect()
    }

    fn wire(relative: &str) -> WirePath {
        WirePath::parse(relative).unwrap()
    }

    fn rules_for_anyone(set: &ShareSet) -> ShareRules {
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        set.rules(&peer, false).unwrap()
    }

    /// Whether `relative`, created as a plain file under the share root, is served to a
    /// peer nothing is scoped to.
    fn served(set: &ShareSet, fx: &Fixture, relative: &str) -> bool {
        rules_for_anyone(set).permits(&wire(relative), &fx.file(relative))
    }

    /// The destination every grant in these tests is for.
    fn anyone() -> (String, String) {
        (fake_hash(0x1a), fake_hash(0x2b))
    }

    fn fetch(set: &ShareSet, wire_text: &str) -> Served {
        fetch_with(set, wire_text, false, None)
    }

    fn fetch_with(
        set: &ShareSet,
        wire_text: &str,
        case_insensitive: bool,
        grants: Option<(&GrantStore, SystemTime)>,
    ) -> Served {
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        set.is_served(
            &peer,
            wire_text,
            case_insensitive,
            MAX_FETCH_FILE_BYTES,
            grants,
        )
    }

    fn is_not_shared(verdict: &Served) -> bool {
        matches!(verdict, Served::NotShared)
    }

    fn listing(set: &ShareSet, prefix: Option<&str>, walk_bound: usize) -> Listing {
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        set.list(&peer, prefix, None, false, walk_bound)
    }

    fn listed_paths(listing: &Listing) -> Vec<&str> {
        listing
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect()
    }

    fn candidate(path: &str) -> Candidate {
        Candidate {
            path: path.to_string(),
            canonical: PathBuf::new(),
            verdict: Verdict::Shared,
        }
    }

    fn grant_store(fx: &Fixture) -> GrantStore {
        GrantStore::new(&fx._tmp.path.join("cache"), "inst")
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000)
    }

    #[cfg(unix)]
    fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success(), "{made}");
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn locations_put_the_global_file_under_mesh_and_the_workspace_file_in_its_config_dir() {
        let locations = ShareLocations::with_dir_names(
            Path::new("cfg"),
            Path::new("ws"),
            vec![WORKSPACE_COYOTE_DIR_NAME.to_string()],
        );

        assert_eq!(locations.global, Path::new("cfg/mesh/shares.yaml"));
        assert_eq!(
            locations.workspace,
            Path::new("ws/.coyote/mesh-shares.yaml")
        );
    }

    #[test]
    fn load_of_missing_files_is_empty_and_creates_nothing() {
        let fx = Fixture::new("shares-missing");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        let set = fx.load();

        assert!(set.effective(&peer).is_empty());
        assert!(set.poisoned.is_none());
        assert!(!set.workspace_exists);
        assert!(!served(&set, &fx, "README.md"));
        assert!(!fx.config_dir.exists());
        assert!(!fx.locations().workspace.parent().unwrap().exists());
    }

    #[test]
    fn a_corrupt_file_poisons_the_whole_set_and_is_warned_about_once() {
        install_log_collector();
        let fx = Fixture::new("shares-corrupt");
        let corrupt = fx.write(Layer::Global, "version: 1\nallow: [\n");
        fx.write(Layer::Workspace, "version: 1\nallow:\n- pattern: '**'\n");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        let mut set = fx.load();

        assert!(set.effective(&peer).is_empty());
        fx.file("README.md");
        assert!(is_not_shared(&fetch(&set, "README.md")));
        let err = set
            .apply(allow("docs/**"), WriteScope::Auto)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&corrupt.display().to_string()), "{err}");
        assert!(err.contains("Nothing was written"), "{err}");
        assert_eq!(
            fs::read_to_string(&corrupt).unwrap(),
            "version: 1\nallow: [\n"
        );
        let warned: Vec<String> = warn_snapshot()
            .into_iter()
            .filter(|line| line.contains(&corrupt.display().to_string()))
            .collect();
        assert_eq!(warned.len(), 1, "{warned:#?}");
        assert!(
            warned[0].contains("Nothing is shared until then"),
            "{warned:#?}"
        );
        assert!(warned[0].contains("move the file aside"), "{warned:#?}");
    }

    #[test]
    fn a_newer_file_version_is_refused_asking_for_an_upgrade() {
        let fx = Fixture::new("shares-newer");
        let newer = SHARES_FILE_VERSION + 1;
        let path = fx.write(
            Layer::Workspace,
            &format!("version: {newer}\nallow: []\nfuture_section: {{}}\n"),
        );

        let set = fx.load();

        let refusal = set.poisoned.clone().unwrap();
        assert!(refusal.contains(&path.display().to_string()), "{refusal}");
        assert!(refusal.contains(&format!("version {newer}")), "{refusal}");
        assert!(refusal.contains("upgrade Coyote"), "{refusal}");
        assert!(refusal.contains("move the file aside"), "{refusal}");
        assert!(refusal.contains("shares nothing"), "{refusal}");
        assert!(set.workspace_exists);
    }

    #[test]
    fn a_pre_baseline_file_version_is_refused_as_having_no_migration() {
        let fx = Fixture::new("shares-older");
        fx.write(Layer::Global, "version: 0\nallow: []\n");

        let refusal = fx.load().poisoned.unwrap();

        assert!(refusal.contains("version 0"), "{refusal}");
        assert!(refusal.contains("no migration"), "{refusal}");
        assert!(!refusal.contains("upgrade Coyote"), "{refusal}");
    }

    #[test]
    fn a_file_without_a_version_is_refused_as_an_unknown_shape() {
        let fx = Fixture::new("shares-unversioned");
        let path = fx.write(Layer::Global, "allow:\n- pattern: '**'\n");

        let set = fx.load();

        let refusal = set.poisoned.clone().unwrap();
        assert!(refusal.contains(&path.display().to_string()), "{refusal}");
        assert!(refusal.contains("no readable `version` field"), "{refusal}");
        fx.file("README.md");
        assert!(is_not_shared(&fetch(&set, "README.md")));
    }

    #[test]
    fn an_unknown_field_is_refused_rather_than_partially_loaded() {
        let fx = Fixture::new("shares-unknown-field");
        fx.write(
            Layer::Global,
            "version: 1\nallow:\n- pattern: docs/**\n  peers: everyone\n",
        );

        let set = fx.load();

        let refusal = set.poisoned.clone().unwrap();
        assert!(
            refusal.contains("could not be parsed as version 1"),
            "{refusal}"
        );
        fx.file("docs/a.md");
        assert!(is_not_shared(&fetch(&set, "docs/a.md")));
    }

    /// The refusal a share list holding `bytes` poisons the set with, then the warning
    /// the load gives for it, `{path}` standing for the file's path; the file is left as
    /// it was.
    fn load_refusal(tag: &str, bytes: &[u8]) -> (String, String) {
        let fx = Fixture::new(tag);
        let path = fx.locations().global;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        let (set, warning) = ShareSet::load_quietly(fx.locations());
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "the file is left as it was"
        );
        let path_text = path.display().to_string();
        let refusal = set.poisoned.unwrap().replace(&path_text, "{path}");
        let warning = warning.unwrap().replace(&path_text, "{path}");
        (refusal, warning)
    }

    #[test]
    fn each_share_list_refusal_reads_in_full() {
        const REMEDY: &str = "Fix the file or move the file aside to start fresh; it is the share list, and a fresh one shares nothing.";
        let unversioned = format!(
            "Mesh share list '{{path}}' has no readable `version` field, so its shape is unknown; this Coyote writes version 1. {REMEDY}"
        );
        let not_parsed =
            format!("Mesh share list '{{path}}' could not be parsed as version 1. {REMEDY}");
        let bad_entry =
            format!("Mesh share list '{{path}}' has an entry to fix or remove. {REMEDY}");
        let older = format!(
            "Mesh share list '{{path}}' is version 0 but this Coyote writes version 1. It predates this layout and no migration exists for versions before 1. {REMEDY}"
        );
        let newer = format!(
            "Mesh share list '{{path}}' is version 2 but this Coyote writes version 1. A newer Coyote wrote it: upgrade Coyote to read it. {REMEDY}"
        );
        for (tag, bytes, outer, cause) in [
            (
                "shares-full-empty",
                "",
                &unversioned,
                Some("missing field `version`"),
            ),
            (
                "shares-full-unversioned",
                "allow: []\n",
                &unversioned,
                Some("missing field `version`"),
            ),
            (
                "shares-full-garbage",
                "version: [\n",
                &unversioned,
                Some("version: invalid type: sequence, expected u64 at line 1 column 10"),
            ),
            ("shares-full-older", "version: 0\nallow: []\n", &older, None),
            (
                "shares-full-newer",
                "version: 2\nallow: []\nfuture_section: {}\n",
                &newer,
                None,
            ),
            (
                "shares-full-malformed",
                "version: 1\nallow: [\n",
                &unversioned,
                Some(
                    "did not find expected node content at line 3 column 1, while parsing a flow node",
                ),
            ),
            (
                "shares-full-wrong-type",
                "version: 1\nallow: 7\n",
                &not_parsed,
                Some("allow: invalid type: integer `7`, expected a sequence at line 2 column 8"),
            ),
            (
                "shares-full-unknown-field",
                "version: 1\nallow:\n- pattern: docs/**\n  peers: everyone\n",
                &not_parsed,
                Some(
                    "allow[0]: unknown field `peers`, expected `pattern` or `peer` at line 4 column 3",
                ),
            ),
            (
                "shares-full-bad-pattern",
                "version: 1\nallow:\n- pattern: ../x\n",
                &bad_entry,
                Some(
                    "Share pattern `../x` has an empty, `.` or `..` segment; name the path from the workspace root down, like `docs/**`.",
                ),
            ),
            (
                "shares-full-bad-override",
                "version: 1\noverride:\n- path: '*.env'\n",
                &bad_entry,
                Some(
                    "An override lifts the built-in deny for one exact file; `*.env` is a pattern. Name the file.",
                ),
            ),
        ] {
            let refusal = match cause {
                Some(cause) => format!("{outer}: {cause}"),
                None => outer.clone(),
            };
            assert_eq!(
                load_refusal(tag, bytes.as_bytes()),
                (refusal, format!("{outer} Nothing is shared until then.")),
                "{tag}"
            );
        }
        assert_eq!(
            load_refusal("shares-full-not-utf8", b"version: 1\n# \xff\n"),
            (
                "Failed to read mesh share list '{path}': stream did not contain valid UTF-8"
                    .to_string(),
                "Failed to read mesh share list '{path}' Nothing is shared until then.".to_string()
            )
        );
    }

    #[test]
    fn a_share_list_that_cannot_be_read_names_the_error() {
        let fx = Fixture::new("shares-full-unreadable");
        let path = fx.locations().global;
        fs::create_dir_all(&path).unwrap();
        let cause = fs::read(&path).unwrap_err();

        let (set, warning) = ShareSet::load_quietly(fx.locations());

        let read = format!("Failed to read mesh share list '{}'", path.display());
        assert_eq!(set.poisoned.unwrap(), format!("{read}: {cause}"));
        assert_eq!(
            warning.unwrap(),
            format!("{read} Nothing is shared until then.")
        );
        assert!(path.is_dir(), "the path is left as it was");
    }

    #[test]
    fn write_target_prefers_an_existing_workspace_file_unless_a_layer_is_named() {
        let table = [
            (false, WriteScope::Auto, Layer::Global),
            (true, WriteScope::Auto, Layer::Workspace),
            (false, WriteScope::Global, Layer::Global),
            (true, WriteScope::Global, Layer::Global),
            (false, WriteScope::Workspace, Layer::Workspace),
            (true, WriteScope::Workspace, Layer::Workspace),
        ];
        for (workspace_exists, scope, expected) in table {
            assert_eq!(
                write_target(workspace_exists, scope),
                expected,
                "workspace_exists={workspace_exists} scope={scope:?}"
            );
        }
    }

    #[test]
    fn apply_writes_the_file_write_target_names_and_leaves_the_other_alone() {
        let fx = Fixture::new("shares-apply-auto-global");
        let locations = fx.locations();
        let written = fx
            .load()
            .apply(allow("docs/**"), WriteScope::Auto)
            .unwrap()
            .path;
        assert_eq!(written, locations.global);
        assert!(locations.global.exists());
        assert!(!locations.workspace.exists());
        let mut siblings: Vec<String> = fs::read_dir(locations.global.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        siblings.sort();
        assert_eq!(
            siblings,
            ["shares.yaml", "shares.yaml.lock"],
            "the atomic write leaves no temp file behind"
        );

        let fx = Fixture::new("shares-apply-auto-workspace");
        let locations = fx.locations();
        fx.write(Layer::Workspace, "version: 1\n");
        let written = fx
            .load()
            .apply(allow("docs/**"), WriteScope::Auto)
            .unwrap()
            .path;
        assert_eq!(written, locations.workspace);
        assert!(!locations.global.exists());

        let fx = Fixture::new("shares-apply-forced-global");
        let locations = fx.locations();
        fx.write(Layer::Workspace, "version: 1\n");
        let written = fx
            .load()
            .apply(allow("docs/**"), WriteScope::Global)
            .unwrap()
            .path;
        assert_eq!(written, locations.global);
        assert_eq!(
            fs::read_to_string(&locations.workspace).unwrap(),
            "version: 1\n"
        );

        let fx = Fixture::new("shares-apply-forced-workspace");
        let locations = fx.locations();
        let mut set = fx.load();
        let written = set
            .apply(allow("docs/**"), WriteScope::Workspace)
            .unwrap()
            .path;
        assert_eq!(written, locations.workspace);
        assert!(!locations.global.exists());
        assert!(set.workspace_exists);
        assert_eq!(set.write_target(WriteScope::Auto), Layer::Workspace);
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_workspace_share_write_creates_a_missing_workspace_config_dir_under_the_umask() {
        let _umask = crate::testing::UmaskGuard::zero();
        let fx = Fixture::new("shares-workspace-dir-mode");
        let workspace = fx.locations().workspace;
        let dir = workspace.parent().unwrap().to_path_buf();
        assert!(!dir.exists());

        fx.load()
            .apply(allow("docs/**"), WriteScope::Workspace)
            .unwrap();

        assert_eq!(mode(&dir), 0o777);
        assert_eq!(mode(&workspace), 0o600);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_global_share_write_creates_a_missing_mesh_dir_owner_only_and_the_list_0600() {
        let _umask = crate::testing::UmaskGuard::zero();
        let fx = Fixture::new("shares-global-dir-mode");
        let global = fx.locations().global;
        let dir = global.parent().unwrap().to_path_buf();
        assert!(!dir.exists());

        fx.load()
            .apply(allow("docs/**"), WriteScope::Global)
            .unwrap();

        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&global), 0o600);
    }

    /// Two sets loaded from one directory each apply an edit without reloading: both
    /// edits are on disk, since each write re-reads the file under the lock, and each
    /// set's memory follows what it wrote.
    #[test]
    fn apply_keeps_the_edit_another_set_wrote_in_between() {
        let fx = Fixture::new("shares-apply-two-sets");
        let mut first = fx.load();
        let mut second = fx.load();

        assert!(
            first
                .apply(allow("docs/**"), WriteScope::Auto)
                .unwrap()
                .changed
        );
        assert!(
            second
                .apply(allow("src/**"), WriteScope::Auto)
                .unwrap()
                .changed
        );

        let on_disk: Vec<String> = fx
            .load()
            .entries()
            .into_iter()
            .map(|entry| match entry.kind {
                RawKind::Allow { pattern, .. } => pattern,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(on_disk, ["docs/**", "src/**"]);
        assert_eq!(
            second.entries().len(),
            2,
            "memory follows the file as written"
        );
        assert_eq!(
            first.entries().len(),
            1,
            "a set that did not write is not reloaded"
        );
        assert!(
            !fx.locations().workspace.exists(),
            "the lock lives beside the global file, never in the workspace"
        );
        assert!(
            fx.locations().global.with_added_extension("lock").exists(),
            "the lock is beside the global file"
        );
    }

    #[test]
    fn apply_leaves_a_file_refused_when_read_again_alone() {
        let fx = Fixture::new("shares-apply-refused-under-lock");
        let mut set = fx.load();
        let path = fx.write(Layer::Global, "version: 1\nallow: [\n");

        let err = set
            .apply(allow("docs/**"), WriteScope::Auto)
            .unwrap_err()
            .to_string();

        assert!(err.ends_with("Nothing was written."), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "version: 1\nallow: [\n");
        assert!(set.entries().is_empty());
    }

    #[test]
    fn a_written_file_round_trips_with_its_version_and_every_section() {
        let fx = Fixture::new("shares-roundtrip");
        let peer = fake_hash(0x1a);
        let mut set = fx.load();
        set.apply(
            Mutation::Allow {
                pattern: "docs/**".into(),
                peer: Some(peer.to_ascii_uppercase()),
            },
            WriteScope::Auto,
        )
        .unwrap();
        set.apply(deny("docs/private/**"), WriteScope::Auto)
            .unwrap();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();

        let text = fs::read_to_string(&fx.locations().global).unwrap();

        assert!(text.starts_with("version: 1\n"), "{text}");
        assert!(text.contains(&format!("  peer: {peer}\n")), "{text}");
        assert!(text.contains("override:\n- path: .env.example\n"), "{text}");
        let reloaded = fx.load();
        assert_eq!(reloaded.global, set.global);
        assert!(reloaded.poisoned.is_none());
    }

    #[test]
    fn deny_wins_across_layers_and_an_override_lifts_only_the_builtin_deny() {
        let fx = Fixture::new("shares-precedence-global-allow");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("docs/**"), WriteScope::Workspace).unwrap();
        assert!(!served(&set, &fx, "docs/a.md"));
        assert!(served(&set, &fx, "src/a.rs"));

        let fx = Fixture::new("shares-precedence-workspace-allow");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Workspace).unwrap();
        set.apply(deny("docs/**"), WriteScope::Global).unwrap();
        assert!(!served(&set, &fx, "docs/a.md"));
        assert!(served(&set, &fx, "src/a.rs"));

        let fx = Fixture::new("shares-precedence-override");
        let mut set = fx.load();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();
        assert!(
            !served(&set, &fx, ".env.example"),
            "an override alone grants nothing"
        );
        set.apply(allow("**"), WriteScope::Auto).unwrap();
        assert!(served(&set, &fx, ".env.example"));
        assert!(!served(&set, &fx, ".env"), "the override is for one file");
        set.apply(deny(".env.*"), WriteScope::Auto).unwrap();
        assert!(
            !served(&set, &fx, ".env.example"),
            "an override never lifts a user deny"
        );
    }

    /// The workspace file travels with a cloned repository, so an override there must
    /// not be what lifts the deny on a secret.
    #[test]
    fn a_workspace_override_is_inert_and_only_a_global_one_lifts_the_builtin_deny() {
        let fx = Fixture::new("shares-override-workspace-inert");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(lift(".env.example"), WriteScope::Workspace)
            .unwrap();
        assert!(
            !served(&set, &fx, ".env.example"),
            "a workspace override lifts nothing"
        );

        set.apply(lift(".env.example"), WriteScope::Global).unwrap();
        assert!(
            served(&set, &fx, ".env.example"),
            "the same override in the global file lifts the built-in deny"
        );
        assert!(!served(&set, &fx, ".env"), "the override is for one file");
    }

    #[test]
    fn inert_overrides_lists_the_workspace_entries_and_nothing_while_poisoned() {
        let fx = Fixture::new("shares-inert-overrides");
        let mut set = fx.load();
        assert!(set.inert_overrides().is_empty());
        set.apply(lift(".env.example"), WriteScope::Global).unwrap();
        assert!(set.inert_overrides().is_empty(), "global overrides apply");
        set.apply(lift("id_rsa.pub"), WriteScope::Workspace)
            .unwrap();
        assert_eq!(
            set.inert_overrides(),
            [OverrideEntry {
                path: "id_rsa.pub".to_string(),
            }]
        );

        fx.write(Layer::Workspace, "version: 1\nallow: [\n");
        assert!(fx.load().inert_overrides().is_empty());
    }

    #[test]
    fn an_override_on_a_pattern_is_refused_at_write_time() {
        let fx = Fixture::new("shares-override-glob");
        let mut set = fx.load();

        for pattern in ["*.pem", "keys/?.key", "[a].env", "{a,b}.pem"] {
            let err = set
                .apply(lift(pattern), WriteScope::Auto)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("one exact file") && err.contains("is a pattern"),
                "{err}"
            );
        }
        let err = format!(
            "{:#}",
            set.apply(lift("/etc/.env"), WriteScope::Auto).unwrap_err()
        );
        assert!(err.contains("leading_slash"), "{err}");
        assert!(!fx.locations().global.exists());
    }

    #[test]
    fn an_absolute_or_malformed_pattern_is_refused_with_a_teaching_error() {
        let fx = Fixture::new("shares-absolute-pattern");
        let mut set = fx.load();

        for pattern in ["/docs/**", "C:/docs/**"] {
            let err = set
                .apply(allow(pattern), WriteScope::Auto)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("relative to the workspace root"),
                "{pattern}: {err}"
            );
            assert!(err.contains("docs/**"), "{pattern}: {err}");
        }
        let err = set
            .apply(deny("docs\\**"), WriteScope::Auto)
            .unwrap_err()
            .to_string();
        assert!(err.contains("use `/`"), "{err}");
        for pattern in ["../secrets/**", "docs//**", "./docs", "docs/", ""] {
            let err = set
                .apply(allow(pattern), WriteScope::Auto)
                .unwrap_err()
                .to_string();
            assert!(err.contains("segment"), "{pattern}: {err}");
        }
        let err = set
            .apply(allow("docs/[a-"), WriteScope::Auto)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid glob"), "{err}");
        assert!(!fx.locations().global.exists());
    }

    #[test]
    fn double_star_never_enters_a_git_directory_nor_reaches_a_secret_at_any_depth() {
        let fx = Fixture::new("shares-builtin");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();

        for denied in [
            ".git/config",
            ".git/objects/ab/cdef",
            "vendor/lib/.git/HEAD",
            ".env",
            "deploy/.env",
            ".env.local",
            "deploy/.env.production",
            "server.pem",
            "certs/server.pem",
            "tls.key",
            "certs/tls.key",
            "id_rsa",
            ".ssh/id_ed25519",
        ] {
            assert!(!served(&set, &fx, denied), "{denied} must not be served");
        }
        for allowed in [
            "README.md",
            "src/git/config.rs",
            "docs/environment.md",
            "notes/pem-formats.md",
            "keys.md",
            "src/ids/id.rs",
        ] {
            assert!(served(&set, &fx, allowed), "{allowed} must be served");
        }

        let fx = Fixture::new("shares-builtin-git-file");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();
        for denied in [".git", "vendor/lib/.git"] {
            assert!(
                !served(&set, &fx, denied),
                "{denied} as a worktree or submodule file must not be served"
            );
        }
    }

    /// A file under any `.git` directory is never served, even when a global exact-file
    /// `override` names it: `.git/` sits with the never-lifted protected set,
    /// not the override-liftable built-in names. The human's view marks it `Protected`.
    #[test]
    fn an_override_never_lifts_a_file_under_any_git_directory() {
        let fx = Fixture::new("shares-probe-override-nested-git");
        let mut set = fx.load();
        fx.file("vendor/dep/.git/HEAD");
        fx.file("vendor/dep/.git/config");
        fx.file(".git/HEAD");
        fx.file("vendor/dep/src/lib.rs");
        for exact in ["vendor/dep/.git/HEAD", ".git/HEAD"] {
            set.apply(allow(exact), WriteScope::Global).unwrap();
            set.apply(lift(exact), WriteScope::Global).unwrap();
        }
        set.apply(allow("vendor/dep/src/**"), WriteScope::Global)
            .unwrap();

        assert!(served(&set, &fx, "vendor/dep/src/lib.rs"), "control");
        let leaked: Vec<&str> = [
            "vendor/dep/.git/HEAD",
            ".git/HEAD",
            "vendor/dep/.git/config",
        ]
        .into_iter()
        .filter(|under_git| served(&set, &fx, under_git))
        .collect();
        assert!(
            leaked.is_empty(),
            "served despite sitting under a `.git` directory, override or not: {leaked:?}"
        );
        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);
        assert_eq!(
            listed_paths(&listing),
            ["vendor/dep/src/lib.rs"],
            "nothing under a `.git` directory is listed"
        );
        let resolved = set.resolve(
            &PeerRef::unscoped(),
            false,
            DEFAULT_LIST_WALK_BOUND,
            LIST_PAGE_SIZE,
        );
        assert_eq!(
            resolved.entries,
            [
                ResolvedEntry {
                    path: ".git/HEAD".into(),
                    verdict: Verdict::Protected,
                },
                ResolvedEntry {
                    path: "vendor/dep/.git/HEAD".into(),
                    verdict: Verdict::Protected,
                },
                ResolvedEntry {
                    path: "vendor/dep/src/lib.rs".into(),
                    verdict: Verdict::Shared,
                },
            ],
            "the exact-allowed `.git` files show as protected, never as lifted"
        );
    }

    #[test]
    fn a_single_star_does_not_cross_a_separator_but_double_star_does() {
        let fx = Fixture::new("shares-star");
        let mut set = fx.load();
        set.apply(allow("docs/*.md"), WriteScope::Auto).unwrap();
        assert!(served(&set, &fx, "docs/a.md"));
        assert!(!served(&set, &fx, "docs/sub/a.md"));
        assert!(!served(&set, &fx, "a.md"));

        set.apply(allow("src/**"), WriteScope::Auto).unwrap();
        assert!(served(&set, &fx, "src/a.rs"));
        assert!(served(&set, &fx, "src/deep/er/a.rs"));
        assert!(!served(&set, &fx, "srcs/a.rs"));
    }

    #[test]
    fn a_peer_scoped_allow_matches_the_identity_or_the_destination_and_nobody_else() {
        let fx = Fixture::new("shares-peer");
        let (identity, destination, other) = (fake_hash(0x1a), fake_hash(0x2b), fake_hash(0x3c));
        let mut set = fx.load();
        set.apply(
            Mutation::Allow {
                pattern: "by-identity/**".into(),
                peer: Some(identity.clone()),
            },
            WriteScope::Auto,
        )
        .unwrap();
        set.apply(
            Mutation::Allow {
                pattern: "by-destination/**".into(),
                peer: Some(destination.clone()),
            },
            WriteScope::Auto,
        )
        .unwrap();
        set.apply(allow("public/**"), WriteScope::Auto).unwrap();

        let both = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        assert_eq!(
            patterns(&set.effective(&both)),
            ["by-identity/**", "by-destination/**", "public/**"]
        );
        let same_instance_other_identity = PeerRef {
            identity: &other,
            destination: &destination,
        };
        assert_eq!(
            patterns(&set.effective(&same_instance_other_identity)),
            ["by-destination/**", "public/**"]
        );
        let stranger = PeerRef {
            identity: &other,
            destination: &other,
        };
        assert_eq!(patterns(&set.effective(&stranger)), ["public/**"]);
        let rules = set.rules(&stranger, false).unwrap();
        assert!(!rules.permits(&wire("by-identity/a.md"), &fx.file("by-identity/a.md")));
        assert!(rules.permits(&wire("public/a.md"), &fx.file("public/a.md")));
    }

    #[test]
    fn a_peer_that_is_not_a_canonical_hash_is_refused_at_write_and_ignored_on_disk() {
        let fx = Fixture::new("shares-peer-noncanonical");
        let identity = fake_hash(0x1a);
        let mut set = fx.load();
        let err = set
            .apply(
                Mutation::Allow {
                    pattern: "docs/**".into(),
                    peer: Some("bob".into()),
                },
                WriteScope::Auto,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a user ID or session address"), "{err}");

        fx.write(
            Layer::Global,
            &format!(
                "version: 1\nallow:\n- pattern: upper/**\n  peer: {}\n- pattern: named/**\n  peer: bob\n- pattern: open/**\n",
                identity.to_ascii_uppercase()
            ),
        );
        let set = fx.load();
        let peer = PeerRef {
            identity: &identity,
            destination: &identity,
        };
        assert!(set.poisoned.is_none());
        assert_eq!(patterns(&set.effective(&peer)), ["open/**"]);
    }

    #[test]
    fn effective_carries_the_layer_each_allow_came_from() {
        let fx = Fixture::new("shares-layers");
        let mut set = fx.load();
        set.apply(allow("global/**"), WriteScope::Global).unwrap();
        set.apply(allow("workspace/**"), WriteScope::Workspace)
            .unwrap();
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));

        let entries = set.effective(&PeerRef {
            identity: &identity,
            destination: &destination,
        });

        assert_eq!(
            entries,
            [
                Entry {
                    pattern: "global/**".into(),
                    peer: None,
                    layer: Layer::Global,
                },
                Entry {
                    pattern: "workspace/**".into(),
                    peer: None,
                    layer: Layer::Workspace,
                },
            ]
        );
    }

    #[test]
    fn repeating_a_mutation_is_a_no_op_that_writes_nothing() {
        let fx = Fixture::new("shares-idempotent");
        let mut set = fx.load();
        let path = set.apply(allow("docs/**"), WriteScope::Auto).unwrap().path;
        set.apply(deny("docs/private/**"), WriteScope::Auto)
            .unwrap();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{before}# untouched\n")).unwrap();

        set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        set.apply(deny("docs/private/**"), WriteScope::Auto)
            .unwrap();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{before}# untouched\n")
        );
        assert_eq!(set.global.allow.len(), 1);
        assert_eq!(set.global.deny.len(), 1);
        assert_eq!(set.global.overrides.len(), 1);
    }

    #[test]
    fn unshare_removes_every_allow_with_that_pattern_and_refuses_an_unknown_one() {
        let fx = Fixture::new("shares-unshare");
        let peer = fake_hash(0x1a);
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        set.apply(
            Mutation::Allow {
                pattern: "docs/**".into(),
                peer: Some(peer.clone()),
            },
            WriteScope::Auto,
        )
        .unwrap();
        set.apply(allow("src/**"), WriteScope::Auto).unwrap();

        let path = set
            .apply(
                Mutation::Unshare {
                    pattern: "docs/**".into(),
                },
                WriteScope::Auto,
            )
            .unwrap()
            .path;

        assert_eq!(
            set.global.allow,
            [AllowEntry {
                pattern: "src/**".into(),
                peer: None,
            }]
        );
        assert_eq!(fx.load().global, set.global);
        let err = set
            .apply(
                Mutation::Unshare {
                    pattern: "docs/**".into(),
                },
                WriteScope::Auto,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("docs/**"), "{err}");
    }

    #[test]
    fn unshare_removes_a_deny_and_an_override_with_that_text_too() {
        let fx = Fixture::new("shares-unshare-any-kind");
        let mut set = fx.load();
        set.apply(deny("src/vault/*"), WriteScope::Auto).unwrap();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();
        set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        let unshare = |pattern: &str| Mutation::Unshare {
            pattern: pattern.into(),
        };

        assert!(
            set.apply(unshare("src/vault/*"), WriteScope::Auto)
                .unwrap()
                .changed
        );
        assert!(
            set.apply(unshare(".env.example"), WriteScope::Auto)
                .unwrap()
                .changed
        );

        assert!(set.global.deny.is_empty());
        assert!(set.global.overrides.is_empty());
        assert_eq!(set.global.allow.len(), 1, "the allow is untouched");
        assert_eq!(fx.load().global, set.global);
        let err = set
            .apply(unshare("src/vault/*"), WriteScope::Auto)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("No share entry in '"), "{err}");
        assert!(
            err.ends_with("has the pattern `src/vault/*`; nothing was changed."),
            "{err}"
        );
    }

    #[test]
    fn apply_says_whether_the_file_changed() {
        let fx = Fixture::new("shares-applied");
        let mut set = fx.load();

        let first = set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        let again = set.apply(allow("docs/**"), WriteScope::Auto).unwrap();

        assert_eq!(first.path, fx.locations().global);
        assert!(first.changed);
        assert_eq!(again.path, first.path);
        assert!(!again.changed);
    }

    #[test]
    fn entries_lists_every_entry_of_both_files_global_first_and_nothing_while_poisoned() {
        let fx = Fixture::new("shares-entries");
        let peer = fake_hash(0x1a);
        let mut set = fx.load();
        set.apply(lift(".env.example"), WriteScope::Global).unwrap();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        set.apply(deny("docs/private/**"), WriteScope::Global)
            .unwrap();
        set.apply(
            Mutation::Allow {
                pattern: "src/**".into(),
                peer: Some(peer.clone()),
            },
            WriteScope::Workspace,
        )
        .unwrap();

        assert_eq!(
            set.entries(),
            [
                RawEntry {
                    layer: Layer::Global,
                    kind: RawKind::Allow {
                        pattern: "docs/**".into(),
                        peer: None,
                    },
                },
                RawEntry {
                    layer: Layer::Global,
                    kind: RawKind::Deny {
                        pattern: "docs/private/**".into(),
                    },
                },
                RawEntry {
                    layer: Layer::Global,
                    kind: RawKind::Override {
                        path: ".env.example".into(),
                    },
                },
                RawEntry {
                    layer: Layer::Workspace,
                    kind: RawKind::Allow {
                        pattern: "src/**".into(),
                        peer: Some(peer),
                    },
                },
            ]
        );
        fx.write(Layer::Global, "version: 1\nallow: [\n");
        assert!(fx.load().entries().is_empty());
    }

    #[test]
    fn the_read_accessors_say_where_the_files_are_and_what_the_load_found() {
        let fx = Fixture::new("shares-accessors");
        let set = fx.load();
        assert_eq!(*set.locations(), fx.locations());
        assert!(!set.workspace_exists());
        assert_eq!(set.refusal(), None);

        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Workspace).unwrap();
        assert!(set.workspace_exists(), "a write creates the workspace file");

        let corrupt = fx.write(Layer::Workspace, "version: 1\nallow: [\n");
        let set = fx.load();
        assert!(set.workspace_exists());
        let refusal = set.refusal().unwrap();
        assert!(
            refusal.contains(&corrupt.display().to_string()),
            "{refusal}"
        );
    }

    #[test]
    fn is_canonical_peer_accepts_lowercase_32_hex_alone() {
        assert!(is_canonical_peer(&fake_hash(0xab)));
        assert!(!is_canonical_peer(&fake_hash(0xab).to_uppercase()));
        assert!(!is_canonical_peer(&fake_hash(0xab)[..31]));
        assert!(!is_canonical_peer("alice"));
        assert!(!is_canonical_peer(""));
    }

    #[test]
    fn an_unscoped_peer_sees_only_the_peer_less_allow_entries() {
        let fx = Fixture::new("shares-unscoped");
        let mut set = fx.load();
        set.apply(
            Mutation::Allow {
                pattern: "private/**".into(),
                peer: Some(fake_hash(0x1a)),
            },
            WriteScope::Auto,
        )
        .unwrap();
        set.apply(allow("public/**"), WriteScope::Auto).unwrap();

        assert!(!same_hash(&fake_hash(0x1a), ""));
        assert_eq!(
            patterns(&set.effective(&PeerRef::unscoped())),
            ["public/**"]
        );
    }

    #[test]
    fn verdict_keeps_the_reason_judge_folds_into_denied() {
        let fx = Fixture::new("shares-verdict");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("src/vault/*"), WriteScope::Global).unwrap();
        set.apply(lift(".env.example"), WriteScope::Global).unwrap();
        let table = [
            ("docs/a.md", Verdict::Shared, Judgement::Allowed),
            (".coyote/notes.md", Verdict::Protected, Judgement::Denied),
            ("src/vault/k", Verdict::Denied, Judgement::Denied),
            (".env", Verdict::BuiltinDenied, Judgement::Denied),
            (".env.example", Verdict::Shared, Judgement::Allowed),
        ];
        let files: Vec<PathBuf> = table
            .iter()
            .map(|(relative, ..)| fx.file(relative))
            .collect();
        // Built after the files, so the workspace config dir exists to be protected.
        let rules = rules_for_anyone(&set);

        for ((relative, verdict, judgement), canonical) in table.into_iter().zip(&files) {
            let canonical = canonical.as_path();
            assert_eq!(
                rules.verdict(&wire(relative), canonical),
                verdict,
                "{relative}"
            );
            assert_eq!(
                rules.judge(&wire(relative), canonical),
                judgement,
                "{relative}"
            );
        }
        let outside = fx.file("docs/b.md");
        let narrow = {
            let mut set = fx.load();
            set.apply(
                Mutation::Unshare {
                    pattern: "**".into(),
                },
                WriteScope::Global,
            )
            .unwrap();
            set.apply(allow("docs/a.md"), WriteScope::Global).unwrap();
            rules_for_anyone(&set)
        };
        assert_eq!(
            narrow.verdict(&wire("docs/b.md"), &outside),
            Verdict::NotAllowed
        );
        assert_eq!(
            narrow.judge(&wire("docs/b.md"), &outside),
            Judgement::NotAllowed
        );
    }

    /// `allow **` with a workspace deny on the vault: the human's view names the shared
    /// file and both held-back files with their reasons, while the directories the walk
    /// never enters contribute nothing.
    fn resolve_fixture(tag: &str) -> (Fixture, ShareSet) {
        let fx = Fixture::new(tag);
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("src/vault/*"), WriteScope::Workspace)
            .unwrap();
        for path in ["docs/a.md", ".env", "src/vault/k", ".git/config"] {
            fx.file(path);
        }
        (fx, set)
    }

    #[test]
    fn resolve_marks_a_built_in_denied_and_a_denied_file_under_an_allow_everything_pattern() {
        let (_fx, set) = resolve_fixture("resolve-reasons");

        let resolved = set.resolve(
            &PeerRef::unscoped(),
            false,
            DEFAULT_LIST_WALK_BOUND,
            LIST_PAGE_SIZE,
        );

        assert_eq!(
            resolved.entries,
            [
                ResolvedEntry {
                    path: ".env".into(),
                    verdict: Verdict::BuiltinDenied,
                },
                ResolvedEntry {
                    path: "docs/a.md".into(),
                    verdict: Verdict::Shared,
                },
                ResolvedEntry {
                    path: "src/vault/k".into(),
                    verdict: Verdict::Denied,
                },
            ],
            "nothing under `.git/` or the workspace config dir"
        );
        assert!(!resolved.truncated);
        assert!(!resolved.capped);
    }

    #[test]
    fn resolve_cuts_at_the_cap_and_says_so() {
        let (_fx, set) = resolve_fixture("resolve-cap");

        let resolved = set.resolve(&PeerRef::unscoped(), false, DEFAULT_LIST_WALK_BOUND, 2);

        assert_eq!(
            resolved
                .entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            [".env", "docs/a.md"]
        );
        assert!(resolved.capped);
    }

    #[test]
    fn count_shared_counts_only_the_shared_verdicts_and_caps_on_them_alone() {
        let (fx, set) = resolve_fixture("count-shared");
        fx.file("docs/b.md");

        let count = set.count_shared(&PeerRef::unscoped(), false, DEFAULT_LIST_WALK_BOUND, 2);
        assert_eq!(
            count,
            MatchCount {
                files: 2,
                capped: true,
                truncated: false,
            },
            "`.env` and `src/vault/k` are denied, so the cap of 2 is reached by the two docs"
        );

        let uncapped = set.count_shared(&PeerRef::unscoped(), false, DEFAULT_LIST_WALK_BOUND, 3);
        assert_eq!(
            uncapped,
            MatchCount {
                files: 2,
                capped: false,
                truncated: false,
            }
        );
        assert!(
            set.count_shared(&PeerRef::unscoped(), false, 2, LIST_PAGE_SIZE)
                .truncated
        );
        fx.write(Layer::Global, "version: 1\nallow: [\n");
        assert_eq!(
            fx.load()
                .count_shared(&PeerRef::unscoped(), false, DEFAULT_LIST_WALK_BOUND, 2)
                .files,
            0
        );
    }

    #[test]
    fn resolve_reports_a_walk_cut_short_and_resolves_nothing_while_poisoned() {
        let (fx, set) = resolve_fixture("resolve-bound");

        assert!(
            set.resolve(&PeerRef::unscoped(), false, 2, LIST_PAGE_SIZE)
                .truncated
        );
        fx.write(Layer::Global, "version: 1\nallow: [\n");
        assert_eq!(
            fx.load().resolve(
                &PeerRef::unscoped(),
                false,
                DEFAULT_LIST_WALK_BOUND,
                LIST_PAGE_SIZE
            ),
            Resolved::default()
        );
    }

    #[test]
    fn listing_the_resolve_fixture_serves_only_the_shared_file() {
        let (_fx, set) = resolve_fixture("resolve-vs-list");

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listed_paths(&listing), ["docs/a.md"]);
        assert!(!listing.truncated);
    }

    mod resolve_all_tests {
        use super::*;

        fn resolve_all(set: &ShareSet, walk_bound: usize, cap: usize) -> Resolved {
            set.resolve_all(&PeerRef::unscoped(), false, walk_bound, cap)
        }

        fn paths(resolved: &Resolved) -> Vec<&str> {
            resolved
                .entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect()
        }

        fn entry(path: &str, verdict: Verdict) -> ResolvedEntry {
            ResolvedEntry {
                path: path.into(),
                verdict,
            }
        }

        #[test]
        fn classifies_builtin_protected_and_not_allowed() {
            let fx = Fixture::new("resolve-all-verdicts");
            for path in [".env", ".git/config", "src/main.rs"] {
                fx.file(path);
            }

            let resolved = resolve_all(&fx.load(), DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE);

            assert_eq!(
                resolved.entries,
                [
                    entry(".env", Verdict::BuiltinDenied),
                    entry(".git/config", Verdict::Protected),
                    entry("src/main.rs", Verdict::NotAllowed),
                ]
            );
            assert!(!resolved.truncated);
            assert!(!resolved.capped);
            assert_eq!(resolved.total, 3);
        }

        #[test]
        fn nested_git_objects_collapse_to_one_row() {
            let fx = Fixture::new("resolve-all-collapse");
            for path in [
                ".git/HEAD",
                ".git/objects/ab/cdef",
                ".git/objects/pack/p",
                "vendor/lib/.git/objects/12/3456",
                "vendor/lib/a.rs",
            ] {
                fx.file(path);
            }

            let resolved = resolve_all(&fx.load(), DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE);

            assert_eq!(
                resolved.entries,
                [
                    entry(".git/HEAD", Verdict::Protected),
                    entry(".git/objects/", Verdict::Protected),
                    entry("vendor/lib/.git/objects/", Verdict::Protected),
                    entry("vendor/lib/a.rs", Verdict::NotAllowed),
                ]
            );
        }

        #[test]
        fn list_and_resolve_unchanged_by_all_walk() {
            let (fx, set) = resolve_fixture("resolve-all-served");
            fx.file(".git/objects/ab/cdef");
            let resolve = || {
                set.resolve(
                    &PeerRef::unscoped(),
                    false,
                    DEFAULT_LIST_WALK_BOUND,
                    LIST_PAGE_SIZE,
                )
            };
            let (listed_before, resolved_before) =
                (listing(&set, None, DEFAULT_LIST_WALK_BOUND), resolve());

            let all = resolve_all(&set, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE);

            assert!(paths(&all).contains(&".git/objects/"), "{:?}", paths(&all));
            assert!(paths(&all).contains(&".git/config"), "{:?}", paths(&all));
            let listed = listing(&set, None, DEFAULT_LIST_WALK_BOUND);
            assert_eq!(listed, listed_before);
            assert_eq!(listed_paths(&listed), ["docs/a.md"]);
            let resolved = resolve();
            assert_eq!(resolved, resolved_before);
            assert_eq!(paths(&resolved), [".env", "docs/a.md", "src/vault/k"]);
        }

        #[test]
        fn invalid_wire_dir_name_is_not_collapsed() {
            let fx = Fixture::new("resolve-all-invalid");
            for path in [".git/good/x", ".git/a\u{200B}b/x"] {
                fx.file(path);
            }

            let resolved = resolve_all(&fx.load(), DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE);

            assert_eq!(resolved.entries, [entry(".git/good/", Verdict::Protected)]);
        }

        #[test]
        fn total_counts_before_cap_for_resolve_and_resolve_all() {
            let (_fx, set) = resolve_fixture("resolve-all-total");

            let resolved = set.resolve(&PeerRef::unscoped(), false, DEFAULT_LIST_WALK_BOUND, 1);
            assert_eq!(paths(&resolved), [".env"]);
            assert_eq!(resolved.total, 3);
            assert!(resolved.capped);

            let whole = resolve_all(&set, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE);
            let cut = resolve_all(&set, DEFAULT_LIST_WALK_BOUND, 2);
            assert!(whole.entries.len() > 2, "{:?}", paths(&whole));
            assert_eq!(whole.total, whole.entries.len());
            assert!(!whole.capped);
            assert_eq!(cut.entries, whole.entries[..2]);
            assert_eq!(cut.total, whole.total);
            assert!(cut.capped);
        }

        #[test]
        fn reports_a_walk_cut_short() {
            let (_fx, set) = resolve_fixture("resolve-all-bound");

            assert!(resolve_all(&set, 2, LIST_PAGE_SIZE).truncated);
            assert!(!resolve_all(&set, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE).truncated);
        }
    }

    /// The owner's `--all` view next to what a peer is served,
    /// with all five verdicts in one share root.
    mod resolve_all_usage_tests {
        use super::*;

        #[test]
        fn all_five_verdicts_show_and_the_peer_listing_still_serves_only_the_shared_file() {
            let fx = Fixture::new("resolve-all-five-verdicts");
            let mut set = fx.load();
            set.apply(allow("docs/a.md"), WriteScope::Global).unwrap();
            set.apply(allow("docs/c.md"), WriteScope::Global).unwrap();
            set.apply(deny("docs/c.md"), WriteScope::Workspace).unwrap();
            for path in [".env", ".git/config", "docs/a.md", "docs/b.md", "docs/c.md"] {
                fx.file(path);
            }

            let resolved = set.resolve_all(
                &PeerRef::unscoped(),
                false,
                DEFAULT_LIST_WALK_BOUND,
                ALL_LIST_ROWS,
            );
            let verdict_of = |path: &str| {
                resolved
                    .entries
                    .iter()
                    .find(|entry| entry.path.as_str() == path)
                    .map(|entry| entry.verdict)
            };

            assert_eq!(verdict_of(".env"), Some(Verdict::BuiltinDenied));
            assert_eq!(verdict_of(".git/config"), Some(Verdict::Protected));
            assert_eq!(verdict_of("docs/a.md"), Some(Verdict::Shared));
            assert_eq!(verdict_of("docs/b.md"), Some(Verdict::NotAllowed));
            assert_eq!(verdict_of("docs/c.md"), Some(Verdict::Denied));
            for entry in &resolved.entries {
                if entry
                    .path
                    .as_str()
                    .starts_with(&format!("{WORKSPACE_COYOTE_DIR_NAME}/"))
                {
                    assert_eq!(entry.verdict, Verdict::Protected, "{}", entry.path.as_str());
                }
            }
            assert_eq!(resolved.total, resolved.entries.len());

            let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);
            assert_eq!(listed_paths(&listing), ["docs/a.md"]);
        }
    }

    #[test]
    fn count_matches_counts_the_files_one_pattern_reaches_and_stops_at_the_cap() {
        let fx = Fixture::new("count-matches");
        let set = fx.load();
        for path in [
            "docs/a.md",
            "docs/b.md",
            "docs/deep/c.md",
            "src/x.rs",
            ".env",
        ] {
            fx.file(path);
        }

        let docs = set
            .count_matches("docs/**", false, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE)
            .unwrap();
        let capped = set
            .count_matches("docs/**", false, DEFAULT_LIST_WALK_BOUND, 2)
            .unwrap();
        let everything = set
            .count_matches("**", false, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE)
            .unwrap();

        assert_eq!(
            docs,
            MatchCount {
                files: 3,
                capped: false,
                truncated: false,
            }
        );
        assert_eq!(
            capped,
            MatchCount {
                files: 2,
                capped: true,
                truncated: false,
            }
        );
        assert_eq!(
            everything.files, 5,
            "the count is about the pattern alone, not the deny lists"
        );
        assert!(
            set.count_matches("docs/**", false, 2, LIST_PAGE_SIZE)
                .unwrap()
                .truncated
        );
        let err = set
            .count_matches("/docs/**", false, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE)
            .unwrap_err()
            .to_string();
        assert!(err.contains("relative to the workspace root"), "{err}");
    }

    #[test]
    fn sample_matches_keeps_the_first_paths_in_path_order_and_counts_them_all() {
        let fx = Fixture::new("sample-matches");
        let set = fx.load();
        for path in ["docs/c.md", "docs/a.md", "docs/deep/d.md", "docs/b.md"] {
            fx.file(path);
        }

        let (count, paths) = set
            .sample_matches("docs/**", false, DEFAULT_LIST_WALK_BOUND, LIST_PAGE_SIZE, 2)
            .unwrap();

        assert_eq!(
            count,
            MatchCount {
                files: 4,
                capped: false,
                truncated: false,
            }
        );
        assert_eq!(paths, ["docs/a.md", "docs/b.md"]);
    }

    #[test]
    fn sample_matches_with_no_sample_counts_as_count_matches_does() {
        let fx = Fixture::new("sample-matches-none");
        let set = fx.load();
        for path in ["docs/a.md", "docs/b.md", "docs/deep/c.md", "src/x.rs"] {
            fx.file(path);
        }

        for (pattern, cap) in [("docs/**", LIST_PAGE_SIZE), ("docs/**", 2), ("**", 3)] {
            let (count, paths) = set
                .sample_matches(pattern, false, DEFAULT_LIST_WALK_BOUND, cap, 0)
                .unwrap();
            assert!(paths.is_empty(), "{pattern}");
            assert_eq!(
                count,
                set.count_matches(pattern, false, DEFAULT_LIST_WALK_BOUND, cap)
                    .unwrap(),
                "{pattern} capped at {cap}"
            );
        }
    }

    #[test]
    fn is_broad_pattern_is_true_only_when_the_first_segment_is_a_double_star() {
        for (pattern, broad) in [
            ("**", true),
            ("**/*.md", true),
            ("**/x", true),
            ("docs/**", false),
            ("*", false),
            ("*.md", false),
            ("docs/**/x.md", false),
        ] {
            assert_eq!(is_broad_pattern(pattern), broad, "{pattern}");
        }
    }

    #[test]
    fn protected_head_names_git_and_the_workspace_config_dir_at_any_literal_segment() {
        let fx = Fixture::new("protected-head");
        let set = fx.load();
        let dir = WORKSPACE_COYOTE_DIR_NAME;

        assert_eq!(set.protected_head(".git"), Some(".git".into()));
        assert_eq!(set.protected_head(".git/**"), Some(".git".into()));
        assert_eq!(set.protected_head(dir), Some(dir.into()));
        assert_eq!(
            set.protected_head(&format!("{dir}/mesh-shares.yaml")),
            Some(dir.into())
        );
        assert_eq!(set.protected_head("docs/**"), None);
        assert_eq!(set.protected_head("**"), None);
        assert_eq!(
            set.protected_head("docs/.git/**"),
            Some(".git".into()),
            "a nested repository's `.git` is as unenterable as the top-level one"
        );
        assert_eq!(
            set.protected_head("vendor/dep/.git/HEAD"),
            Some(".git".into())
        );
        assert_eq!(
            set.protected_head(&format!("vendor/{dir}/x")),
            Some(dir.into())
        );
        assert_eq!(
            set.protected_head("docs/*/.git/**"),
            Some(".git".into()),
            "a segment behind a glob is still one the walk never enters"
        );
    }

    /// A `.git` the walk would never enter is refused wherever it sits in the pattern,
    /// glob segments before it or not; the test is whole-segment equality, so a name that
    /// merely contains `.git` is an ordinary path.
    #[test]
    fn protected_head_names_git_behind_a_glob_segment() {
        let fx = Fixture::new("protected-head-glob");
        let set = fx.load();
        let dir = WORKSPACE_COYOTE_DIR_NAME;

        for pattern in [
            "vendor/*/.git/HEAD",
            "*/.git/config",
            "**/.git/**",
            "vendor/*/.git/hooks/*",
        ] {
            assert_eq!(
                set.protected_head(pattern),
                Some(".git".into()),
                "{pattern}"
            );
        }
        assert_eq!(
            set.protected_head(&format!("**/{dir}/**")),
            Some(dir.into())
        );
        for pattern in ["**/.github/**", "*/foo.git/x", "**/.gitignore", "*/.g*/x"] {
            assert_eq!(set.protected_head(pattern), None, "{pattern}");
        }
    }

    /// Every directory the walk skips is refused at the head, not just the two names:
    /// a configured inbox under the root, and the global config directory when the root
    /// encloses it; a configured inbox below the first segment is found by resolving the
    /// literal prefix, and a tail that does not exist under it changes nothing.
    #[test]
    fn protected_head_names_a_configured_inbox_and_an_enclosed_config_dir() {
        let fx = Fixture::enclosing("protected-head-dirs");
        fx.file("inbox/fetched.md");
        fx.file("docs/a.md");
        fx.file("vendor/inbox/fetched.md");
        fs::create_dir_all(&fx.config_dir).unwrap();
        let set = ShareSet::load(
            fx.locations()
                .with_protected(&fx.root.join("inbox"))
                .with_protected(&fx.root.join("vendor/inbox")),
        );

        assert_eq!(set.protected_head("inbox/**"), Some("inbox".into()));
        assert_eq!(set.protected_head("inbox/fetched.md"), Some("inbox".into()));
        assert_eq!(set.protected_head("config/**"), Some("config".into()));
        assert_eq!(set.protected_head("docs/**"), None);
        assert_eq!(
            set.protected_head("missing/**"),
            None,
            "a head that does not resolve is left to the walk, which finds nothing"
        );
        assert_eq!(
            set.protected_head("vendor/inbox/fetched.md"),
            Some("vendor/inbox".into())
        );
        assert_eq!(
            set.protected_head("vendor/inbox/missing/*.md"),
            Some("vendor/inbox".into())
        );
        assert_eq!(set.protected_head("vendor/**"), None);
    }

    #[cfg(unix)]
    #[test]
    fn protected_head_names_a_link_that_resolves_to_the_git_dir() {
        let fx = Fixture::new("protected-head-git-link");
        fx.file(".git/HEAD");
        fx.file(".git/hooks/pre-commit");
        fx.link("git-link", ".git");
        fx.link("lnk", ".git/hooks");
        fx.link("cfg", ".git/HEAD");
        let set = fx.load();

        assert_eq!(set.protected_head("git-link/**"), Some(".git".into()));
        assert_eq!(set.protected_head("git-link"), Some(".git".into()));
        assert_eq!(
            set.protected_head("lnk/**"),
            Some(".git".into()),
            "a link into a directory below `.git` is as protected as one to it"
        );
        assert_eq!(set.protected_head("cfg"), Some(".git".into()));
        assert_eq!(set.protected_head(".git"), Some(".git".into()));
    }

    #[test]
    fn each_listed_builtin_pattern_is_denied_by_the_builtin_matcher() {
        let fx = Fixture::new("builtin-deny-list");
        let set = fx.load();

        assert!(!builtin_deny_list().is_empty());
        for pattern in builtin_deny_list() {
            assert_eq!(
                set.builtin_denies(pattern, false).unwrap(),
                Some(BuiltinHit::ByText),
                "{pattern}"
            );
        }
    }

    #[test]
    fn builtin_denies_the_usual_secrets_git_and_the_workspace_config_dir_but_not_a_doc() {
        let fx = Fixture::new("builtin-denies");
        let set = fx.load();
        let in_config_dir = format!("{WORKSPACE_COYOTE_DIR_NAME}/x");

        for path in [
            ".env",
            "docs/.env.local",
            "a/b.pem",
            "id_rsa",
            ".git/config",
            in_config_dir.as_str(),
        ] {
            assert_eq!(
                set.builtin_denies(path, false).unwrap(),
                Some(BuiltinHit::ByText),
                "{path}"
            );
        }
        assert_eq!(set.builtin_denies("docs/a.md", false).unwrap(), None);
        assert_eq!(
            set.builtin_denies("docs/.ENV", true).unwrap(),
            Some(BuiltinHit::ByText)
        );
        assert_eq!(set.builtin_denies("docs/.ENV", false).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn builtin_denies_a_plain_name_that_resolves_to_a_secret() {
        let fx = Fixture::new("builtin-denies-link");
        let set = fx.load();
        fx.file(".env");
        fx.link("docs/settings", "../.env");
        fx.link("docs/.env.local", "../.env");

        assert_eq!(
            set.builtin_denies("docs/settings", false).unwrap(),
            Some(BuiltinHit::ByResolution {
                resolved: ".env".to_string()
            })
        );
        assert_eq!(set.builtin_denies("docs/missing", false).unwrap(), None);
        assert_eq!(
            set.builtin_denies("docs/.env.local", false).unwrap(),
            Some(BuiltinHit::ByResolution {
                resolved: ".env".to_string()
            }),
            "a link is judged by its resolution even when its own name matches"
        );
        fx.file("docs/.env.staging");
        fx.file("real.key");
        fx.link("certs/server.key", "../real.key");
        assert_eq!(
            set.builtin_denies("certs/server.key", false).unwrap(),
            Some(BuiltinHit::ByResolution {
                resolved: "real.key".to_string()
            }),
            "a secret-like link name pointing at another secret is reported by resolution"
        );
        assert_eq!(
            set.builtin_denies("docs/.env.staging", false).unwrap(),
            Some(BuiltinHit::ByText),
            "an existing non-link keeps the text judgement"
        );
        fx.file("notes.txt");
        fx.link("docs/.env.notes", "../notes.txt");
        assert_eq!(
            set.builtin_denies("docs/.env.notes", false).unwrap(),
            Some(BuiltinHit::LinkNamedLikeASecret {
                resolved: "notes.txt".to_string()
            }),
            "a secret-like link name pointing at a plain file is told apart"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_named_link_to_nothing_is_not_lift_able() {
        let fx = Fixture::new("builtin-denies-dangling-link");
        let set = fx.load();
        std::os::unix::fs::symlink("missing", fx.root.join(".env")).unwrap();
        std::os::unix::fs::symlink("missing", fx.root.join("settings")).unwrap();

        assert_eq!(
            set.builtin_denies(".env", false).unwrap(),
            Some(BuiltinHit::UnresolvableLink)
        );
        assert_eq!(
            set.builtin_denies("settings", false).unwrap(),
            None,
            "a dangling link the deny does not name is no business of the built-in layer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn builtin_denies_reports_an_unresolvable_link_in_any_leading_segment() {
        let fx = Fixture::new("builtin-denies-dangling-dir-link");
        let set = fx.load();
        std::os::unix::fs::symlink("missing", fx.root.join("dead")).unwrap();
        fx.file("real/.keep");
        std::os::unix::fs::symlink("missing", fx.root.join("real/dead")).unwrap();

        assert_eq!(
            set.builtin_denies("dead/.env", false).unwrap(),
            Some(BuiltinHit::UnresolvableLink),
            "a dangling directory link ahead of a secret-like name resolves to nothing"
        );
        assert_eq!(
            set.builtin_denies("real/dead/.env", false).unwrap(),
            Some(BuiltinHit::UnresolvableLink)
        );
        assert_eq!(
            set.builtin_denies("real/.env", false).unwrap(),
            Some(BuiltinHit::ByText),
            "a missing file under a real directory keeps the text judgement"
        );
        assert_eq!(set.builtin_denies("dead/notes.md", false).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_named_link_that_leaves_the_root_is_not_lift_able() {
        let fx = Fixture::new("builtin-denies-escaping-link");
        let set = fx.load();
        fs::write(fx._tmp.path.join("real"), "outside").unwrap();
        fx.link(".env", "../real");

        assert_eq!(
            set.builtin_denies(".env", false).unwrap(),
            Some(BuiltinHit::UnresolvableLink)
        );
    }

    #[test]
    fn the_completion_filter_hides_git_the_config_dir_and_built_in_denied_names() {
        let names = [".coyote-custom".to_string(), ".coyote".to_string()];
        let filter = CompletionFilter::new(&names, false);
        for (name, hidden) in [
            (".git", true),
            (".coyote", true),
            (".coyote-custom", true),
            (".env", true),
            (".env.local", true),
            ("x.pem", true),
            ("id_rsa", true),
            ("docs", false),
            ("README.md", false),
        ] {
            assert_eq!(filter.is_hidden(name), hidden, "{name}");
        }
    }

    #[test]
    fn the_completion_filter_hides_built_in_denied_names_across_case_only_on_a_folding_root() {
        let names = [".coyote".to_string()];
        for name in [".ENV", "X.PEM", "ID_RSA", ".GIT"] {
            assert!(
                CompletionFilter::new(&names, true).is_hidden(name),
                "{name} is hidden when the root folds case"
            );
            assert!(
                !CompletionFilter::new(&names, false).is_hidden(name),
                "{name} is offered when the root does not"
            );
        }
    }

    #[test]
    fn case_insensitive_rules_match_across_case_and_so_does_the_override() {
        let policy = |fx: &Fixture| {
            let mut set = fx.load();
            set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
            set.apply(lift("docs/.Env.Example"), WriteScope::Auto)
                .unwrap();
            set
        };
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        let fx = Fixture::new("shares-case-lower");
        let set = policy(&fx);
        let exact = set.rules(&peer, false).unwrap();
        let folded = set.rules(&peer, true).unwrap();
        let x = fx.file("docs/x.md");
        assert!(exact.permits(&wire("docs/x.md"), &x));
        let example = fx.file("docs/.env.example");
        assert!(!exact.permits(&wire("docs/.env.example"), &example));
        assert!(folded.permits(&wire("docs/.env.example"), &example));
        let sample = fx.file("docs/.env.sample");
        assert!(!folded.permits(&wire("docs/.env.sample"), &sample));

        // `Docs` gets a root of its own so a case-folding filesystem cannot resolve it to
        // the `docs` above.
        let fx = Fixture::new("shares-case-upper");
        let set = policy(&fx);
        let exact = set.rules(&peer, false).unwrap();
        let folded = set.rules(&peer, true).unwrap();
        let x = fx.file("Docs/x.md");
        assert!(!exact.permits(&wire("Docs/x.md"), &x));
        assert!(folded.permits(&wire("Docs/x.md"), &x));
    }

    #[test]
    #[serial_test::serial]
    fn the_workspace_config_dir_is_never_served_under_allow_everything() {
        let env_name = get_env_name("workspace_config_dir");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        // The real constructor reads the process's name for the directory; the fixture's
        // hard-coded one would hide what this test is about.
        let live = |fx: &Fixture| ShareSet::load(ShareLocations::new(&fx.config_dir, &fx.root));

        let _default_name = EnvVarGuard::unset(&env_name);
        let fx = Fixture::new("shares-protected-default");
        let mut set = live(&fx);
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let relative = format!("{WORKSPACE_COYOTE_DIR_NAME}/sessions/notes.md");
        let inside = fx.file(&relative);
        let readme = fx.file("README.md");
        let rules = set.rules(&peer, false).unwrap();
        assert!(!rules.permits(&wire(&relative), &inside));
        assert!(rules.permits(&wire("README.md"), &readme));
        assert!(
            rules.builtin.is_match(".coyote/sessions/notes.md"),
            "the name glob denies the directory on its own, before the prefix check"
        );
        let patterns = builtin_deny_patterns(&paths::workspace_config_dirs());
        assert!(
            patterns.contains(&format!("{WORKSPACE_COYOTE_DIR_NAME}/**")),
            "{patterns:?}"
        );
        assert!(
            patterns.contains(&format!("**/{WORKSPACE_COYOTE_DIR_NAME}/**")),
            "{patterns:?}"
        );

        let fx = Fixture::new("shares-protected-override");
        let hidden = fx.root.join("hidden-cfg");
        let _absolute_name = EnvVarGuard::set(&env_name, &hidden);
        let mut set = live(&fx);
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let inside = fx.file("hidden-cfg/sessions/notes.md");
        let memory = fx.file(".coyote/memory/MEMORY.md");
        let readme = fx.file("README.md");
        let rules = set.rules(&peer, false).unwrap();
        assert_eq!(
            ShareLocations::new(&fx.config_dir, &fx.root).workspace,
            hidden.join("mesh-shares.yaml")
        );
        assert!(
            !rules.permits(&wire("hidden-cfg/sessions/notes.md"), &inside),
            "the resolved path, not the name, is what protects an overridden config dir"
        );
        assert!(
            !rules.permits(&wire(".coyote/memory/MEMORY.md"), &memory),
            "memory stays under the literal name whatever the override says"
        );
        assert!(rules.permits(&wire("README.md"), &readme));
        assert!(
            !rules.builtin.is_match("hidden-cfg/sessions/notes.md"),
            "the name glob cannot see an absolute override; the prefix check must"
        );
    }

    /// A relative override through the production constructor: the workspace share file
    /// follows the runtime name, both names are protected directories, both are denied by
    /// the name glob at any depth, and the literal `.coyote` keeps memory unservable.
    #[test]
    #[serial_test::serial]
    fn a_relative_override_is_denied_under_both_names_by_glob_and_prefix() {
        let env_name = get_env_name("workspace_config_dir");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let _relative = EnvVarGuard::set(&env_name, "conf/.hidden");
        let fx = Fixture::new("shares-protected-relative-override");
        let locations = ShareLocations::new(&fx.config_dir, &fx.root);
        assert_eq!(
            locations.workspace,
            fx.root.join("conf/.hidden").join("mesh-shares.yaml")
        );
        let overridden = fx.file("conf/.hidden/sessions/notes.md");
        let memory = fx.file(".coyote/memory/MEMORY.md");
        let nested = fx.file("vendor/conf/.hidden/x.md");
        let readme = fx.file("README.md");
        // Existing directories only: the protected list is canonicalized, so it is read
        // once the fixture files (and their parents) are on disk.
        let protected = locations.protected_dirs();
        for dir in ["conf/.hidden", WORKSPACE_COYOTE_DIR_NAME] {
            let canonical = canonicalize(&fx.root.join(dir)).unwrap();
            assert!(protected.contains(&canonical), "{dir}: {protected:?}");
        }

        let mut set = ShareSet::load(locations);
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let rules = set.rules(&peer, false).unwrap();

        assert!(!rules.permits(&wire("conf/.hidden/sessions/notes.md"), &overridden));
        assert!(!rules.permits(&wire(".coyote/memory/MEMORY.md"), &memory));
        assert!(
            !rules.permits(&wire("vendor/conf/.hidden/x.md"), &nested),
            "the relative name is denied at any depth"
        );
        assert!(rules.permits(&wire("README.md"), &readme));
        assert!(rules.builtin.is_match("conf/.hidden/sessions/notes.md"));
        assert!(rules.builtin.is_match("vendor/conf/.hidden/x.md"));
        assert!(rules.builtin.is_match(".coyote/sessions/notes.md"));
    }

    #[test]
    fn the_global_config_dir_is_never_served_when_the_share_root_encloses_it() {
        let fx = Fixture::enclosing("shares-protected-global");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let shares = dunce::canonicalize(fx.locations().global).unwrap();
        let trust = fx.file("config/mesh/trust.yaml");
        let readme = fx.file("README.md");

        let rules = rules_for_anyone(&set);

        assert!(
            !rules.permits(&wire("config/mesh/shares.yaml"), &shares),
            "the share list itself must not be served"
        );
        assert!(
            !rules.permits(&wire("config/mesh/trust.yaml"), &trust),
            "the trust list must not be served"
        );
        assert!(rules.permits(&wire("README.md"), &readme));
        assert!(
            !rules.builtin.is_match("config/mesh/trust.yaml"),
            "no name glob knows the global config dir; the prefix check must"
        );
    }

    /// A share root above the cache dir, as a REPL started from `$HOME` has it: the grants
    /// file and a staged inbox file under `<cache>/mesh` are neither served nor listed,
    /// while the same `allow **` still serves the rest of the tree.
    #[test]
    fn a_file_under_the_mesh_cache_dir_is_never_served_or_listed() {
        let fx = Fixture::new("shares-protected-cache");
        let cache_dir = fx.root.join("cache");
        fx.write(Layer::Global, "version: 1\nallow:\n- pattern: '**'\n");
        let set = ShareSet::load(fx.locations().with_cache_dir(&cache_dir));
        fx.file("cache/mesh/grants-inst.jsonl");
        fx.file("cache/mesh/inbox/inst/0123abcd/docs/a.md");
        fx.file("README.md");
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        for hidden in [
            "cache/mesh/grants-inst.jsonl",
            "cache/mesh/inbox/inst/0123abcd/docs/a.md",
        ] {
            assert!(
                is_not_shared(&set.is_served(&peer, hidden, false, MAX_FETCH_FILE_BYTES, None)),
                "{hidden}"
            );
        }
        assert!(matches!(
            set.is_served(&peer, "README.md", false, MAX_FETCH_FILE_BYTES, None),
            Served::File(_)
        ));
        let listing = set.list(&peer, None, None, false, DEFAULT_LIST_WALK_BOUND);
        assert_eq!(listed_paths(&listing), ["README.md"]);
        assert!(!listing.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_alias_inside_the_root_cannot_reach_a_built_in_denied_file() {
        for (tag, pattern) in [
            ("shares-alias-builtin-all", "**"),
            ("shares-alias-builtin-public", "public/**"),
        ] {
            let fx = Fixture::new(tag);
            fx.file(".env");
            let link = fx.link("public/link", "../.env");
            let mut set = fx.load();
            set.apply(allow(pattern), WriteScope::Auto).unwrap();
            assert!(
                !rules_for_anyone(&set).permits(&wire("public/link"), &link),
                "{tag}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_allow_is_judged_on_the_resolved_file_not_the_alias() {
        let fx = Fixture::new("shares-alias-allow");
        fx.file("src/x.rs");
        let link = fx.link("docs/link", "../src/x.rs");

        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        assert!(
            !rules_for_anyone(&set).permits(&wire("docs/link"), &link),
            "the alias is under docs/ but the file is not"
        );

        let fx = Fixture::new("shares-alias-allow-resolved");
        fx.file("src/x.rs");
        let link = fx.link("docs/link", "../src/x.rs");
        let mut set = fx.load();
        set.apply(allow("src/**"), WriteScope::Auto).unwrap();
        assert!(
            rules_for_anyone(&set).permits(&wire("docs/link"), &link),
            "the file is under src/, so the alias serves it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_user_deny_on_the_resolved_file_holds_through_an_alias() {
        let fx = Fixture::new("shares-alias-deny");
        fx.file("src/secret.md");
        let link = fx.link("pub/s", "../src/secret.md");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();
        set.apply(deny("src/secret.md"), WriteScope::Auto).unwrap();

        assert!(!rules_for_anyone(&set).permits(&wire("pub/s"), &link));
        assert!(served(&set, &fx, "src/other.md"));
    }

    #[test]
    fn a_candidate_outside_the_canonical_root_is_never_served() {
        let fx = Fixture::new("shares-outside-root");
        let outside = fx._tmp.path.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        let outside = dunce::canonicalize(outside).unwrap();
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();

        let rules = rules_for_anyone(&set);

        assert!(!rules.permits(&wire("outside.md"), &outside));
        assert!(rules.permits(&wire("README.md"), &fx.file("README.md")));
    }

    /// A file whose root-relative path alone is longer than MAX_PATH is served and listed
    /// like any other, since the root and the file resolve to one spelling however deep
    /// they sit, while an equally deep link under the root that escapes it stays unserved
    /// and unlisted.
    #[test]
    fn a_file_deeper_than_max_path_is_served_and_an_equally_deep_escape_is_not() {
        let fx = Fixture::new("shares-deep-path");
        let deep = format!("{}/{}/{}", "a".repeat(90), "b".repeat(90), "c".repeat(90));
        let inside = format!("{deep}/deep.md");
        let escape = format!("{deep}/escape.md");
        assert!(inside.len() > 260);
        fx.file(&inside);
        // The link sits past MAX_PATH; its target is shallow on purpose. Windows accepts
        // a long link path (std spells it in verbatim form) but hands the target string
        // to `CreateSymbolicLinkW` as written, where a plain path past MAX_PATH is
        // refused with ERROR_INVALID_PARAMETER.
        let outside = fx._tmp.path.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        #[cfg(unix)]
        fx.link(&escape, "../../../../outside.md");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside, fx.root.join(&escape))
            .expect("create the escape symlink");
        assert!(
            fs::symlink_metadata(fx.root.join(&escape))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        assert!(matches!(fetch(&set, &inside), Served::File(_)));
        assert!(is_not_shared(&fetch(&set, &escape)));
        assert_eq!(
            listed_paths(&listing(&set, None, DEFAULT_LIST_WALK_BOUND)),
            [inside.as_str()]
        );
    }

    #[test]
    fn a_share_root_that_does_not_resolve_fails_closed_without_naming_it() {
        let fx = Fixture::new("shares-no-root");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();
        fs::remove_dir_all(&fx.root).unwrap();

        let err = set
            .rules(&peer, false)
            .err()
            .expect("a share root that is gone must fail closed");
        let err = format!("{err:#}");

        assert!(err.contains("the share root"), "{err}");
        assert!(!err.contains(&fx.root.display().to_string()), "{err}");
    }

    #[test]
    fn the_module_never_reads_the_current_directory() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let production = source_scan::module_text(&mesh, "shares");

        assert!(
            production.contains("impl ShareSet"),
            "the scan does not reach the ShareSet implementation"
        );
        for needle in ["current_dir", "workspace_config_dir()"] {
            assert!(
                !production.contains(needle),
                "production code uses {needle}"
            );
        }
    }

    #[test]
    fn a_hand_edited_absolute_or_dotted_pattern_poisons_the_set_at_load() {
        install_log_collector();
        let table = [
            (
                "shares-load-absolute",
                "/secrets/**",
                "version: 1\ndeny:\n- pattern: /secrets/**\n",
                "relative to the workspace root",
            ),
            (
                "shares-load-dotted",
                "docs/../**",
                "version: 1\nallow:\n- pattern: docs/../**\n",
                "`..` segment",
            ),
            (
                "shares-load-override-glob",
                "docs/*",
                "version: 1\noverride:\n- path: docs/*\n",
                "is a pattern",
            ),
            (
                "shares-load-override-absolute",
                "/etc/.env",
                "version: 1\noverride:\n- path: /etc/.env\n",
                "names one exact file",
            ),
        ];
        for (tag, offending, text, teaching) in table {
            let fx = Fixture::new(tag);
            let path = fx.write(Layer::Global, text);
            fx.write(Layer::Workspace, "version: 1\nallow:\n- pattern: '**'\n");

            let mut set = fx.load();

            let refusal = set.poisoned.clone().unwrap();
            assert!(
                refusal.starts_with(&format!("Mesh share list '{}'", path.display())),
                "{tag}: {refusal}"
            );
            assert!(refusal.contains(teaching), "{tag}: {refusal}");
            fx.file("README.md");
            assert!(is_not_shared(&fetch(&set, "README.md")), "{tag}");
            let err = set
                .apply(allow("src/**"), WriteScope::Auto)
                .unwrap_err()
                .to_string();
            assert!(err.contains(teaching), "{tag}: {err}");
            assert!(err.contains(offending), "{tag}: {err}");
            let warned: Vec<String> = warn_snapshot()
                .into_iter()
                .filter(|line| line.contains(&path.display().to_string()))
                .collect();
            assert_eq!(warned.len(), 1, "{tag}: {warned:#?}");
            assert!(
                warned[0].contains("entry to fix or remove"),
                "{tag}: {warned:#?}"
            );
            assert!(
                warned[0].contains("move the file aside"),
                "{tag}: {warned:#?}"
            );
            assert!(
                !warned[0].contains(offending),
                "{tag}: the log must not carry the hand-edited text: {warned:#?}"
            );
            let fetch_lines: Vec<String> = debug_snapshot()
                .into_iter()
                .filter(|line| line.contains("nothing is served"))
                .collect();
            assert!(
                !fetch_lines.is_empty(),
                "{tag}: the refused fetch is logged"
            );
            for line in &fetch_lines {
                assert!(!line.contains(offending), "{tag}: {line}");
            }
        }
    }

    #[test]
    fn a_config_dir_name_with_glob_metacharacters_is_still_denied_by_name() {
        let fx = Fixture::new("shares-protected-metacharacters");
        let mut set = ShareSet::load(ShareLocations::with_dir_names(
            &fx.config_dir,
            &fx.root,
            vec![
                "cfg[dev]".to_string(),
                WORKSPACE_COYOTE_DIR_NAME.to_string(),
            ],
        ));
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let inside = fx.file("cfg[dev]/sessions/x.md");

        let rules = rules_for_anyone(&set);

        assert!(!rules.permits(&wire("cfg[dev]/sessions/x.md"), &inside));
        assert!(rules.builtin.is_match("cfg[dev]/sessions/x.md"));
        assert!(rules.permits(&wire("README.md"), &fx.file("README.md")));
        compile(
            builtin_deny_patterns(&["cfg[".to_string()])
                .iter()
                .map(String::as_str),
            false,
        )
        .expect("an unclosed bracket in the name must not break every share");
    }

    #[test]
    fn a_candidate_that_is_not_canonical_is_refused_rather_than_matched() {
        let fx = Fixture::new("shares-dotted-candidate");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Auto).unwrap();
        let readme = fx.file("README.md");
        // Built on the canonical root so the `..` alone is what refuses it.
        let dotted = readme
            .parent()
            .unwrap()
            .join("docs")
            .join("..")
            .join("README.md");

        let rules = rules_for_anyone(&set);

        assert!(!rules.permits(&wire("README.md"), &dotted));
        let root = readme.parent().unwrap();
        assert!(
            !rules.permits(&wire("docs"), root),
            "the share root itself is no file to serve"
        );
        assert!(rules.permits(&wire("README.md"), &readme));
    }

    #[test]
    fn mutation_logs_name_the_share_file_but_never_a_pattern_or_override_path() {
        install_log_collector();
        let fx = Fixture::new("shares-mutation-logs");
        let mut set = fx.load();

        set.apply(allow("docs/**"), WriteScope::Auto).unwrap();
        set.apply(deny("src/vault/*"), WriteScope::Auto).unwrap();
        set.apply(lift(".env.example"), WriteScope::Auto).unwrap();

        let path = fx.locations().global.display().to_string();
        let logged: Vec<String> = debug_snapshot()
            .into_iter()
            .chain(warn_snapshot())
            .filter(|line| line.contains(&path))
            .collect();
        assert_eq!(logged.len(), 3, "{logged:#?}");
        for line in &logged {
            for text in ["docs/**", "src/vault/*", ".env.example"] {
                assert!(!line.contains(text), "{line}");
            }
        }
    }

    #[test]
    fn an_invalid_wire_path_is_refused_before_the_filesystem_is_touched() {
        let fx = Fixture::new("serve-invalid-first");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fs::remove_dir_all(&fx.root).unwrap();

        for (text, rule) in [
            ("../../.bashrc", "segment"),
            ("docs\\a.md", "backslash"),
            ("/etc/passwd", "leading_slash"),
            ("", "empty"),
        ] {
            let verdict = fetch(&set, text);
            assert!(
                matches!(verdict, Served::InvalidPath { rule: broken } if broken == rule),
                "{text:?}: {verdict:?}"
            );
        }
        assert!(!fx.root.exists(), "the refusal must not create the root");
    }

    #[test]
    fn a_path_with_a_nul_byte_is_an_invalid_path() {
        let fx = Fixture::new("serve-nul");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");

        let verdict = fetch(&set, "docs/a\0.md");

        assert!(
            matches!(verdict, Served::InvalidPath { rule: "control" }),
            "{verdict:?}"
        );
    }

    #[test]
    fn a_decomposed_name_is_an_invalid_path() {
        let fx = Fixture::new("serve-nfc");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/\u{e9}.md");

        let verdict = fetch(&set, "docs/e\u{301}.md");

        assert!(
            matches!(verdict, Served::InvalidPath { rule: "nfc" }),
            "{verdict:?}"
        );
        assert!(matches!(fetch(&set, "docs/\u{e9}.md"), Served::File(_)));
    }

    #[test]
    fn a_nonexistent_file_and_an_unshared_file_are_both_not_shared() {
        let fx = Fixture::new("serve-not-shared");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        let canonical = fx.file("docs/a.md");
        fx.file("src/x.rs");

        let missing = fetch(&set, "docs/missing.md");
        let unshared = fetch(&set, "src/x.rs");
        let served = fetch(&set, "docs/a.md");

        assert!(is_not_shared(&missing), "{missing:?}");
        assert!(is_not_shared(&unshared), "{unshared:?}");
        assert_eq!(format!("{missing:?}"), format!("{unshared:?}"));
        let Served::File(file) = served else {
            panic!("{served:?}");
        };
        assert_eq!(file.canonical, canonical);
        assert_eq!(file.size, "docs/a.md".len() as u64);
        assert_eq!(file.file.metadata().unwrap().len(), file.size);
        assert_eq!(file.via, Via::Allow);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_that_leaves_the_root_is_not_shared() {
        let fx = Fixture::new("serve-escape");
        let outside = fx._tmp.path.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        fx.link("docs/escape", "../../outside.md");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        let verdict = fetch(&set, "docs/escape");

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    #[test]
    fn a_directory_under_an_allow_is_not_shared() {
        let fx = Fixture::new("serve-directory");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");

        let verdict = fetch(&set, "docs");

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    fn allowed_to_anyone(set: &ShareSet, wire_text: &str) -> bool {
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        set.is_allowed(&peer, wire_text, false)
    }

    #[test]
    fn is_allowed_answers_yes_only_for_a_regular_file_the_rules_serve() {
        let fx = Fixture::new("allowed-file");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("docs/private.md"), WriteScope::Global)
            .unwrap();
        fx.file("docs/a.md");
        fx.file("docs/private.md");

        assert!(allowed_to_anyone(&set, "docs/a.md"));
        assert!(!allowed_to_anyone(&set, "docs/private.md"));
        assert!(!allowed_to_anyone(&set, "docs/missing.md"));
        assert!(
            !allowed_to_anyone(&set, "docs"),
            "a directory is never allowed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn is_allowed_refuses_a_path_that_leaves_the_root_through_a_symlink() {
        let fx = Fixture::new("allowed-escape");
        let outside = fx._tmp.path.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        fx.link("docs/escape", "../../outside.md");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        assert!(!allowed_to_anyone(&set, "docs/escape"));
    }

    #[test]
    fn is_allowed_holds_a_peer_scoped_allow_to_that_peer() {
        let fx = Fixture::new("allowed-scoped");
        let (identity, destination, other) = (fake_hash(0x1a), fake_hash(0x2b), fake_hash(0x3c));
        let mut set = fx.load();
        set.apply(
            Mutation::Allow {
                pattern: "docs/a.md".into(),
                peer: Some(other.clone()),
            },
            WriteScope::Global,
        )
        .unwrap();
        fx.file("docs/a.md");
        let requester = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let scoped = PeerRef {
            identity: &other,
            destination: &destination,
        };

        assert!(!set.is_allowed(&requester, "docs/a.md", false));
        assert!(set.is_allowed(&scoped, "docs/a.md", false));
    }

    #[test]
    fn verdict_for_keeps_the_reason_and_the_file_and_has_none_for_one_that_resolves_to_nothing() {
        let fx = Fixture::new("verdict-for");
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        set.apply(deny("docs/private.md"), WriteScope::Global)
            .unwrap();
        let a = fx.file("docs/a.md");
        fx.file("docs/private.md");
        fx.file("docs/.env");
        fx.file("src/main.rs");
        fx.file(".git/HEAD");
        let verdict = |wire_text: &str| {
            set.verdict_for(&peer, wire_text, false)
                .unwrap()
                .map(|(verdict, _)| verdict)
        };

        assert_eq!(verdict("docs/a.md"), Some(Verdict::Shared));
        assert_eq!(verdict("docs/private.md"), Some(Verdict::Denied));
        assert_eq!(verdict("docs/.env"), Some(Verdict::BuiltinDenied));
        assert_eq!(verdict("src/main.rs"), Some(Verdict::NotAllowed));
        assert_eq!(verdict(".git/HEAD"), Some(Verdict::Protected));
        assert_eq!(verdict("docs/missing.md"), None);
        assert_eq!(verdict("../outside.md"), None, "the grammar refuses it");
        assert_eq!(
            set.verdict_for(&peer, "docs/a.md", false).unwrap(),
            Some((Verdict::Shared, a)),
            "the file the verdict was judged on comes with it"
        );
    }

    #[test]
    fn verdict_for_is_an_error_while_poisoned_rather_than_nothing_to_judge() {
        let fx = Fixture::new("verdict-for-poisoned");
        fx.write(Layer::Global, "version: 0\nallow: []\n");
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        fx.file("docs/a.md");
        let set = fx.load();

        let err = set.verdict_for(&peer, "docs/a.md", false).unwrap_err();

        assert!(
            err.to_string()
                .contains("refused when it was loaded, so nothing is shared"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_reached_through_an_escaping_link_is_refused_at_the_root_boundary() {
        let fx = Fixture::new("serve-fifo-escape");
        let fifo = fx._tmp.path.join("outside.fifo");
        mkfifo(&fifo);
        fx.link("docs/pipe", "../../outside.fifo");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        let verdict = fetch(&set, "docs/pipe");

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    /// Opening a FIFO waits for a writer, so a fetch that opened before it judged the
    /// kind of file would hang here; the test finishing is the proof of the order.
    #[cfg(unix)]
    #[test]
    fn a_fifo_inside_the_root_under_an_allow_is_refused_before_it_is_opened() {
        let fx = Fixture::new("serve-fifo-inside");
        fs::create_dir_all(fx.root.join("docs")).unwrap();
        mkfifo(&fx.root.join("docs/pipe"));
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        let verdict = fetch(&set, "docs/pipe");

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_inside_the_root_is_left_out_of_a_listing() {
        let fx = Fixture::new("list-fifo-inside");
        fx.file("docs/a.md");
        mkfifo(&fx.root.join("docs/pipe"));
        fx.link("docs/link", "pipe");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listed_paths(&listing), ["docs/a.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_under_an_allow_is_neither_served_nor_listed() {
        let fx = Fixture::new("serve-socket");
        // macOS caps a socket path at 104 bytes and the fixture root is longer, so the
        // socket is bound somewhere short and moved into the root; the node keeps its kind.
        // A run that died between the bind and the move may have left the short name.
        let short = std::env::temp_dir().join(format!("cy-sock-{}", std::process::id()));
        let _ = fs::remove_file(&short);
        let _listener = std::os::unix::net::UnixListener::bind(&short).unwrap();
        fs::rename(&short, fx.root.join("sock")).unwrap();
        fx.file("docs/a.md");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();

        let verdict = fetch(&set, "sock");
        let listed = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert!(is_not_shared(&verdict), "{verdict:?}");
        assert_eq!(
            listed
                .entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["docs/a.md"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_share_root_itself_is_not_shared_even_through_a_link() {
        let fx = Fixture::new("serve-root");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");
        fx.link("docs/root", "..");

        let verdict = fetch(&set, "docs/root");

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    /// The deny is spelled in lower case and the file lives under `Vault`, so the request
    /// matches the on-disk name on every filesystem and only the fold flag decides.
    #[test]
    fn a_case_flipped_name_cannot_dodge_a_deny_under_either_fold_flag() {
        let fx = Fixture::new("serve-case-flip");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("src/vault/*"), WriteScope::Global).unwrap();
        fx.file("src/Vault/seed.txt");

        let folded = fetch_with(&set, "src/Vault/seed.txt", true, None);
        let exact = fetch_with(&set, "src/Vault/seed.txt", false, None);

        assert!(is_not_shared(&folded), "{folded:?}");
        assert!(matches!(exact, Served::File(_)), "{exact:?}");
    }

    #[test]
    fn a_file_whose_real_name_is_upper_case_is_served_until_a_deny_names_its_directory() {
        let fx = Fixture::new("serve-case-control");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("src/vault/Seed.txt");

        assert!(matches!(
            fetch_with(&set, "src/vault/Seed.txt", false, None),
            Served::File(_)
        ));
        set.apply(deny("src/vault/*"), WriteScope::Global).unwrap();
        let verdict = fetch_with(&set, "src/vault/Seed.txt", false, None);

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    #[test]
    fn a_granted_path_outside_every_allow_is_served() {
        let fx = Fixture::new("serve-grant-outside");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        let store = grant_store(&fx);
        let now = now();

        assert!(is_not_shared(&fetch_with(
            &set,
            "src/x.rs",
            false,
            Some((&store, now))
        )));
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = fetch_with(&set, "src/x.rs", false, Some((&store, now)));

        let Served::File(file) = verdict else {
            panic!("{verdict:?}");
        };
        assert_eq!(file.via, Via::Grant);
        assert!(
            is_not_shared(&fetch(&set, "src/x.rs")),
            "without the store the grant is not consulted"
        );
        let other = (fake_hash(0x3c), fake_hash(0x4d));
        let stranger = PeerRef {
            identity: &other.0,
            destination: &other.1,
        };
        assert!(is_not_shared(&set.is_served(
            &stranger,
            "src/x.rs",
            false,
            MAX_FETCH_FILE_BYTES,
            Some((&store, now))
        )));
    }

    #[test]
    fn a_granted_path_under_a_user_deny_is_not_served() {
        let fx = Fixture::new("serve-grant-denied");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set.apply(deny("src/vault/**"), WriteScope::Global).unwrap();
        fx.file("src/vault/seed.txt");
        let store = grant_store(&fx);
        let now = now();
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &["src/vault/seed.txt".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = fetch_with(&set, "src/vault/seed.txt", false, Some((&store, now)));

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    #[test]
    fn a_granted_builtin_denied_file_is_not_served() {
        let fx = Fixture::new("serve-grant-builtin");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file(".env");
        let store = grant_store(&fx);
        let now = now();
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &[".env".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = fetch_with(&set, ".env", false, Some((&store, now)));

        assert!(is_not_shared(&verdict), "{verdict:?}");
    }

    #[test]
    fn an_unreadable_grant_store_grants_nothing() {
        install_log_collector();
        let fx = Fixture::new("serve-grant-unreadable");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        let store = grant_store(&fx);
        let now = now();
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();
        fs::write(store.path(), "not json\n").unwrap();

        let verdict = fetch_with(&set, "src/x.rs", false, Some((&store, now)));

        assert!(is_not_shared(&verdict), "{verdict:?}");
        assert!(
            debug_snapshot()
                .iter()
                .any(|line| line.contains("no grant applies")),
            "{:#?}",
            debug_snapshot()
        );
        assert!(
            !warn_snapshot()
                .iter()
                .any(|line| line.contains("no grant applies")),
            "a peer's fetch is not a warning: {:#?}",
            warn_snapshot()
        );
    }

    #[test]
    fn three_granted_files_outside_every_allow_are_served_once_each_and_a_fourth_fetch_is_not() {
        let fx = Fixture::new("serve-grant-three");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        let granted = ["src/a.rs", "src/b.rs", "notes/c.txt"];
        for path in granted {
            fx.file(path);
        }
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &granted.map(str::to_string),
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        for path in granted {
            let verdict = set.is_served(
                &peer,
                path,
                false,
                MAX_FETCH_FILE_BYTES,
                Some((&store, now)),
            );
            let Served::File(file) = verdict else {
                panic!("{path}: {verdict:?}");
            };
            assert_eq!(file.via, Via::Grant, "{path}");
        }

        for path in granted {
            let verdict = set.is_served(
                &peer,
                path,
                false,
                MAX_FETCH_FILE_BYTES,
                Some((&store, now)),
            );
            assert!(is_not_shared(&verdict), "{path}: {verdict:?}");
        }
    }

    #[test]
    fn concurrent_fetches_of_a_single_use_path_serve_exactly_one() {
        let fx = Fixture::new("serve-grant-race");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdicts: Vec<Served> = std::thread::scope(|scope| {
            let fetches: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        set.is_served(
                            &peer,
                            "src/x.rs",
                            false,
                            MAX_FETCH_FILE_BYTES,
                            Some((&store, now)),
                        )
                    })
                })
                .collect();
            fetches
                .into_iter()
                .map(|fetch| fetch.join().unwrap())
                .collect()
        });

        let served: Vec<&Served> = verdicts
            .iter()
            .filter(|verdict| matches!(verdict, Served::File(_)))
            .collect();
        assert_eq!(served.len(), 1, "{verdicts:?}");
        assert!(matches!(served[0], Served::File(file) if file.via == Via::Grant));
        assert_eq!(
            verdicts
                .iter()
                .filter(|verdict| is_not_shared(verdict))
                .count(),
            7
        );
        let records = store.list().unwrap();
        assert_eq!(records.len(), 1, "{records:#?}");
        assert_eq!(records[0].paths[0].path, "src/x.rs");
        assert_eq!(
            records[0].paths[0].uses_left, 0,
            "the one serve spent the one use and no loser refunded it"
        );
    }

    #[test]
    fn a_granted_path_that_is_not_a_regular_file_is_not_served_and_keeps_its_use() {
        let fx = Fixture::new("serve-grant-directory");
        let mut set = fx.load();
        set.apply(allow("src/**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &["docs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = set.is_served(
            &peer,
            "docs",
            false,
            MAX_FETCH_FILE_BYTES,
            Some((&store, now)),
        );

        assert!(is_not_shared(&verdict), "{verdict:?}");
        assert!(
            store.is_granted(&peer, "docs", now).unwrap(),
            "nothing was spent on a path that is not a regular file"
        );
    }

    /// The use is spent before the open, so an open that then fails must give it back;
    /// a mode of `000` is the one way to make a regular file stat but not open. Root
    /// opens anything, so under root the test proves the serve instead.
    #[cfg(unix)]
    #[test]
    fn a_granted_file_that_fails_to_open_after_the_spend_gets_its_use_back() {
        let fx = Fixture::new("serve-grant-refund-on-open");
        let set = fx.load();
        let locked = fx.file("src/x.rs");
        set_mode(&locked, 0o000);
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = set.is_served(
            &peer,
            "src/x.rs",
            false,
            MAX_FETCH_FILE_BYTES,
            Some((&store, now)),
        );
        set_mode(&locked, 0o600);

        let records = store.list().unwrap();
        let uses_left = records[0].paths[0].uses_left;
        match verdict {
            Served::File(_) => assert_eq!(uses_left, 0, "root opened it, so the use is spent"),
            Served::NotShared => {
                assert_eq!(uses_left, 1, "the failed open gave the use back");
                assert!(store.is_granted(&peer, "src/x.rs", now).unwrap());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_file_over_the_limit_is_too_large_and_a_granted_one_keeps_its_use() {
        let fx = Fixture::new("serve-too-large");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");
        fx.file("src/x.rs");
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let allowed = set.is_served(&peer, "docs/a.md", false, 5, None);
        let granted = set.is_served(&peer, "src/x.rs", false, 5, Some((&store, now)));

        let Served::TooLarge { size } = allowed else {
            panic!("{allowed:?}");
        };
        assert_eq!(size, "docs/a.md".len() as u64);
        let Served::TooLarge { size } = granted else {
            panic!("{granted:?}");
        };
        assert_eq!(size, "src/x.rs".len() as u64);
        assert!(
            store.is_granted(&peer, "src/x.rs", now).unwrap(),
            "a fetch refused for size spends nothing"
        );
        assert!(matches!(
            set.is_served(&peer, "src/x.rs", false, size, Some((&store, now))),
            Served::File(ServedFile {
                via: Via::Grant,
                ..
            })
        ));
    }

    #[test]
    fn a_too_large_verdict_is_only_reached_for_a_file_the_peer_may_fetch() {
        let fx = Fixture::new("serve-too-large-unshared");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        set.apply(deny("docs/vault/**"), WriteScope::Global)
            .unwrap();
        fx.file("src/x.rs");
        fx.file("docs/vault/seed.txt");
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        for path in ["src/x.rs", "docs/vault/seed.txt"] {
            let verdict = set.is_served(&peer, path, false, 5, Some((&store, now)));
            assert!(is_not_shared(&verdict), "{path}: {verdict:?}");
        }
    }

    #[test]
    fn a_poisoned_set_serves_nothing_even_on_a_grant() {
        let fx = Fixture::new("serve-poisoned-grant");
        fx.write(Layer::Workspace, "version: 1\nallow: [\n");
        fx.file("src/x.rs");
        let set = fx.load();
        assert!(set.poisoned.is_some());
        let store = grant_store(&fx);
        let now = now();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        store
            .grant(
                "req",
                &destination,
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        let verdict = set.is_served(
            &peer,
            "src/x.rs",
            false,
            MAX_FETCH_FILE_BYTES,
            Some((&store, now)),
        );

        assert!(is_not_shared(&verdict), "{verdict:?}");
        assert!(
            store.is_granted(&peer, "src/x.rs", now).unwrap(),
            "a refused set spends nothing"
        );
    }

    #[test]
    fn serving_a_file_logs_a_hash_prefix_and_size_but_never_the_path() {
        install_log_collector();
        let fx = Fixture::new("serve-log");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        // The size is the only thing that tells this serve apart from every other test's
        // in the shared log, so the name is long enough to make it unique.
        let relative = "docs/served-once-under-a-name-no-other-test-uses.md";
        let canonical = fx.file(relative);

        assert!(matches!(fetch(&set, relative), Served::File(_)));

        let size = format!("({} bytes)", relative.len());
        let logged: Vec<String> = debug_snapshot()
            .into_iter()
            .filter(|line| line.contains("Mesh share served") && line.ends_with(&size))
            .collect();
        assert_eq!(logged.len(), 1, "{logged:#?}");
        assert!(!logged[0].contains("served-once"), "{logged:#?}");
        assert!(
            !logged[0].contains(&canonical.display().to_string()),
            "{logged:#?}"
        );
    }

    #[test]
    fn the_case_probe_leaves_no_file_behind() {
        let fx = Fixture::new("probe-clean");
        fx.file("README.md");

        probe_case_insensitive(&fx.root).unwrap();

        let names: Vec<String> = fs::read_dir(&fx.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["README.md"]);
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn the_case_probe_reports_a_folding_filesystem() {
        let fx = Fixture::new("probe-folding");
        assert!(probe_case_insensitive(&fx.root).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_case_probe_reports_a_case_sensitive_filesystem() {
        let fx = Fixture::new("probe-sensitive");
        assert!(!probe_case_insensitive(&fx.root).unwrap());
    }

    #[test]
    fn the_case_probe_fails_closed_when_the_root_cannot_take_a_file() {
        let fx = Fixture::new("probe-missing");
        fs::remove_dir_all(&fx.root).unwrap();

        let err = probe_case_insensitive(&fx.root).unwrap_err().to_string();

        assert!(err.contains("case probe"), "{err}");
        assert!(!fx.root.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_case_hint_reads_a_case_sensitive_root_from_an_existing_name() {
        let fx = Fixture::new("hint-sensitive");
        fx.file("README.md");

        assert_eq!(case_folding_hint(&fx.root), Some(false));
    }

    #[test]
    fn the_case_hint_agrees_with_the_probe_and_creates_nothing() {
        let fx = Fixture::new("hint-agrees");
        fx.file("README.md");

        let hint = case_folding_hint(&fx.root);

        assert_eq!(hint, Some(probe_case_insensitive(&fx.root).unwrap()));
        let names: Vec<String> = fs::read_dir(&fx.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["README.md"]);
    }

    #[test]
    fn the_case_hint_has_no_answer_for_an_empty_or_missing_root() {
        let fx = Fixture::new("hint-empty");
        assert_eq!(case_folding_hint(&fx.root), None);

        fx.file("1234");
        assert_eq!(case_folding_hint(&fx.root), None, "no letter to swap");

        fs::remove_dir_all(&fx.root).unwrap();
        assert_eq!(case_folding_hint(&fx.root), None);
    }

    /// Both spellings on disk read as folding whatever the disk does; on a folding disk
    /// the second spelling cannot be created, and the hint is then the probe's case above.
    #[test]
    fn the_case_hint_reads_both_spellings_as_folding() {
        let fx = Fixture::new("hint-both");
        fx.file("Readme.txt");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(fx.root.join("rEADME.TXT"))
        {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return,
            Err(err) => panic!("{err}"),
        }

        assert_eq!(case_folding_hint(&fx.root), Some(true));
    }

    /// Ten files sit outside the allow and the bound admits four visits; a walk that
    /// began at the root would spend them there and report itself cut short.
    #[test]
    fn listing_walks_only_under_the_allow_patterns() {
        let fx = Fixture::new("list-start-dirs");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");
        for n in 0..10 {
            fx.file(&format!("secrets-elsewhere/{n}.md"));
        }

        let listing = listing(&set, None, 4);

        assert!(!listing.truncated);
        assert_eq!(listed_paths(&listing), ["docs/a.md"]);
        assert!(listing.next.is_none());
        assert_eq!(
            start_dirs(["docs/**", "docs/*.md", "docs/sub/**", "**", "src/a.rs"]),
            [""],
            "the root swallows every other start"
        );
        assert_eq!(
            start_dirs(["docs/**", "docs/sub/**", "docs2/*", "src/[ab]/**"]),
            ["docs", "docs2", "src"]
        );
    }

    #[test]
    fn listing_everything_visits_the_whole_tree_except_git_and_secrets() {
        let fx = Fixture::new("list-everything");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        for path in [
            "b.md",
            "a.md",
            "docs/c.md",
            ".git/config",
            ".env",
            "deep/er/d.rs",
        ] {
            fx.file(path);
        }

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(
            listed_paths(&listing),
            ["a.md", "b.md", "deep/er/d.rs", "docs/c.md"],
            "sorted bytewise, `.git` never entered, `.env` never listed"
        );
        assert!(!listing.truncated);
    }

    /// Absence from the listing cannot tell a walk that never enters `.git` and the
    /// workspace config dir from one that enters them and denies each file; the bound
    /// can. The legitimate tree costs six visits (the root, `a.md`, `docs`, `.git`,
    /// `.coyote`, `docs/c.md`); either hidden directory holds ten more, so a bound of
    /// eight is only met by a walk that descends neither.
    #[test]
    fn listing_never_descends_into_git_or_the_workspace_config_dir() {
        let fx = Fixture::new("list-no-descent");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("a.md");
        fx.file("docs/c.md");
        for n in 0..10 {
            fx.file(&format!(".git/objects/{n}"));
            fx.file(&format!("{WORKSPACE_COYOTE_DIR_NAME}/sessions/{n}.md"));
        }

        let listing = listing(&set, None, 8);

        assert!(
            !listing.truncated,
            "a walk that entered `.git` or `{WORKSPACE_COYOTE_DIR_NAME}` would have spent the bound there"
        );
        assert_eq!(listed_paths(&listing), ["a.md", "docs/c.md"]);
        assert!(listing.next.is_none());
    }

    /// A share root above the global config dir, as a REPL started from `$HOME` has it:
    /// nothing under the config dir is listed, and the bound shows the walk never went in.
    /// The legitimate tree costs three visits (the root, `README.md`, `config`); the config
    /// dir holds the share list, the trust list and ten more files below that.
    #[test]
    fn listing_never_descends_into_an_enclosed_global_config_dir() {
        let fx = Fixture::enclosing("list-protected-global");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("README.md");
        fx.file("config/mesh/trust.yaml");
        for n in 0..10 {
            fx.file(&format!("config/agents/{n}/config.yaml"));
        }
        assert!(
            fx.locations().global.starts_with(&fx.root),
            "the fixture must put the share list inside the root"
        );

        let listing = listing(&set, None, 5);

        assert!(
            !listing.truncated,
            "a walk that entered the global config dir would have spent the bound there"
        );
        assert_eq!(listed_paths(&listing), ["README.md"]);
        assert!(
            listed_paths(&listing)
                .iter()
                .all(|path| !path.starts_with("config/")),
            "{:?}",
            listed_paths(&listing)
        );
    }

    #[test]
    fn listing_entries_carry_a_streamed_hash_size_and_mtime() {
        let fx = Fixture::new("list-hash");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let bytes: Vec<u8> = (0..(4 * 1024 * 1024 + 1))
            .map(|n| (n % 251) as u8)
            .collect();
        let path = fx.root.join("big.bin");
        fs::write(&path, &bytes).unwrap();

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listing.entries.len(), 1);
        let entry = &listing.entries[0];
        assert_eq!(entry.path, "big.bin");
        assert_eq!(entry.size, bytes.len() as u64);
        assert_eq!(entry.sha256, <[u8; 32]>::from(Sha256::digest(&bytes)));
        assert_eq!(
            entry.mtime,
            fs::metadata(&path).unwrap().modified().unwrap()
        );
    }

    #[test]
    fn a_tiny_walk_bound_truncates_the_listing() {
        let fx = Fixture::new("list-bound");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        for path in ["a.md", "b.md", "c.md", "d.md"] {
            fx.file(path);
        }

        let bounded = listing(&set, None, 3);
        let whole = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert!(bounded.truncated);
        assert!(bounded.entries.len() <= 2, "{:?}", listed_paths(&bounded));
        assert!(!whole.truncated);
        assert_eq!(whole.entries.len(), 4);
        assert_eq!(DEFAULT_LIST_WALK_BOUND, 100_000);
        assert_eq!(LIST_PAGE_SIZE, 1_000);
    }

    /// `hydrate` drops what it cannot read, and `list` runs it on the returned page alone:
    /// a cursor on the unreadable `b.md` resolves to `[c.md]`, where a walk that hashed as
    /// it went would have lost `b.md`, failed to find the cursor and started over at
    /// `[a.md, c.md]`.
    #[cfg(unix)]
    #[test]
    fn a_listing_hashes_only_the_page_it_returns() {
        let fx = Fixture::new("list-page-hash");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let names = ["a.md", "b.md", "c.md"];
        let files = names.map(|name| fx.file(name));
        set_mode(&files[1], 0o000);
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        let hydrated = hydrate(
            files
                .iter()
                .zip(names)
                .map(|(canonical, name)| Candidate {
                    path: name.to_string(),
                    canonical: canonical.clone(),
                    verdict: Verdict::Shared,
                })
                .collect(),
        );
        let after_b = set.list(
            &peer,
            None,
            Some(&list_cursor("b.md")),
            false,
            DEFAULT_LIST_WALK_BOUND,
        );
        let first = set.list(&peer, None, None, false, DEFAULT_LIST_WALK_BOUND);
        set_mode(&files[1], 0o644);

        assert_eq!(
            hydrated
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["a.md", "c.md"]
        );
        assert_eq!(
            hydrated[1].sha256,
            <[u8; 32]>::from(Sha256::digest(b"c.md"))
        );
        assert_eq!(listed_paths(&after_b), ["c.md"]);
        assert_eq!(after_b.entries[0].sha256, hydrated[1].sha256);
        assert_eq!(listed_paths(&first), ["a.md", "c.md"]);
        assert!(first.next.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn listing_never_follows_a_symlinked_directory() {
        let fx = Fixture::new("list-linked-dir");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        fx.link("docs/linked", "../src");

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listed_paths(&listing), ["src/x.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_is_listed_only_where_it_resolves_inside_the_root_and_an_allow() {
        let fx = Fixture::new("list-linked-file-allowed");
        let mut set = fx.load();
        set.apply(allow("src/**"), WriteScope::Global).unwrap();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        fx.link("docs/link", "../src/x.rs");
        let outside = fx._tmp.path.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        fx.link("docs/escape", "../../outside.md");
        assert_eq!(
            listed_paths(&listing(&set, None, DEFAULT_LIST_WALK_BOUND)),
            ["docs/link", "src/x.rs"]
        );

        let fx = Fixture::new("list-linked-file-unallowed");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("src/x.rs");
        fx.link("docs/link", "../src/x.rs");
        assert_eq!(
            listed_paths(&listing(&set, None, DEFAULT_LIST_WALK_BOUND)),
            Vec::<&str>::new(),
            "the alias is under docs/ but the file is not"
        );
    }

    #[test]
    fn a_name_the_grammar_refuses_is_left_out_of_the_listing() {
        let fx = Fixture::new("list-nfc");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/ok.md");
        fx.file("docs/e\u{301}.md");

        let listing = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        let paths = listed_paths(&listing);
        assert!(paths.contains(&"docs/ok.md"), "{paths:?}");
        assert!(
            paths.iter().all(|path| unicode_normalization::is_nfc(path)),
            "{paths:?}"
        );
        assert!(!paths.contains(&"docs/e\u{301}.md"), "{paths:?}");
    }

    #[test]
    fn a_prefix_keeps_only_the_paths_that_start_with_it() {
        let fx = Fixture::new("list-prefix");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        for path in ["docs/a.md", "docs/sub/b.md", "documents/c.md", "src/d.rs"] {
            fx.file(path);
        }

        assert_eq!(
            listed_paths(&listing(&set, Some("docs/"), DEFAULT_LIST_WALK_BOUND)),
            ["docs/a.md", "docs/sub/b.md"]
        );
        assert_eq!(
            listed_paths(&listing(&set, Some("doc"), DEFAULT_LIST_WALK_BOUND)),
            ["docs/a.md", "docs/sub/b.md", "documents/c.md"]
        );
        assert!(
            listing(&set, Some("../"), DEFAULT_LIST_WALK_BOUND)
                .entries
                .is_empty()
        );
    }

    #[test]
    fn a_granted_file_never_appears_in_a_listing() {
        let fx = Fixture::new("list-grant");
        let mut set = fx.load();
        set.apply(allow("docs/**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");
        fx.file("src/x.rs");
        let store = grant_store(&fx);
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &["src/x.rs".to_string()],
                None,
                DEFAULT_GRANT_USES,
                now,
            )
            .unwrap();

        assert!(matches!(
            fetch_with(&set, "src/x.rs", false, Some((&store, now))),
            Served::File(_)
        ));
        assert_eq!(
            listed_paths(&listing(&set, None, DEFAULT_LIST_WALK_BOUND)),
            ["docs/a.md"]
        );
    }

    #[test]
    fn a_poisoned_or_rootless_set_lists_nothing() {
        install_log_collector();
        let fx = Fixture::new("list-poisoned");
        fx.write(Layer::Global, "version: 1\nallow: [\n");
        fx.write(Layer::Workspace, "version: 1\nallow:\n- pattern: '**'\n");
        fx.file("docs/a.md");
        let set = fx.load();
        assert_eq!(
            listing(&set, None, DEFAULT_LIST_WALK_BOUND),
            Listing::default()
        );

        let fx = Fixture::new("list-rootless");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fs::remove_dir_all(&fx.root).unwrap();
        assert_eq!(
            listing(&set, None, DEFAULT_LIST_WALK_BOUND),
            Listing::default()
        );
        assert!(
            debug_snapshot()
                .iter()
                .any(|line| line.contains("nothing is listed")),
            "{:#?}",
            debug_snapshot()
        );
    }

    #[test]
    fn a_list_cursor_is_thirty_two_lowercase_hex_characters() {
        let cursor = list_cursor("docs/a.md");

        assert_eq!(cursor.len(), 32);
        assert!(
            cursor
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{cursor}"
        );
        assert_eq!(cursor, list_cursor("docs/a.md"));
        assert_ne!(cursor, list_cursor("docs/b.md"));
        assert!(!cursor.contains("docs"));
    }

    /// A remote client computes the same cursor, so the expected digest is worked out
    /// independently: `printf 'docs/a.md' | sha256sum`, first 32 hex characters. Any
    /// other 128-bit digest of the path fails here.
    #[test]
    fn a_list_cursor_is_the_first_half_of_the_sha256_of_the_path() {
        assert_eq!(list_cursor("docs/a.md"), "5231f8a11b65145a1b0727cb8d209819");
        assert_eq!(
            hex_lower(&Sha256::digest(b"docs/a.md")),
            "5231f8a11b65145a1b0727cb8d209819\
             e95360a5f1e17e4f757b61dbda1af3cc",
            "the literal above is the first half of this full digest"
        );
    }

    #[test]
    fn paging_resumes_after_the_cursor_and_an_unknown_cursor_starts_over() {
        let entries = || {
            ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(candidate)
                .collect::<Vec<Candidate>>()
        };
        let paths = |page: &[Candidate]| {
            page.iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>()
        };

        let (first, next) = paginate(entries(), None, 2);
        assert_eq!(paths(&first), ["a", "b"]);
        assert_eq!(next.as_deref(), Some(list_cursor("b").as_str()));

        let (second, next) = paginate(entries(), next.as_deref(), 2);
        assert_eq!(paths(&second), ["c", "d"]);
        assert_eq!(next.as_deref(), Some(list_cursor("d").as_str()));

        let (last, next) = paginate(entries(), next.as_deref(), 2);
        assert_eq!(paths(&last), ["e"]);
        assert!(next.is_none());

        let (restarted, next) = paginate(entries(), Some("not-a-cursor"), 2);
        assert_eq!(paths(&restarted), ["a", "b"]);
        assert!(next.is_some());

        let (exact, next) = paginate(entries(), Some(&list_cursor("c")), 2);
        assert_eq!(paths(&exact), ["d", "e"]);
        assert!(next.is_none(), "a page that fills exactly has no next");

        let (whole, next) = paginate(entries(), None, LIST_PAGE_SIZE);
        assert_eq!(whole.len(), 5);
        assert!(next.is_none());
    }

    #[test]
    fn a_listing_pages_through_list_with_its_own_cursor() {
        let fx = Fixture::new("list-cursor");
        let mut set = fx.load();
        set.apply(allow("**"), WriteScope::Global).unwrap();
        for path in ["a.md", "b.md", "c.md"] {
            fx.file(path);
        }
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };

        let after_a = set.list(
            &peer,
            None,
            Some(&list_cursor("a.md")),
            false,
            DEFAULT_LIST_WALK_BOUND,
        );
        let unknown = set.list(&peer, None, Some("unknown"), false, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listed_paths(&after_a), ["b.md", "c.md"]);
        assert_eq!(listed_paths(&unknown), ["a.md", "b.md", "c.md"]);
        assert!(unknown.next.is_none());
    }

    /// The share set allowing `pattern`, with a work root inside the share root and outside
    /// the cache dir, so only the work-area deny keeps a work area from a peer.
    fn work_set(fx: &Fixture, pattern: &str) -> ShareSet {
        let mut set = ShareSet::load(fx.locations().with_work_root(&fx.root.join("work")));
        set.apply(allow(pattern), WriteScope::Global).unwrap();
        set
    }

    /// `relative` in session `s` of `identity`'s area under the `work_set` work root.
    fn in_area(identity: &str, relative: &str) -> String {
        format!("work/{identity}/s/{relative}")
    }

    /// The fetch of `wire_text` once the peer holds a grant for it.
    fn granted(fx: &Fixture, set: &ShareSet, wire_text: &str) -> Served {
        let store = grant_store(fx);
        store
            .grant(
                "req",
                &fake_hash(0x2b),
                &[wire_text.to_string()],
                None,
                DEFAULT_GRANT_USES,
                now(),
            )
            .unwrap();
        fetch_with(set, wire_text, false, Some((&store, now())))
    }

    /// The first 8.3 short name Windows gives each reserved dir.
    const SHORT_NAMES: [(&str, &str); 2] =
        [(RUN_STATE_DIR, "COYOTE~1"), (RESERVED_DIRS[1], "INPUTS~1")];

    fn short_name(dir: &str) -> &'static str {
        SHORT_NAMES
            .iter()
            .find(|(reserved, _)| *reserved == dir)
            .map(|(_, short)| *short)
            .unwrap_or_else(|| panic!("list the 8.3 short name of {dir} in SHORT_NAMES"))
    }

    #[test]
    fn a_granted_artifact_in_the_requesters_own_work_area_is_served() {
        let fx = Fixture::new("work-own-area");
        let set = work_set(&fx, "docs/**");
        let path = in_area(&anyone().0, "out/result.txt");
        fx.file(&path);

        let served = granted(&fx, &set, &path);

        let Served::File(file) = served else {
            panic!("{served:?}");
        };
        assert_eq!(file.via, Via::Grant);
    }

    #[test]
    fn another_identitys_work_area_is_refused_past_an_allow_and_a_grant() {
        let fx = Fixture::new("work-other-area");
        let set = work_set(&fx, "**");
        let path = in_area(&fake_hash(0x3c), "out/result.txt");
        let canonical = fx.file(&path);
        let own = in_area(&anyone().0, "out/result.txt");
        let own_canonical = fx.file(&own);

        assert!(is_not_shared(&granted(&fx, &set, &path)));
        assert_eq!(
            rules_for_anyone(&set).verdict(&wire(&path), &canonical),
            Verdict::Protected
        );
        assert_eq!(
            set.rules(&PeerRef::unscoped(), false)
                .unwrap()
                .verdict(&wire(&own), &own_canonical),
            Verdict::Protected,
            "a peer nothing is scoped to owns no work area"
        );
    }

    /// On a case-insensitive share the work root matches under any spelling, so a peer
    /// cannot reach another identity's area by changing the case of the root's name.
    /// The root exists under its configured spelling, as it would on a case-folding host.
    #[test]
    fn another_identitys_work_area_is_refused_under_a_respelled_work_root() {
        let fx = Fixture::new("work-other-area-case");
        fs::create_dir_all(fx.root.join("work")).unwrap();
        let set = work_set(&fx, "**");
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let folded = set.rules(&peer, true).unwrap();
        let other = format!("WORK/{}/s/out/result.txt", fake_hash(0x3c));
        let other_canonical = fx.file(&other);
        let own = format!("WORK/{identity}/s/out/result.txt");
        let own_canonical = fx.file(&own);

        assert_eq!(
            folded.verdict(&wire(&other), &other_canonical),
            Verdict::Protected
        );
        assert!(is_not_shared(&fetch_with(&set, &other, true, None)));
        assert_eq!(folded.verdict(&wire(&own), &own_canonical), Verdict::Shared);
        assert!(matches!(
            fetch_with(&set, &own, true, None),
            Served::File(_)
        ));
    }

    /// A long s folds to `s` the way `names_dir` folds it, so it is no way past the root.
    #[test]
    fn another_identitys_work_area_is_refused_under_a_long_s_spelling_of_the_work_root() {
        let fx = Fixture::new("work-other-area-long-s");
        fs::create_dir_all(fx.root.join("scratch")).unwrap();
        let mut set = ShareSet::load(fx.locations().with_work_root(&fx.root.join("scratch")));
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        let other = format!("\u{17f}cratch/{}/s/out/result.txt", fake_hash(0x3c));
        let other_canonical = fx.file(&other);

        assert_eq!(
            set.rules(&peer, true)
                .unwrap()
                .verdict(&wire(&other), &other_canonical),
            Verdict::Protected
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_work_root_that_fails_to_resolve_serves_nothing() {
        let fx = Fixture::new("work-root-unresolvable");
        fx.file("blocker");
        let mut set = ShareSet::load(fx.locations().with_work_root(&fx.root.join("blocker/work")));
        set.apply(allow("**"), WriteScope::Global).unwrap();
        fx.file("docs/a.md");

        assert!(set.rules(&PeerRef::unscoped(), false).is_err());
        assert!(is_not_shared(&fetch(&set, "docs/a.md")));
    }

    #[test]
    fn run_state_is_refused_past_a_grant_inside_and_outside_the_work_root() {
        let fx = Fixture::new("work-run-state");
        let set = work_set(&fx, "**");
        let plain = fx.load();
        let outcome = format!("{RUN_STATE_DIR}/t/outcome.json");
        let outside = [
            outcome.clone(),
            format!("docs/{}/t/outcome.json", RUN_STATE_DIR.to_uppercase()),
            "docs/COYOTE~1/t/outcome.json".to_string(),
        ];
        for path in &outside {
            fx.file(path);
        }
        let own = in_area(&anyone().0, &outcome);
        fx.file(&own);

        for path in outside.iter().chain([&own]) {
            assert!(is_not_shared(&granted(&fx, &set, path)), "{path}");
        }
        for path in &outside {
            assert!(is_not_shared(&fetch(&plain, path)), "{path}");
        }
    }

    #[test]
    fn a_file_named_like_a_run_state_short_name_is_still_shared() {
        let fx = Fixture::new("work-short-named-file");
        let set = work_set(&fx, "**");
        let mut plain = fx.load();
        plain.apply(allow("**"), WriteScope::Global).unwrap();
        let path = "docs/COYOTE~1.txt";
        let canonical = fx.file(path);

        for set in [&set, &plain] {
            assert_eq!(
                rules_for_anyone(set).verdict(&wire(path), &canonical),
                Verdict::Shared
            );
        }
    }

    /// Pins `RESERVED_DIRS` to the deny: a reserved dir added there is refused here.
    #[test]
    fn every_reserved_dir_of_a_session_is_refused_in_the_requesters_own_area() {
        let fx = Fixture::new("work-reserved");
        let set = work_set(&fx, "**");
        let own = anyone().0;
        let mut refused = Vec::new();
        for dir in RESERVED_DIRS {
            for spelling in [
                dir.to_string(),
                dir.to_uppercase(),
                short_name(dir).to_string(),
            ] {
                let path = in_area(&own, &format!("{spelling}/t/x.txt"));
                fx.file(&path);
                refused.push(path);
            }
        }
        let kept = in_area(&own, "out/x.txt");
        fx.file(&kept);

        for path in &refused {
            assert!(is_not_shared(&granted(&fx, &set, path)), "{path}");
        }
        assert!(matches!(fetch(&set, &kept), Served::File(_)));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_a_shared_area_into_another_identitys_work_area_is_refused() {
        let fx = Fixture::new("work-link");
        let set = work_set(&fx, "**");
        let other = in_area(&fake_hash(0x3c), "out/result.txt");
        fx.file(&other);
        let area = fx.root.join("work").join(fake_hash(0x3c));
        fx.link("docs/peek.txt", &fx.root.join(&other).display().to_string());
        fx.link("docs/peek", &area.display().to_string());

        assert!(is_not_shared(&granted(&fx, &set, "docs/peek.txt")));
        assert!(is_not_shared(&granted(
            &fx,
            &set,
            "docs/peek/s/out/result.txt"
        )));
    }

    #[test]
    fn a_work_root_changes_no_verdict_outside_it() {
        let fx = Fixture::new("work-outside");
        let mut plain = fx.load();
        plain.apply(allow("**"), WriteScope::Global).unwrap();
        plain
            .apply(deny("src/vault/**"), WriteScope::Global)
            .unwrap();
        let with_root = ShareSet::load(fx.locations().with_work_root(&fx.root.join("work")));
        let nested = in_area(&anyone().0, &format!("out/{}/x.txt", RESERVED_DIRS[1]));
        let nested_canonical = fx.file(&nested);

        for path in [
            "docs/a.md".to_string(),
            format!("{}/t/x.txt", RESERVED_DIRS[1]),
            "src/vault/seed.txt".to_string(),
            "src/.env".to_string(),
            ".git/config".to_string(),
        ] {
            let canonical = fx.file(&path);
            assert_eq!(
                rules_for_anyone(&with_root).verdict(&wire(&path), &canonical),
                rules_for_anyone(&plain).verdict(&wire(&path), &canonical),
                "{path}"
            );
        }
        assert_eq!(
            rules_for_anyone(&with_root).verdict(&wire(&nested), &nested_canonical),
            Verdict::Shared,
            "a reserved name below the session level is an ordinary output"
        );
    }

    #[test]
    fn a_listing_shows_the_requesters_own_work_area_and_no_other() {
        let fx = Fixture::new("work-list");
        let set = work_set(&fx, "**");
        let own = in_area(&anyone().0, "out/a.txt");
        for path in [
            own.clone(),
            in_area(&fake_hash(0x3c), "out/b.txt"),
            in_area(&anyone().0, &format!("{}/t/x.txt", RESERVED_DIRS[1])),
            "docs/c.md".to_string(),
        ] {
            fx.file(&path);
        }

        let page = listing(&set, None, DEFAULT_LIST_WALK_BOUND);

        assert_eq!(listed_paths(&page), ["docs/c.md", own.as_str()]);
    }

    /// A worker's share: the share root is its work root at the default place inside the
    /// mesh cache dir, as a worker's `FetchServing` has it. The grant store lives in the
    /// same cache dir.
    fn artifact_fixture(tag: &str) -> (Fixture, PathBuf) {
        let tmp = TempDir::new(tag);
        let cache_dir = tmp.path.join("cache");
        let config_dir = tmp.path.join("config");
        let root = mesh_cache_dir(&cache_dir).join("work");
        (Fixture::at(tmp, config_dir, root), cache_dir)
    }

    fn artifact_set(fx: &Fixture, locations: ShareLocations) -> ShareSet {
        let mut set = ShareSet::load(locations.with_work_root(&fx.root).serving_work_artifacts());
        set.apply(allow("**"), WriteScope::Global).unwrap();
        set
    }

    fn artifact_rules(set: &ShareSet, case_insensitive: bool) -> ShareRules {
        let (identity, destination) = anyone();
        let peer = PeerRef {
            identity: &identity,
            destination: &destination,
        };
        set.rules(&peer, case_insensitive).unwrap()
    }

    /// `relative` in session `s` of `identity`'s area, from a share root that is the work
    /// root itself.
    fn artifact(identity: &str, relative: &str) -> String {
        format!("{identity}/s/{relative}")
    }

    #[test]
    fn a_grant_serves_the_requesters_own_artifact_from_a_work_root_inside_the_cache() {
        let (fx, cache_dir) = artifact_fixture("artifact-granted");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let path = artifact(&anyone().0, "out/result.txt");
        let canonical = fx.file(&path);

        let served = granted(&fx, &set, &path);

        let Served::File(file) = served else {
            panic!("{served:?}");
        };
        assert_eq!(file.via, Via::Grant);
        assert_eq!(
            artifact_rules(&set, false).verdict(&wire(&path), &canonical),
            Verdict::NotAllowed
        );
    }

    #[test]
    fn an_allow_alone_serves_nothing_from_a_work_root_inside_the_cache() {
        let (fx, cache_dir) = artifact_fixture("artifact-allowed");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let path = artifact(&anyone().0, "out/result.txt");
        fx.file(&path);

        assert!(is_not_shared(&fetch(&set, &path)));
        assert!(listed_paths(&listing(&set, None, DEFAULT_LIST_WALK_BOUND)).is_empty());
    }

    #[test]
    fn the_work_roots_own_files_and_other_areas_stay_protected_past_a_grant() {
        let (fx, cache_dir) = artifact_fixture("artifact-closed");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let own = anyone().0;
        let mut closed = vec![
            "queue.json".to_string(),
            "queue.lock".to_string(),
            "artifacts.json".to_string(),
            "artifacts.lock".to_string(),
            "sessions.json".to_string(),
            artifact(&fake_hash(0x3c), "out/result.txt"),
        ];
        closed.extend(
            RESERVED_DIRS
                .iter()
                .map(|dir| artifact(&own, &format!("{dir}/t/x.txt"))),
        );

        for path in &closed {
            let canonical = fx.file(path);
            assert_eq!(
                artifact_rules(&set, false).verdict(&wire(path), &canonical),
                Verdict::Protected,
                "{path}"
            );
            assert!(is_not_shared(&granted(&fx, &set, path)), "{path}");
        }
    }

    /// Grants name exact files, so one on a directory reaches nothing below it: not the
    /// reserved dirs of the requester's own session, and not even a plain artifact. The
    /// work root's top level is the share root, which no grant can name at all.
    #[test]
    fn a_grant_on_a_parent_dir_reaches_nothing_under_the_work_root() {
        let (fx, cache_dir) = artifact_fixture("artifact-parent-grant");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let own = anyone().0;
        let store = grant_store(&fx);
        let session = format!("{own}/s");
        let mut cases: Vec<(String, String)> = RESERVED_DIRS
            .iter()
            .flat_map(|dir| {
                let path = artifact(&own, &format!("{dir}/t/x.txt"));
                [
                    (session.clone(), path.clone()),
                    (own.clone(), path.clone()),
                    (artifact(&own, dir), path),
                ]
            })
            .collect();
        cases.push((artifact(&own, "out"), artifact(&own, "out/result.txt")));
        assert!(
            store
                .grant("req", &anyone().1, &[".".to_string()], None, 1, now())
                .is_err()
        );

        for (grant, path) in &cases {
            fx.file(path);
            store
                .grant(
                    "req",
                    &anyone().1,
                    std::slice::from_ref(grant),
                    None,
                    DEFAULT_GRANT_USES,
                    now(),
                )
                .unwrap();

            assert!(
                is_not_shared(&fetch_with(&set, path, false, Some((&store, now())))),
                "a grant on {grant} served {path}"
            );
        }
    }

    #[test]
    fn a_work_root_share_that_does_not_serve_work_artifacts_serves_no_grant() {
        let (fx, cache_dir) = artifact_fixture("artifact-not-worker");
        let mut set = ShareSet::load(
            fx.locations()
                .with_cache_dir(&cache_dir)
                .with_work_root(&fx.root),
        );
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let path = artifact(&anyone().0, "out/result.txt");
        let canonical = fx.file(&path);

        assert_eq!(
            artifact_rules(&set, false).verdict(&wire(&path), &canonical),
            Verdict::Protected
        );
        assert!(is_not_shared(&granted(&fx, &set, &path)));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_from_the_requesters_own_area_out_to_the_cache_or_config_is_refused() {
        let (fx, cache_dir) = artifact_fixture("artifact-link");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let mesh = mesh_cache_dir(&cache_dir);
        let own = anyone().0;
        let targets = [
            mesh.join("pending-x.jsonl"),
            mesh.join("work-state/f"),
            fx.config_dir.join("config.yaml"),
        ];
        for (index, target) in targets.iter().enumerate() {
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, "secret").unwrap();
            let path = artifact(&own, &format!("out/link-{index}"));
            let canonical = fx.link(&path, &target.display().to_string());

            assert_eq!(
                artifact_rules(&set, false).verdict(&wire(&path), &canonical),
                Verdict::Protected,
                "{path}"
            );
            assert!(is_not_shared(&granted(&fx, &set, &path)), "{path}");
        }
    }

    #[test]
    fn a_share_root_below_the_work_root_inside_the_cache_stays_protected() {
        let tmp = TempDir::new("artifact-session-root");
        let cache_dir = tmp.path.join("cache");
        let config_dir = tmp.path.join("config");
        let work_root = mesh_cache_dir(&cache_dir).join("work");
        let session = work_root.join(anyone().0).join("s");
        let fx = Fixture::at(tmp, config_dir, session);
        let mut set = ShareSet::load(
            fx.locations()
                .with_cache_dir(&cache_dir)
                .with_work_root(&work_root)
                .serving_work_artifacts(),
        );
        set.apply(allow("**"), WriteScope::Global).unwrap();
        let path = "out/result.txt";
        let canonical = fx.file(path);

        assert_eq!(
            artifact_rules(&set, false).verdict(&wire(path), &canonical),
            Verdict::Protected
        );
        assert!(is_not_shared(&granted(&fx, &set, path)));
    }

    #[test]
    fn a_work_root_at_the_mesh_cache_dir_itself_stays_protected() {
        let tmp = TempDir::new("artifact-cache-root");
        let cache_dir = tmp.path.join("cache");
        let config_dir = tmp.path.join("config");
        let fx = Fixture::at(tmp, config_dir, mesh_cache_dir(&cache_dir));
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let path = artifact(&anyone().0, "out/result.txt");
        let canonical = fx.file(&path);

        assert_eq!(
            artifact_rules(&set, false).verdict(&wire(&path), &canonical),
            Verdict::Protected
        );
        assert!(is_not_shared(&granted(&fx, &set, &path)));
    }

    #[test]
    fn a_protected_dir_inside_or_around_the_work_root_holds_under_the_cache_exception() {
        let (fx, cache_dir) = artifact_fixture("artifact-protected");
        let own = anyone().0;
        let in_inbox = artifact(&own, "inbox/a.md");
        let in_inbox_canonical = fx.file(&in_inbox);
        let kept = artifact(&own, "out/result.txt");
        let kept_canonical = fx.file(&kept);
        let inside = artifact_set(
            &fx,
            fx.locations()
                .with_cache_dir(&cache_dir)
                .with_protected(&fx.root.join(&own).join("s/inbox")),
        );
        let around = artifact_set(
            &fx,
            fx.locations()
                .with_cache_dir(&cache_dir)
                .with_protected(&mesh_cache_dir(&cache_dir)),
        );

        assert_eq!(
            artifact_rules(&inside, false).verdict(&wire(&in_inbox), &in_inbox_canonical),
            Verdict::Protected
        );
        assert!(is_not_shared(&granted(&fx, &inside, &in_inbox)));
        assert!(matches!(granted(&fx, &inside, &kept), Served::File(_)));
        assert_eq!(
            artifact_rules(&around, false).verdict(&wire(&kept), &kept_canonical),
            Verdict::Protected,
            "a dir configured at the cache dir's own path is no cache dir to lift"
        );
        assert!(is_not_shared(&granted(&fx, &around, &kept)));
    }

    #[test]
    fn a_respelled_identity_reaches_no_artifact_under_a_work_root_inside_the_cache() {
        let (fx, cache_dir) = artifact_fixture("artifact-respelled");
        let set = artifact_set(&fx, fx.locations().with_cache_dir(&cache_dir));
        let path = artifact(&anyone().0.to_uppercase(), "out/result.txt");
        let canonical = fx.file(&path);

        assert_eq!(
            artifact_rules(&set, true).verdict(&wire(&path), &canonical),
            Verdict::Protected
        );
    }
}
