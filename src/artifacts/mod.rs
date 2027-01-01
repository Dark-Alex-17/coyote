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
use manifest::ManifestRule;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fmt;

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
    /// that ends in one of `entry`.
    Bundle {
        extensions: &'static [&'static str],
        entry: &'static [&'static str],
    },
}

const HTML_EXTENSIONS: &[&str] = &[
    ".html", ".htm", ".css", ".js", ".mjs", ".json", ".svg", ".png", ".jpg", ".jpeg", ".gif",
    ".webp", ".woff", ".woff2", ".txt",
];
const HTML_ENTRY_EXTENSIONS: &[&str] = &[".html", ".htm"];

fn ends_with_any(name: &str, extensions: &[&str]) -> bool {
    let lower = name.to_ascii_lowercase();
    extensions
        .iter()
        .any(|extension| lower.ends_with(extension))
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
            Self::Bundle { extensions, .. } => ends_with_any(name, extensions),
        }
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
                extensions: HTML_EXTENSIONS,
                entry: HTML_ENTRY_EXTENSIONS,
            },
            Kind::Svg => ExtensionRule::Single(".svg"),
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

/// A peer's announcement that an artifact is available to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Offer {
    pub(crate) id: ArtifactId,
    pub(crate) title: String,
    pub(crate) kind: Kind,
    pub(crate) version: u32,
    pub(crate) offered_at: String,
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

        let offer = Offer {
            id: ArtifactId::generate(),
            title: "Notes".to_string(),
            kind: Kind::Html,
            version: 3,
            offered_at: "2025-01-02T03:04:05Z".to_string(),
        };
        let json = serde_json::to_string(&offer).unwrap();
        assert!(json.contains("\"kind\":\"html\""), "{json}");
        assert_eq!(serde_json::from_str::<Offer>(&json).unwrap(), offer);
        let mermaid = json.replace("\"html\"", "\"mermaid\"");
        assert!(serde_json::from_str::<Offer>(&mermaid).is_err());
    }
}
