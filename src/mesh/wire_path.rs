//! The relative-path grammar on the wire. A peer names a file by a `/`-separated, NFC,
//! relative path; `WirePath::parse` is the one gate every such string passes before the
//! filesystem is touched, and the `rule` it refuses with is what the `invalid_path` reply
//! carries. A path that is not already NFC is refused, never normalised, so the name the
//! peer sent and the name on disk are the same bytes. Invisible characters (bidi
//! overrides, zero-width joiners, line separators) are refused here rather than at
//! render, so a file's `name` and its `reference` pass the same gate and neither can
//! carry text that reads as something it is not.

use crate::mesh::announce::is_control_or_invisible;
use crate::utils::is_windows_reserved_name;
use std::fmt;
use std::path::PathBuf;
use unicode_normalization::is_nfc;

pub(crate) const WIRE_PATH_MAX_BYTES: usize = 1_024;
pub(crate) const WIRE_PATH_MAX_SEGMENTS: usize = 64;

type Rule = (&'static str, fn(&str) -> bool);

/// The rules in the order they are checked; the first one a string breaks names the
/// refusal. `control` comes before `invisible` so a `\0` keeps its name, `backslash`
/// before `drive_letter` so `C:\x` is refused for the separator it carries, `drive_letter`
/// before `colon` so `C:x` is a drive and not a data stream, `nfc` before the segment
/// rules so a decomposed name is never split, and `segment` before the Windows name
/// rules so `.` and `..` are traversal, not a trailing dot.
pub(crate) const RULES: [Rule; 14] = [
    ("empty", str::is_empty),
    ("length", |text| text.len() > WIRE_PATH_MAX_BYTES),
    ("control", |text| text.chars().any(char::is_control)),
    ("invisible", |text| {
        text.chars().any(is_control_or_invisible)
    }),
    ("backslash", |text| text.contains('\\')),
    ("leading_slash", |text| text.starts_with('/')),
    ("drive_letter", |text| {
        let bytes = text.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':')
    }),
    ("colon", |text| text.contains(':')),
    ("nfc", |text| !is_nfc(text)),
    ("segments", |text| {
        text.split('/').count() > WIRE_PATH_MAX_SEGMENTS
    }),
    ("segment", |text| {
        text.split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    }),
    ("trailing_dot", |text| {
        text.split('/').any(|segment| segment.ends_with('.'))
    }),
    ("trailing_space", |text| {
        text.split('/').any(|segment| segment.ends_with(' '))
    }),
    ("reserved_name", |text| {
        text.split('/').any(is_windows_reserved_name)
    }),
];

/// A path string that has passed every rule in `RULES`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WirePath(String);

/// Which rule the string broke; the id is stable wire vocabulary, not prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidPath {
    pub rule: &'static str,
}

impl fmt::Display for InvalidPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "The path breaks the `{}` rule", self.rule)
    }
}

impl std::error::Error for InvalidPath {}

pub(crate) fn is_rule_id(rule: &str) -> bool {
    RULES.iter().any(|(id, _)| *id == rule)
}

impl WirePath {
    pub(crate) fn parse(text: &str) -> Result<Self, InvalidPath> {
        match RULES.iter().find(|(_, broken)| broken(text)) {
            Some((rule, _)) => Err(InvalidPath { rule }),
            None => Ok(Self(text.to_string())),
        }
    }

    /// A path of exactly one segment, safe to join onto a directory as one child.
    pub(crate) fn parse_segment(text: &str) -> Option<Self> {
        Self::parse(text)
            .ok()
            .filter(|path| path.segments().count() == 1)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// Never absolute; the caller joins it under a root of its choosing.
    pub(crate) fn to_relative_path(&self) -> PathBuf {
        self.segments().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn rule(text: &str) -> &'static str {
        WirePath::parse(text).unwrap_err().rule
    }

    #[test]
    fn an_empty_string_is_refused_with_rule_empty() {
        assert_eq!(rule(""), "empty");
    }

    #[test]
    fn a_path_over_the_byte_limit_is_refused_with_rule_length() {
        assert_eq!(rule(&"a".repeat(WIRE_PATH_MAX_BYTES + 1)), "length");
        assert!(WirePath::parse(&"a".repeat(WIRE_PATH_MAX_BYTES)).is_ok());
    }

    #[test]
    fn a_path_with_a_control_character_is_refused_with_rule_control() {
        for text in ["a\0b", "a\tb", "a\nb", "a\u{7f}b", "a\u{85}b"] {
            assert_eq!(rule(text), "control", "{text:?}");
        }
    }

    #[test]
    fn a_path_with_an_invisible_character_is_refused_with_rule_invisible() {
        for text in ["a\u{202E}b.md", "a\u{200B}b", "a\u{2028}b"] {
            assert_eq!(rule(text), "invisible", "{text:?}");
        }
    }

    #[test]
    fn a_path_with_a_backslash_is_refused_with_rule_backslash() {
        assert_eq!(rule("docs\\a.md"), "backslash");
        assert_eq!(rule("C:\\x"), "backslash");
    }

    #[test]
    fn a_path_with_a_leading_slash_is_refused_with_rule_leading_slash() {
        assert_eq!(rule("/etc/passwd"), "leading_slash");
    }

    #[test]
    fn a_path_with_a_drive_letter_is_refused_with_rule_drive_letter() {
        assert_eq!(rule("C:x"), "drive_letter");
        assert_eq!(rule("c:/x"), "drive_letter");
    }

    #[test]
    fn a_path_with_a_colon_is_refused_with_rule_colon() {
        for text in ["ab:c.md", "docs/x:Zone.Identifier", "1:x"] {
            assert_eq!(rule(text), "colon", "{text:?}");
        }
    }

    #[test]
    fn a_decomposed_name_is_refused_with_rule_nfc() {
        assert_eq!(rule("docs/he\u{301}llo/nai\u{308}ve.md"), "nfc");
    }

    #[test]
    fn a_path_over_the_segment_limit_is_refused_with_rule_segments() {
        let over = vec!["a"; WIRE_PATH_MAX_SEGMENTS + 1].join("/");
        assert_eq!(rule(&over), "segments");
        let at = vec!["a"; WIRE_PATH_MAX_SEGMENTS].join("/");
        assert!(WirePath::parse(&at).is_ok());
    }

    #[test]
    fn a_path_with_a_dot_dot_segment_is_refused_with_rule_segment() {
        for text in ["../../.bashrc", "a/../b", "./a", "a/./b", "a//b", "a/", "."] {
            assert_eq!(rule(text), "segment", "{text:?}");
        }
    }

    #[test]
    fn a_segment_with_a_trailing_dot_is_refused_with_rule_trailing_dot() {
        for text in ["docs/a.", "a./b"] {
            assert_eq!(rule(text), "trailing_dot", "{text:?}");
        }
        assert!(WirePath::parse("a.b/c.d").is_ok());
    }

    #[test]
    fn a_segment_with_a_trailing_space_is_refused_with_rule_trailing_space() {
        for text in ["docs/a ", "a /b"] {
            assert_eq!(rule(text), "trailing_space", "{text:?}");
        }
        assert!(WirePath::parse("a b/c").is_ok());
    }

    #[test]
    fn a_windows_reserved_name_is_refused_with_rule_reserved_name() {
        for text in [
            "CON",
            "con.md",
            "docs/NUL.md.tmp",
            "COM1",
            "lpt9.txt",
            "aux",
            "PRN.x.y",
            "com0",
            "LPT0",
            "COM\u{B9}",
            "lpt\u{B2}.txt",
            "com\u{B3}",
            "con .txt",
            "docs/nul  .md",
        ] {
            assert_eq!(rule(text), "reserved_name", "{text:?}");
        }
        for text in ["com10", "console.md", "com\u{B9}1", "lpt", "comm1"] {
            assert!(WirePath::parse(text).is_ok(), "{text:?}");
        }
    }

    #[test]
    fn the_first_broken_rule_in_order_names_the_refusal() {
        let long_and_traversing = format!("../{}", "a".repeat(WIRE_PATH_MAX_BYTES));
        assert_eq!(rule(&long_and_traversing), "length");
        assert_eq!(rule("\\.."), "backslash");
        assert_eq!(rule("a\0\u{200B}"), "control");
        assert_eq!(rule("C:CON"), "drive_letter");
        assert_eq!(rule("a/./CON"), "segment");
    }

    #[test]
    fn parse_segment_takes_one_valid_segment_only() {
        for text in ["t1", "a.b", ".hidden", "h\u{e9}llo"] {
            assert_eq!(
                WirePath::parse_segment(text).map(|path| path.to_relative_path()),
                Some(PathBuf::from(text)),
                "{text:?}"
            );
        }
        for text in ["a/b", "", ".", "..", "a.", "CON", "a\\b", "C:"] {
            assert_eq!(WirePath::parse_segment(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_composed_non_ascii_path_parses_and_round_trips() {
        let text = "docs/h\u{e9}llo/na\u{ef}ve.md";
        let path = WirePath::parse(text).unwrap();
        assert_eq!(path.as_str(), text);
        assert_eq!(
            path.segments().collect::<Vec<_>>(),
            ["docs", "h\u{e9}llo", "na\u{ef}ve.md"]
        );
        assert_eq!(
            path.to_relative_path(),
            Path::new("docs").join("h\u{e9}llo").join("na\u{ef}ve.md")
        );
        assert!(path.to_relative_path().is_relative());
    }
}
