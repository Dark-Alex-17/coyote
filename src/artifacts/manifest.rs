//! An artifact's manifest: the JSON naming its id, version, title, kind and files.
//! `CheckedManifest::check` is the one gate a manifest passes, whether the owner wrote it
//! or a peer sent it, and the same rules apply to both; where it came from only changes
//! how a refusal reads.

use super::limits::{BUNDLE_MAX, FILE_MAX, LANGUAGE_MAX, MAX_FILES, NAME_MAX, TITLE_MAX};
use super::{ArtifactId, ContentRule, Kind, clean_title, hex_lower};
use crate::utils::is_windows_reserved_name;
use anyhow::{Result, bail};
use log::debug;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;

pub(crate) const MANIFEST_FORMAT: u32 = 1;

/// A manifest as it sits in JSON. `id` and `kind` stay strings so a bad id or an unknown
/// kind reaches `check` and is refused by its rule rather than by serde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawManifest {
    pub(crate) format: u32,
    pub(crate) id: String,
    pub(crate) version: u32,
    pub(crate) title: String,
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) language: Option<String>,
    pub(crate) entry: String,
    pub(crate) files: Vec<RawFile>,
    /// RFC 3339.
    pub(crate) created: String,
    /// RFC 3339.
    pub(crate) updated: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawFile {
    pub(crate) name: String,
    pub(crate) size: u64,
    /// 64 lowercase hex digits.
    pub(crate) sha256: String,
}

/// Where a manifest came from, for the wording of a refusal only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Origin {
    Local,
    /// `dest` is the peer's hex destination.
    Peer {
        dest: String,
    },
}

/// The manifest rule a refusal names, in the order `check` tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestRule {
    Format,
    Id,
    Version,
    UnknownKind,
    EmptyTitle,
    Title,
    Language,
    LanguageName,
    Timestamp,
    TooManyFiles,
    FileName,
    DuplicateName,
    Sha256,
    FileTooLarge,
    BundleTooLarge,
    FileCount,
    Extension,
    Entry,
    EntryPage,
    Content(ContentRule),
}

impl fmt::Display for ManifestRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MIB: u64 = 1024 * 1024;
        match self {
            Self::Format => write!(f, "the manifest format must be {MANIFEST_FORMAT}"),
            Self::Id => write!(f, "the id must be 16 lowercase hex digits"),
            Self::Version => write!(f, "the version must be 1 or more"),
            Self::UnknownKind => {
                let kinds: Vec<&str> = Kind::ALL.iter().map(|kind| kind.as_str()).collect();
                write!(f, "the kind must be one of {}", kinds.join(", "))
            }
            Self::EmptyTitle => write!(f, "the title must not be empty"),
            Self::Title => write!(
                f,
                "the title must be at most {TITLE_MAX} characters with no control, escape or invisible characters and no surrounding spaces"
            ),
            Self::Language => write!(f, "only a code artifact may name a language"),
            Self::LanguageName => write!(
                f,
                "the language must be 1 to {LANGUAGE_MAX} characters from a-z 0-9 + # . _ -"
            ),
            Self::Timestamp => write!(f, "the created and updated times must be RFC 3339"),
            Self::TooManyFiles => write!(f, "an artifact may list at most {MAX_FILES} files"),
            Self::FileName => write!(
                f,
                "a file name must be 1 to {NAME_MAX} letters, digits, '.', '_' or '-', start with a letter or digit, not end with '.', hold no '..' and not be a reserved Windows name"
            ),
            Self::DuplicateName => write!(f, "no two file names may differ only in case"),
            Self::Sha256 => write!(f, "each file's sha256 must be 64 lowercase hex digits"),
            Self::FileTooLarge => write!(f, "each file must be at most {} MiB", FILE_MAX / MIB),
            Self::BundleTooLarge => {
                write!(f, "the files must total at most {} MiB", BUNDLE_MAX / MIB)
            }
            Self::FileCount => write!(f, "only an html artifact may have more than one file"),
            Self::Extension => write!(
                f,
                "markdown must be one .md file, svg one .svg file, and html files must be pages, styles, scripts, JSON, images, fonts or text"
            ),
            Self::Entry => write!(f, "the entry must be one of the listed files"),
            Self::EntryPage => write!(f, "an html artifact's entry must be an .html or .htm file"),
            Self::Content(rule) => write!(f, "{rule}"),
        }
    }
}

impl std::error::Error for ManifestRule {}

impl ManifestRule {
    pub(crate) fn with_origin(self, origin: Origin) -> ManifestError {
        ManifestError { rule: self, origin }
    }
}

/// A refused manifest: the rule it broke, worded for where it came from. This is the
/// only place refusal wording is built, so callers reporting a `ManifestRule` wrap it here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestError {
    pub(crate) rule: ManifestRule,
    pub(crate) origin: Origin,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.origin {
            Origin::Local => write!(f, "This artifact's manifest is invalid: {}.", self.rule),
            Origin::Peer { dest } => write!(
                f,
                "The artifact manifest from peer {dest} is invalid: {}.",
                self.rule
            ),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A manifest that has passed every rule. Its fields are private so none can be changed
/// without passing `check` again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedManifest {
    id: ArtifactId,
    version: u32,
    title: String,
    kind: Kind,
    language: Option<String>,
    entry: String,
    files: Vec<RawFile>,
    created: String,
    updated: String,
}

pub(crate) fn is_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= NAME_MAX
        && first.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.contains("..")
        && !name.ends_with('.')
        && !is_windows_reserved_name(name)
}

fn is_language_name(text: &str) -> bool {
    (1..=LANGUAGE_MAX).contains(&text.len())
        && text.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'+' | b'#' | b'.' | b'_' | b'-')
        })
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_rfc3339(text: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(text).is_ok()
}

impl CheckedManifest {
    /// Tries the rules in `ManifestRule` order and refuses with the first one `raw` breaks.
    /// Identity and title come first, then the file list as a whole, each file on its own,
    /// the totals, and last the rules that depend on the kind. `origin` never changes
    /// which rule fires; it only words the logged refusal.
    pub(crate) fn check(raw: RawManifest, origin: &Origin) -> Result<Self, ManifestRule> {
        Self::check_rules(raw).inspect_err(|&rule| {
            let error = ManifestError {
                rule,
                origin: origin.clone(),
            };
            debug!("{error}");
        })
    }

    fn check_rules(raw: RawManifest) -> Result<Self, ManifestRule> {
        if raw.format != MANIFEST_FORMAT {
            return Err(ManifestRule::Format);
        }
        let id = ArtifactId::parse(&raw.id)?;
        if raw.version == 0 {
            return Err(ManifestRule::Version);
        }
        let kind = Kind::parse(&raw.kind).ok_or(ManifestRule::UnknownKind)?;
        let title = clean_title(&raw.title)?;
        if raw.language.is_some() && kind != Kind::Code {
            return Err(ManifestRule::Language);
        }
        if raw
            .language
            .as_deref()
            .is_some_and(|name| !is_language_name(name))
        {
            return Err(ManifestRule::LanguageName);
        }
        if !is_rfc3339(&raw.created) || !is_rfc3339(&raw.updated) {
            return Err(ManifestRule::Timestamp);
        }
        if raw.files.len() > MAX_FILES {
            return Err(ManifestRule::TooManyFiles);
        }
        let mut seen = HashSet::new();
        let mut total: u64 = 0;
        for file in &raw.files {
            if !is_name(&file.name) {
                return Err(ManifestRule::FileName);
            }
            if !seen.insert(file.name.to_ascii_lowercase()) {
                return Err(ManifestRule::DuplicateName);
            }
            if !is_sha256(&file.sha256) {
                return Err(ManifestRule::Sha256);
            }
            if file.size > FILE_MAX {
                return Err(ManifestRule::FileTooLarge);
            }
            total += file.size;
        }
        if total > BUNDLE_MAX {
            return Err(ManifestRule::BundleTooLarge);
        }
        let rule = kind.extension_rule();
        if raw.files.len() > rule.max_files() {
            return Err(ManifestRule::FileCount);
        }
        if !raw.files.iter().all(|file| rule.allows_file(&file.name)) {
            return Err(ManifestRule::Extension);
        }
        if !raw.files.iter().any(|file| file.name == raw.entry) {
            return Err(ManifestRule::Entry);
        }
        if !rule.allows_entry(&raw.entry) {
            return Err(ManifestRule::EntryPage);
        }
        Ok(Self {
            id,
            version: raw.version,
            title,
            kind,
            language: raw.language,
            entry: raw.entry,
            files: raw.files,
            created: raw.created,
            updated: raw.updated,
        })
    }

    pub(crate) fn id(&self) -> &ArtifactId {
        &self.id
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    pub(crate) fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    pub(crate) fn entry(&self) -> &str {
        &self.entry
    }

    pub(crate) fn files(&self) -> &[RawFile] {
        &self.files
    }

    pub(crate) fn created(&self) -> &str {
        &self.created
    }

    pub(crate) fn updated(&self) -> &str {
        &self.updated
    }

    /// The manifest as a writer serialises it; `check` accepts it back unchanged.
    pub(crate) fn to_raw(&self) -> RawManifest {
        RawManifest {
            format: MANIFEST_FORMAT,
            id: self.id.to_string(),
            version: self.version,
            title: self.title.clone(),
            kind: self.kind.as_str().to_string(),
            language: self.language.clone(),
            entry: self.entry.clone(),
            files: self.files.clone(),
            created: self.created.clone(),
            updated: self.updated.clone(),
        }
    }
}

/// A checked manifest together with file bytes whose sizes and hashes match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedArtifact {
    manifest: CheckedManifest,
    files: Vec<Vec<u8>>,
}

impl VerifiedArtifact {
    /// `files` holds each file's bytes in manifest order.
    pub(crate) fn verify(manifest: CheckedManifest, files: Vec<Vec<u8>>) -> Result<Self> {
        if files.len() != manifest.files.len() {
            bail!(
                "The artifact lists {} files but {} arrived.",
                manifest.files.len(),
                files.len()
            );
        }
        for (listed, bytes) in manifest.files.iter().zip(&files) {
            verify_bytes(listed, bytes)?;
        }
        Ok(Self { manifest, files })
    }

    pub(crate) fn manifest(&self) -> &CheckedManifest {
        &self.manifest
    }

    pub(crate) fn kind(&self) -> Kind {
        self.manifest.kind
    }

    pub(crate) fn file(&self, name: &str) -> Option<&[u8]> {
        let index = self
            .manifest
            .files
            .iter()
            .position(|file| file.name == name)?;
        Some(&self.files[index])
    }

    /// Each listed file with its bytes, in manifest order.
    pub(crate) fn files(&self) -> impl Iterator<Item = (&RawFile, &[u8])> {
        self.manifest
            .files
            .iter()
            .zip(self.files.iter().map(Vec::as_slice))
    }
}

fn verify_bytes(listed: &RawFile, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 != listed.size {
        bail!(
            "The artifact file '{}' is {} bytes, not the {} its manifest lists.",
            listed.name,
            bytes.len(),
            listed.size
        );
    }
    if hex_lower(&Sha256::digest(bytes)) != listed.sha256 {
        bail!(
            "The artifact file '{}' does not match its manifest's sha256.",
            listed.name
        );
    }
    Ok(())
}

/// One file of a checked manifest together with bytes whose size and hash match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedFile {
    manifest: CheckedManifest,
    index: usize,
    bytes: Vec<u8>,
}

impl VerifiedFile {
    pub(crate) fn verify(manifest: CheckedManifest, name: &str, bytes: Vec<u8>) -> Result<Self> {
        let Some(index) = manifest.files.iter().position(|file| file.name == name) else {
            bail!("The artifact lists no file named '{name}'.");
        };
        verify_bytes(&manifest.files[index], &bytes)?;
        Ok(Self {
            manifest,
            index,
            bytes,
        })
    }

    pub(crate) fn manifest(&self) -> &CheckedManifest {
        &self.manifest
    }

    pub(crate) fn name(&self) -> &str {
        &self.manifest.files[self.index].name
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.manifest.files[self.index].sha256
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef";
    const TIME: &str = "2025-01-02T03:04:05Z";

    fn file(name: &str, bytes: &[u8]) -> RawFile {
        RawFile {
            name: name.to_string(),
            size: bytes.len() as u64,
            sha256: hex_lower(&Sha256::digest(bytes)),
        }
    }

    fn raw(kind: &str, names: &[&str]) -> RawManifest {
        RawManifest {
            format: MANIFEST_FORMAT,
            id: ID.to_string(),
            version: 1,
            title: "Notes".to_string(),
            kind: kind.to_string(),
            language: None,
            entry: names[0].to_string(),
            files: names.iter().map(|name| file(name, b"x")).collect(),
            created: TIME.to_string(),
            updated: TIME.to_string(),
        }
    }

    fn markdown() -> RawManifest {
        raw("markdown", &["notes.md"])
    }

    fn html() -> RawManifest {
        raw("html", &["index.html", "style.css"])
    }

    fn peer() -> Origin {
        Origin::Peer {
            dest: "ab".repeat(16),
        }
    }

    fn code(language: &str) -> RawManifest {
        with(raw("code", &["main.rs"]), |m| {
            m.language = Some(language.to_string())
        })
    }

    #[test]
    fn a_valid_manifest_of_every_kind_is_accepted() {
        let mut code = raw("code", &["main.rs"]);
        code.language = Some("rust".to_string());
        for (manifest, kind) in [
            (markdown(), Kind::Markdown),
            (code, Kind::Code),
            (html(), Kind::Html),
            (raw("svg", &["chart.svg"]), Kind::Svg),
        ] {
            let checked = CheckedManifest::check(manifest.clone(), &Origin::Local).unwrap();
            assert_eq!(checked.kind(), kind);
            assert_eq!(checked.id().as_str(), ID);
            assert_eq!(checked.version(), manifest.version);
            assert_eq!(checked.title(), manifest.title);
            assert_eq!(checked.language(), manifest.language.as_deref());
            assert_eq!(checked.entry(), manifest.entry);
            assert_eq!(checked.files(), manifest.files);
            assert_eq!((checked.created(), checked.updated()), (TIME, TIME));
            assert_eq!(checked.to_raw(), manifest);
        }
    }

    #[test]
    fn a_manifest_round_trips_through_json() {
        let manifest = html();
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("language"), "{json}");
        assert_eq!(
            serde_json::from_str::<RawManifest>(&json).unwrap(),
            manifest
        );
    }

    #[test]
    fn an_unknown_field_is_refused_by_serde() {
        let mut value = serde_json::to_value(markdown()).unwrap();
        value["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<RawManifest>(value.clone()).is_err());
        value.as_object_mut().unwrap().remove("extra");
        value["files"][0]["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<RawManifest>(value).is_err());
    }

    fn with(base: RawManifest, change: impl FnOnce(&mut RawManifest)) -> RawManifest {
        let mut manifest = base;
        change(&mut manifest);
        manifest
    }

    fn named(base: RawManifest, name: &str) -> RawManifest {
        with(base, |m| {
            m.files[0].name = name.to_string();
            m.entry = name.to_string();
        })
    }

    fn refusals() -> Vec<(&'static str, RawManifest, ManifestRule)> {
        let many: Vec<String> = (0..=MAX_FILES).map(|n| format!("f{n}.html")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        vec![
            (
                "format",
                with(markdown(), |m| m.format = 2),
                ManifestRule::Format,
            ),
            (
                "bad id",
                with(markdown(), |m| m.id = "XYZ".into()),
                ManifestRule::Id,
            ),
            (
                "version 0",
                with(markdown(), |m| m.version = 0),
                ManifestRule::Version,
            ),
            (
                "mermaid",
                raw("mermaid", &["a.mmd"]),
                ManifestRule::UnknownKind,
            ),
            ("a2ui", raw("a2ui", &["a.json"]), ManifestRule::UnknownKind),
            (
                "empty title",
                with(markdown(), |m| m.title = " ".into()),
                ManifestRule::EmptyTitle,
            ),
            (
                "esc title",
                with(markdown(), |m| m.title = "a\u{1b}[2Jb".into()),
                ManifestRule::Title,
            ),
            (
                "bel title",
                with(markdown(), |m| m.title = "a\u{7}b".into()),
                ManifestRule::Title,
            ),
            (
                "cr title",
                with(markdown(), |m| m.title = "a\rb".into()),
                ManifestRule::Title,
            ),
            (
                "rlo title",
                with(markdown(), |m| m.title = "a\u{202E}b".into()),
                ManifestRule::Title,
            ),
            (
                "long title",
                with(markdown(), |m| m.title = "a".repeat(121)),
                ManifestRule::Title,
            ),
            (
                "language",
                with(markdown(), |m| m.language = Some("rust".into())),
                ManifestRule::Language,
            ),
            (
                "esc language",
                code("ru\u{1b}st"),
                ManifestRule::LanguageName,
            ),
            (
                "upper-case language",
                code("Rust"),
                ManifestRule::LanguageName,
            ),
            (
                "long language",
                code(&"a".repeat(33)),
                ManifestRule::LanguageName,
            ),
            ("empty language", code(""), ManifestRule::LanguageName),
            (
                "timestamp",
                with(markdown(), |m| m.updated = "yesterday".into()),
                ManifestRule::Timestamp,
            ),
            ("65 files", raw("html", &many), ManifestRule::TooManyFiles),
            ("slash", named(markdown(), "a/b.md"), ManifestRule::FileName),
            (
                "dot dot",
                named(markdown(), "a..md"),
                ManifestRule::FileName,
            ),
            (
                "leading dot",
                named(markdown(), ".a.md"),
                ManifestRule::FileName,
            ),
            (
                "leading dash",
                named(markdown(), "-a.md"),
                ManifestRule::FileName,
            ),
            (
                "leading space",
                named(markdown(), " a.md"),
                ManifestRule::FileName,
            ),
            ("nul", named(markdown(), "a\0.md"), ManifestRule::FileName),
            (
                "long name",
                named(markdown(), &format!("{}.md", "a".repeat(62))),
                ManifestRule::FileName,
            ),
            ("empty name", named(markdown(), ""), ManifestRule::FileName),
            (
                "reserved",
                named(markdown(), "con.md"),
                ManifestRule::FileName,
            ),
            (
                "case twins",
                raw("html", &["index.html", "INDEX.html"]),
                ManifestRule::DuplicateName,
            ),
            (
                "bad sha256",
                with(markdown(), |m| m.files[0].sha256 = "AB".repeat(32)),
                ManifestRule::Sha256,
            ),
            (
                "big file",
                with(markdown(), |m| m.files[0].size = FILE_MAX + 1),
                ManifestRule::FileTooLarge,
            ),
            (
                "big bundle",
                with(
                    raw("html", &["a.html", "b.css", "c.js", "d.txt", "e.png"]),
                    |m| m.files.iter_mut().for_each(|f| f.size = FILE_MAX),
                ),
                ManifestRule::BundleTooLarge,
            ),
            (
                "two markdown files",
                raw("markdown", &["a.md", "b.md"]),
                ManifestRule::FileCount,
            ),
            (
                "markdown extension",
                named(markdown(), "notes.txt"),
                ManifestRule::Extension,
            ),
            (
                "svg extension",
                raw("svg", &["chart.png"]),
                ManifestRule::Extension,
            ),
            (
                "html extension",
                raw("html", &["index.html", "run.exe"]),
                ManifestRule::Extension,
            ),
            (
                "entry",
                with(markdown(), |m| m.entry = "other.md".into()),
                ManifestRule::Entry,
            ),
            (
                "no files",
                with(markdown(), |m| m.files.clear()),
                ManifestRule::Entry,
            ),
            (
                "entry page",
                with(html(), |m| m.entry = "style.css".into()),
                ManifestRule::EntryPage,
            ),
        ]
    }

    #[test]
    fn each_broken_rule_is_refused_by_its_own_rule_from_either_origin() {
        for (case, manifest, rule) in refusals() {
            let local = CheckedManifest::check(manifest.clone(), &Origin::Local).unwrap_err();
            let remote = CheckedManifest::check(manifest, &peer()).unwrap_err();
            assert_eq!(local, rule, "{case} from the local store");
            assert_eq!(remote, rule, "{case} from a peer");
        }
    }

    #[test]
    fn common_language_names_are_accepted_from_either_origin() {
        let longest = "a".repeat(32);
        for language in ["rust", "c++", "c#", "objective-c", longest.as_str()] {
            for origin in [Origin::Local, peer()] {
                let checked = CheckedManifest::check(code(language), &origin).unwrap();
                assert_eq!(checked.language(), Some(language), "{origin:?}");
            }
        }
    }

    #[test]
    fn the_origin_changes_only_the_wording() {
        let local = ManifestError {
            rule: ManifestRule::Entry,
            origin: Origin::Local,
        };
        let remote = ManifestError {
            rule: ManifestRule::Entry,
            origin: peer(),
        };
        assert_ne!(local.to_string(), remote.to_string());
        assert!(local.to_string().contains(&ManifestRule::Entry.to_string()));
    }

    #[test]
    fn a_name_at_the_length_cap_is_accepted() {
        let name = format!("{}.md", "a".repeat(NAME_MAX - 3));
        assert!(CheckedManifest::check(named(markdown(), &name), &Origin::Local).is_ok());
    }

    #[test]
    fn a_bundle_at_the_total_cap_is_accepted() {
        let manifest = with(raw("html", &["a.html", "b.css", "c.js", "d.txt"]), |m| {
            m.files.iter_mut().for_each(|f| f.size = FILE_MAX)
        });
        assert!(CheckedManifest::check(manifest, &Origin::Local).is_ok());
    }

    #[test]
    fn the_refusal_names_the_rule_and_where_the_manifest_came_from() {
        let rule =
            CheckedManifest::check(with(markdown(), |m| m.version = 0), &peer()).unwrap_err();
        let error = ManifestError {
            rule,
            origin: peer(),
        };
        let text = error.to_string();
        assert!(text.contains(&"ab".repeat(16)), "{text}");
        assert!(text.contains(&ManifestRule::Version.to_string()), "{text}");
    }

    #[test]
    fn rule_wording_is_drawn_from_the_kinds_and_limits() {
        let kinds = ManifestRule::UnknownKind.to_string();
        for kind in Kind::ALL {
            assert!(kinds.contains(kind.as_str()), "{kinds}");
        }
        let title = ManifestRule::Title.to_string();
        assert!(title.contains(&TITLE_MAX.to_string()), "{title}");
    }

    fn checked_with(bytes: &[u8]) -> CheckedManifest {
        let manifest = with(markdown(), |m| m.files = vec![file("notes.md", bytes)]);
        CheckedManifest::check(manifest, &Origin::Local).unwrap()
    }

    #[test]
    fn matching_bytes_verify() {
        let checked = checked_with(b"# Hi");
        let artifact = VerifiedArtifact::verify(checked.clone(), vec![b"# Hi".to_vec()]).unwrap();
        assert_eq!(artifact.manifest(), &checked);
        assert_eq!(artifact.file("notes.md"), Some(&b"# Hi"[..]));
        assert_eq!(artifact.file("other.md"), None);
        assert_eq!(artifact.kind(), Kind::Markdown);
        assert_eq!(artifact.files().count(), 1);
    }

    #[test]
    fn a_size_mismatch_is_refused() {
        let error =
            VerifiedArtifact::verify(checked_with(b"# Hi"), vec![b"# Hi!".to_vec()]).unwrap_err();
        assert!(error.to_string().contains("bytes"), "{error}");
    }

    #[test]
    fn a_sha256_mismatch_is_refused() {
        let error =
            VerifiedArtifact::verify(checked_with(b"# Hi"), vec![b"# Ho".to_vec()]).unwrap_err();
        assert!(error.to_string().contains("sha256"), "{error}");
    }

    #[test]
    fn a_missing_file_is_refused() {
        assert!(VerifiedArtifact::verify(checked_with(b"# Hi"), Vec::new()).is_err());
    }

    #[test]
    fn a_single_file_verifies_against_its_listing() {
        let checked = checked_with(b"# Hi");
        let file = VerifiedFile::verify(checked.clone(), "notes.md", b"# Hi".to_vec()).unwrap();
        assert_eq!(file.manifest(), &checked);
        assert_eq!((file.name(), file.bytes()), ("notes.md", &b"# Hi"[..]));
        assert_eq!(file.sha256(), checked.files()[0].sha256);
        for (name, bytes) in [
            ("notes.md", &b"# Ho"[..]),
            ("notes.md", b"# Hi!"),
            ("other.md", b"# Hi"),
        ] {
            assert!(
                VerifiedFile::verify(checked.clone(), name, bytes.to_vec()).is_err(),
                "{name}"
            );
        }
    }
}
