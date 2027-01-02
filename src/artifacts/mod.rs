//! Artifacts: titled documents the user or a model makes, kept on disk and lendable to
//! peers. This tree owns their types, limits and storage. From the mesh it uses only leaf
//! helpers and constants, never mesh types or the runtime.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "the store, viewer and mesh serving land later")
)]

pub(crate) mod a2ui;
pub(crate) mod limits;
pub(crate) mod local;
pub(crate) mod manifest;
pub(crate) mod store;
pub(crate) mod view;

use crate::mesh::text::display_text;
use limits::TITLE_MAX;
use manifest::{CheckedManifest, ManifestRule};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::SystemTime;

const ID_BYTES: usize = 8;

/// Sixteen lowercase hex digits naming one artifact on its owner's node.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct ArtifactId(String);

impl ArtifactId {
    pub(crate) fn generate() -> Self {
        let mut bytes = [0u8; ID_BYTES];
        rand::rng().fill_bytes(&mut bytes);
        Self(hex_lower(&bytes))
    }

    pub(crate) fn parse(text: &str) -> Result<Self, ManifestRule> {
        let valid = text.len() == ID_BYTES * 2
            && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if valid {
            Ok(Self(text.to_string()))
        } else {
            Err(ManifestRule::Id)
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ArtifactId {
    type Error = ManifestRule;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<ArtifactId> for String {
    fn from(id: ArtifactId) -> Self {
        id.0
    }
}

/// What an artifact is, which decides its files and how it renders. A kind is added here
/// together with its renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) enum Kind {
    Markdown,
    Code,
    Html,
    Svg,
}

/// Which files a kind allows. Extensions carry their dot and match ASCII case-insensitively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtensionRule {
    /// Exactly one file, whose name ends in this extension.
    Single(&'static str),
    /// Exactly one file under any name the file-name grammar allows.
    SingleAnyName,
    /// Up to `limits::MAX_FILES` files, each ending in one of `extensions`, and an entry
    /// that ends in one of `entry`. Each extension is paired with its MIME type.
    Bundle {
        extensions: &'static [(&'static str, &'static str)],
        entry: &'static [&'static str],
    },
}

const JAVASCRIPT: &str = "text/javascript";
const CSS: &str = "text/css";
const HTML_FILE_TYPES: &[(&str, &str)] = &[
    (".html", "text/html"),
    (".htm", "text/html"),
    (".css", CSS),
    (".js", JAVASCRIPT),
    (".mjs", JAVASCRIPT),
    (".json", "application/json"),
    (".svg", "image/svg+xml"),
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".woff", "font/woff"),
    (".woff2", "font/woff2"),
    (".txt", "text/plain"),
];
const HTML_ENTRY_EXTENSIONS: &[&str] = &[".html", ".htm"];

/// Why an entry file's bytes do not suit its kind. No kind inspects its content yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentRule {}

impl fmt::Display for ContentRule {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {}
    }
}

fn ends_with_any(name: &str, extensions: &[&str]) -> bool {
    extensions
        .iter()
        .any(|extension| ends_with_extension(name, extension))
}

fn ends_with_extension(name: &str, extension: &str) -> bool {
    name.to_ascii_lowercase().ends_with(extension)
}

impl ExtensionRule {
    pub(crate) fn max_files(self) -> usize {
        match self {
            Self::Single(_) | Self::SingleAnyName => 1,
            Self::Bundle { .. } => limits::MAX_FILES,
        }
    }

    pub(crate) fn allows_file(self, name: &str) -> bool {
        match self {
            Self::Single(extension) => ends_with_any(name, &[extension]),
            Self::SingleAnyName => true,
            Self::Bundle { .. } => self.mime_of(name).is_some(),
        }
    }

    /// The MIME type of a bundle file named `name`; single-file kinds name none.
    pub(crate) fn mime_of(self, name: &str) -> Option<&'static str> {
        match self {
            Self::Single(_) | Self::SingleAnyName => None,
            Self::Bundle { extensions, .. } => extensions
                .iter()
                .find(|(extension, _)| ends_with_extension(name, extension))
                .map(|(_, mime)| *mime),
        }
    }

    pub(crate) fn is_script(self, name: &str) -> bool {
        self.mime_of(name) == Some(JAVASCRIPT)
    }

    pub(crate) fn is_stylesheet(self, name: &str) -> bool {
        self.mime_of(name) == Some(CSS)
    }

    pub(crate) fn allows_entry(self, name: &str) -> bool {
        match self {
            Self::Single(_) | Self::SingleAnyName => true,
            Self::Bundle { entry, .. } => ends_with_any(name, entry),
        }
    }
}

impl Kind {
    pub(crate) const ALL: [Kind; 4] = [Kind::Markdown, Kind::Code, Kind::Html, Kind::Svg];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Markdown => "markdown",
            Kind::Code => "code",
            Kind::Html => "html",
            Kind::Svg => "svg",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    pub(crate) fn extension_rule(self) -> ExtensionRule {
        match self {
            Kind::Markdown => ExtensionRule::Single(".md"),
            Kind::Code => ExtensionRule::SingleAnyName,
            Kind::Html => ExtensionRule::Bundle {
                extensions: HTML_FILE_TYPES,
                entry: HTML_ENTRY_EXTENSIONS,
            },
            Kind::Svg => ExtensionRule::Single(".svg"),
        }
    }

    /// Refuses entry bytes this kind could not render.
    pub(crate) fn check_content(self, _entry: &[u8]) -> Result<(), ContentRule> {
        match self {
            Kind::Markdown | Kind::Code | Kind::Html | Kind::Svg => Ok(()),
        }
    }

    /// One ASCII character marking the kind in a terminal list.
    pub(crate) fn glyph(self) -> char {
        match self {
            Kind::Markdown => '#',
            Kind::Code => '{',
            Kind::Html => '<',
            Kind::Svg => '~',
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Markdown => "Markdown",
            Kind::Code => "Code",
            Kind::Html => "HTML",
            Kind::Svg => "SVG",
        }
    }
}

impl TryFrom<String> for Kind {
    type Error = ManifestRule;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Kind::parse(&text).ok_or(ManifestRule::UnknownKind)
    }
}

impl From<Kind> for String {
    fn from(kind: Kind) -> Self {
        kind.as_str().to_string()
    }
}

/// `title` itself when `display_text` would show it unchanged. A title is refused rather
/// than cleaned so the owner and every peer see the same words.
pub(crate) fn clean_title(title: &str) -> Result<String, ManifestRule> {
    match display_text(title, TITLE_MAX) {
        None => Err(ManifestRule::EmptyTitle),
        Some(shown) if shown != title => Err(ManifestRule::Title),
        Some(shown) => Ok(shown),
    }
}

/// The owner's own bookkeeping for an artifact it made. Timestamps are RFC 3339 text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnMeta {
    pub(crate) published: bool,
    pub(crate) created: String,
    pub(crate) updated: String,
}

/// The id, title, kind and version naming one version of an artifact. Its fields are
/// private so it holds only what `new` accepts, however it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSummary")]
pub(crate) struct Summary {
    id: ArtifactId,
    title: String,
    kind: Kind,
    version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSummary {
    id: ArtifactId,
    title: String,
    kind: Kind,
    version: u32,
}

impl Summary {
    pub(crate) fn new(
        id: ArtifactId,
        title: &str,
        kind: Kind,
        version: u32,
    ) -> Result<Self, ManifestRule> {
        if version == 0 {
            return Err(ManifestRule::Version);
        }
        let title = clean_title(title)?;
        Ok(Self {
            id,
            title,
            kind,
            version,
        })
    }

    pub(crate) fn id(&self) -> &ArtifactId {
        &self.id
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }
}

impl TryFrom<RawSummary> for Summary {
    type Error = ManifestRule;

    fn try_from(raw: RawSummary) -> Result<Self, Self::Error> {
        Self::new(raw.id, &raw.title, raw.kind, raw.version)
    }
}

impl From<&CheckedManifest> for Summary {
    fn from(manifest: &CheckedManifest) -> Self {
        Self {
            id: manifest.id().clone(),
            title: manifest.title().to_string(),
            kind: manifest.kind(),
            version: manifest.version(),
        }
    }
}

/// A peer's announcement that an artifact is available to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawOffer")]
pub(crate) struct Offer {
    #[serde(flatten)]
    summary: Summary,
    offered_at: String,
}

/// Flat rather than flattening `RawSummary`, because serde cannot refuse unknown fields
/// through a flattened struct.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOffer {
    id: ArtifactId,
    title: String,
    kind: Kind,
    version: u32,
    offered_at: String,
}

impl Offer {
    /// `offered_at` is RFC 3339 text; the store refuses an offer whose time does not parse.
    pub(crate) fn new(summary: Summary, offered_at: String) -> Self {
        Self {
            summary,
            offered_at,
        }
    }

    pub(crate) fn from_manifest(manifest: &CheckedManifest, offered_at: SystemTime) -> Self {
        let offered_at = chrono::DateTime::<chrono::Utc>::from(offered_at)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Self::new(Summary::from(manifest), offered_at)
    }

    pub(crate) fn summary(&self) -> &Summary {
        &self.summary
    }

    pub(crate) fn offered_at(&self) -> &str {
        &self.offered_at
    }
}

impl TryFrom<RawOffer> for Offer {
    type Error = ManifestRule;

    fn try_from(raw: RawOffer) -> Result<Self, Self::Error> {
        let summary = Summary::new(raw.id, &raw.title, raw.kind, raw.version)?;
        Ok(Self::new(summary, raw.offered_at))
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_id_parses_and_two_differ() {
        let first = ArtifactId::generate();
        let second = ArtifactId::generate();
        assert_eq!(ArtifactId::parse(first.as_str()), Ok(first.clone()));
        assert_eq!(first.as_str().len(), 16);
        assert_ne!(first, second);
    }

    #[test]
    fn an_id_is_exactly_sixteen_lowercase_hex_digits() {
        assert!(ArtifactId::parse("0123456789abcdef").is_ok());
        for bad in [
            "",
            "0123456789abcde",
            "0123456789abcdef0",
            "0123456789ABCDEF",
            "0123456789abcdeg",
            "../3456789abcdef",
        ] {
            assert_eq!(ArtifactId::parse(bad), Err(ManifestRule::Id), "{bad:?}");
        }
    }

    #[test]
    fn an_id_deserializes_only_through_parse() {
        let id: ArtifactId = serde_json::from_str("\"0123456789abcdef\"").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"0123456789abcdef\"");
        assert!(serde_json::from_str::<ArtifactId>("\"XYZ\"").is_err());
    }

    #[test]
    fn every_kind_parses_from_its_own_name() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.as_str()), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(serde_json::from_str::<Kind>(&json).unwrap(), kind);
        }
    }

    #[test]
    fn kinds_without_a_renderer_do_not_parse() {
        for name in ["mermaid", "a2ui", "Markdown", ""] {
            assert_eq!(Kind::parse(name), None, "{name:?}");
        }
    }

    #[test]
    fn each_kind_has_its_own_ascii_glyph_and_label() {
        let glyphs: std::collections::HashSet<char> = Kind::ALL.map(Kind::glyph).into();
        assert_eq!(glyphs.len(), Kind::ALL.len());
        assert!(glyphs.iter().all(|glyph| glyph.is_ascii_graphic()));
        assert_eq!(
            Kind::ALL.map(Kind::label),
            ["Markdown", "Code", "HTML", "SVG"]
        );
    }

    #[test]
    fn extensions_match_case_insensitively() {
        assert!(Kind::Markdown.extension_rule().allows_file("README.MD"));
        assert!(!Kind::Markdown.extension_rule().allows_file("notes.txt"));
        assert!(Kind::Svg.extension_rule().allows_file("a.Svg"));
        assert!(Kind::Code.extension_rule().allows_file("main.rs"));
        let html = Kind::Html.extension_rule();
        assert!(html.allows_file("font.WOFF2"));
        assert!(!html.allows_file("run.exe"));
        assert!(html.allows_entry("Index.HTM"));
        assert!(!html.allows_entry("style.css"));
    }

    #[test]
    fn every_bundle_extension_has_a_mime_type() {
        for kind in Kind::ALL {
            let rule = kind.extension_rule();
            let ExtensionRule::Bundle { extensions, entry } = rule else {
                assert_eq!(rule.mime_of("notes.md"), None, "{kind:?}");
                continue;
            };
            for (extension, mime) in extensions {
                assert!(!mime.is_empty(), "{extension}");
                for name in [
                    format!("a{extension}"),
                    format!("A{}", extension.to_ascii_uppercase()),
                ] {
                    assert!(rule.allows_file(&name), "{name}");
                    assert_eq!(rule.mime_of(&name), Some(*mime), "{name}");
                }
            }
            for extension in entry {
                assert!(
                    rule.mime_of(&format!("index{extension}")).is_some(),
                    "{extension}"
                );
            }
            for name in ["run.exe", "notes.md", "archive.js.gz", "noextension"] {
                assert!(!rule.allows_file(name), "{name}");
                assert_eq!(rule.mime_of(name), None, "{name}");
            }
        }
        let html = Kind::Html.extension_rule();
        assert_eq!(html.mime_of("logo.PNG"), Some("image/png"));
        assert_eq!(html.mime_of("app.mjs"), Some("text/javascript"));
        assert_eq!(html.mime_of("font.woff2"), Some("font/woff2"));
    }

    #[test]
    fn scripts_and_stylesheets_are_told_apart_by_extension() {
        let html = Kind::Html.extension_rule();
        assert!(html.is_script("app.JS") && html.is_script("app.mjs"));
        assert!(html.is_stylesheet("style.Css"));
        for name in ["logo.png", "data.json", "index.html"] {
            assert!(!html.is_script(name) && !html.is_stylesheet(name), "{name}");
        }
        assert!(!html.is_script("style.css") && !html.is_stylesheet("app.js"));
        assert!(!Kind::Code.extension_rule().is_script("app.js"));
    }

    #[test]
    fn only_html_is_a_bundle() {
        for kind in Kind::ALL {
            let expected = if kind == Kind::Html {
                limits::MAX_FILES
            } else {
                1
            };
            assert_eq!(kind.extension_rule().max_files(), expected, "{kind:?}");
        }
    }

    #[test]
    fn a_clean_title_comes_back_unchanged() {
        assert_eq!(
            clean_title("Quarterly plan"),
            Ok("Quarterly plan".to_string())
        );
        let at_cap = "a".repeat(TITLE_MAX);
        assert_eq!(clean_title(&at_cap), Ok(at_cap.clone()));
    }

    #[test]
    fn a_title_display_text_would_change_is_refused() {
        for dirty in [
            "a\u{1b}[31mb",
            "a\u{7}b",
            "a\rb",
            "a\u{202E}b",
            " padded",
            &"a".repeat(TITLE_MAX + 1),
        ] {
            assert_eq!(clean_title(dirty), Err(ManifestRule::Title), "{dirty:?}");
        }
    }

    #[test]
    fn an_empty_title_is_refused() {
        for empty in ["", "   ", "\u{200B}"] {
            assert_eq!(
                clean_title(empty),
                Err(ManifestRule::EmptyTitle),
                "{empty:?}"
            );
        }
    }

    #[test]
    fn own_meta_and_offers_round_trip_through_json() {
        let meta = OwnMeta {
            published: true,
            created: "2025-01-02T03:04:05Z".to_string(),
            updated: "2025-01-03T03:04:05Z".to_string(),
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert_eq!(serde_json::from_str::<OwnMeta>(&json).unwrap(), meta);

        let summary = Summary::new(ArtifactId::generate(), "Notes", Kind::Html, 3).unwrap();
        let offer = Offer::new(summary, "2025-01-02T03:04:05Z".to_string());
        let json = serde_json::to_string(&offer).unwrap();
        assert!(json.contains("\"kind\":\"html\""), "{json}");
        assert_eq!(serde_json::from_str::<Offer>(&json).unwrap(), offer);
        let mermaid = json.replace("\"html\"", "\"mermaid\"");
        assert!(serde_json::from_str::<Offer>(&mermaid).is_err());
    }

    #[test]
    fn every_kind_accepts_any_content() {
        for kind in Kind::ALL {
            assert_eq!(kind.check_content(b"\0\xff anything"), Ok(()), "{kind:?}");
        }
    }

    #[test]
    fn a_summary_refuses_what_a_manifest_refuses() {
        assert_eq!(ArtifactId::parse("../x"), Err(ManifestRule::Id));
        let id = ArtifactId::generate();
        let summary =
            |title: &str, version: u32| Summary::new(id.clone(), title, Kind::Code, version);
        assert_eq!(summary("a\u{1b}[2Jb", 1), Err(ManifestRule::Title));
        assert_eq!(summary(" padded", 1), Err(ManifestRule::Title));
        assert_eq!(summary("Notes", 0), Err(ManifestRule::Version));
        let made = summary("Notes", 2).unwrap();
        assert_eq!(
            (made.id(), made.title(), made.kind(), made.version()),
            (&id, "Notes", Kind::Code, 2)
        );
    }

    #[test]
    fn a_summary_deserializes_only_through_new() {
        let good = r#"{"id":"0123456789abcdef","title":"Notes","kind":"markdown","version":1}"#;
        let summary: Summary = serde_json::from_str(good).unwrap();
        assert_eq!(serde_json::to_string(&summary).unwrap(), good);
        for bad in [
            good.replace("0123456789abcdef", "../x"),
            good.replace("\"Notes\"", "\" padded\""),
            good.replace("\"Notes\"", "\"a\\u001b[2Jb\""),
            good.replace("\"version\":1", "\"version\":0"),
            good.replace("\"version\":1", "\"version\":1,\"extra\":1"),
        ] {
            assert!(serde_json::from_str::<Summary>(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_summary_from_a_manifest_carries_its_fields() {
        let raw = manifest::RawManifest {
            format: manifest::MANIFEST_FORMAT,
            id: "0123456789abcdef".to_string(),
            version: 4,
            title: "Notes".to_string(),
            kind: "markdown".to_string(),
            language: None,
            entry: "notes.md".to_string(),
            files: vec![manifest::RawFile {
                name: "notes.md".to_string(),
                size: 1,
                sha256: "0".repeat(64),
            }],
            created: "2025-01-02T03:04:05Z".to_string(),
            updated: "2025-01-02T03:04:05Z".to_string(),
        };
        let checked = CheckedManifest::check(raw, &manifest::Origin::Local).unwrap();
        let summary = Summary::from(&checked);
        assert_eq!(summary.id(), checked.id());
        assert_eq!(summary.title(), checked.title());
        assert_eq!(summary.kind(), checked.kind());
        assert_eq!(summary.version(), checked.version());
    }
}
