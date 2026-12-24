use crate::config::sanitize_display_text;
use crate::mesh::announce;

/// Lower-cased `text` when it is exactly 32 ASCII hex digits. Upstream's hex parser checks
/// byte length only and slices by byte, so it must never see anything this has not passed.
pub(crate) fn canonical_hash(text: &str) -> Option<String> {
    (text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

/// What follows in `text` after `lead`, the words that stand for the session it names;
/// `None` when `text` does not open on `lead`.
pub(crate) fn session_tail<'a>(text: &'a str, lead: &str) -> Option<&'a str> {
    text.strip_prefix(lead)
}

/// Peer or local text as this node may show or send it: terminal escape sequences stripped,
/// every other control character and the line and paragraph separators a space, the
/// invisible formatting characters and variation selectors dropped, trimmed, and cut to
/// `max_chars` characters on a character boundary with no trailing whitespace. Blank text,
/// and text the cut leaves empty, is `None`. Escapes go first so a sequence's own bytes
/// never survive as spaces.
pub(crate) fn display_text(text: &str, max_chars: usize) -> Option<String> {
    display_text_cut(text, max_chars).0
}

/// `display_text`, and whether the cleaned text ran past `max_chars` and was cut.
pub(crate) fn display_text_cut(text: &str, max_chars: usize) -> (Option<String>, bool) {
    let cleaned = display_chars(text);
    let trimmed = cleaned.trim();
    let (capped, cut) = match trimmed.char_indices().nth(max_chars) {
        Some((cut, _)) => (&trimmed[..cut], true),
        None => (trimmed, false),
    };
    let capped = capped.trim_end();
    ((!capped.is_empty()).then(|| capped.to_string()), cut)
}

/// `display_text` before it trims and cuts, for a caller that cleans the runs of one line
/// apart and trims the line as a whole.
pub(crate) fn display_chars(text: &str) -> String {
    sanitize_display_text(text)
        .chars()
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => ' ',
            c => c,
        })
        .filter(|c| !announce::is_control_or_invisible(*c) && !announce::is_variation_selector(*c))
        .collect()
}

/// Peer text cut for one terminal line, and whether it was cut: a caller that appends a
/// pointer to the full text does so only on `cut`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CappedText {
    pub(crate) text: String,
    pub(crate) cut: bool,
}

/// Ends the kept part of a cut peer line; the wiki quotes it.
pub(crate) const CUT_MARKER: &str = "...";

/// `text` as `display_text` cleans it, whole when it has at most `budget` characters,
/// otherwise ending on a complete word within the budget followed by `CUT_MARKER`. The marker
/// sits outside the budget, like the pointer a caller appends after it. The whole text
/// is cleaned before it is measured, so a control character or escape cannot push the
/// marker off the line. The cut lands at the last whitespace at or before character
/// `budget`; with no whitespace that early it lands at `budget` itself. Periods ending
/// the kept part give way to the marker, so a cut after a sentence never shows four or
/// more dots. Blank text is `None`.
pub(crate) fn capped_peer_text(text: &str, budget: usize) -> Option<CappedText> {
    let clean = display_text(text, usize::MAX)?;
    let Some((end, next)) = clean.char_indices().nth(budget) else {
        return Some(CappedText {
            text: clean,
            cut: false,
        });
    };
    let through_next = &clean[..end + next.len_utf8()];
    let kept = match through_next.rfind(char::is_whitespace) {
        Some(at) => &through_next[..at],
        None => &clean[..end],
    };
    Some(CappedText {
        text: format!(
            "{}{CUT_MARKER}",
            kept.trim_end().trim_end_matches('.').trim_end()
        ),
        cut: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_text_drops_the_unicode_line_and_paragraph_separators() {
        assert_eq!(
            display_text("one\u{2028}two\u{2029}three", 100).as_deref(),
            Some("one two three")
        );
    }

    #[test]
    fn display_text_cut_to_nothing_is_absent() {
        assert_eq!(display_text("x", 0), None);
    }

    /// `count` four-letter words separated by spaces: `5 * count - 1` characters.
    fn words(count: usize) -> String {
        (0..count)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `count` eleven-letter words separated by spaces: `12 * count - 1` characters, so
    /// character 160 falls inside the fourteenth word and a cut on the budget alone
    /// would split it.
    fn long_words(count: usize) -> String {
        (0..count)
            .map(|i| format!("word{i:07}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn capped_peer_text_cuts_long_text_on_a_word_and_marks_it() {
        let source = long_words(30);
        assert_eq!(source.chars().count(), 359);
        assert_eq!(source.chars().nth(160), Some('0'));
        let capped = capped_peer_text(&source, 160).unwrap();
        assert!(capped.cut);
        let kept = capped
            .text
            .strip_suffix("...")
            .expect("ends with the marker");
        assert!(!kept.ends_with(char::is_whitespace), "{kept:?}");
        assert!(kept.chars().count() < 160, "{kept:?}");
        assert!(source.starts_with(kept), "{kept:?}");
        assert_eq!(
            source[kept.len()..].chars().next(),
            Some(' '),
            "the cut lands on whitespace in the source"
        );
        assert_eq!(kept, long_words(13));
        assert_eq!(kept.chars().count(), 155);
    }

    #[test]
    fn capped_peer_text_keeps_text_within_the_budget_whole() {
        let source = format!("{}x", words(32));
        assert_eq!(source.chars().count(), 160);
        assert_eq!(
            capped_peer_text(&source, 160),
            Some(CappedText {
                text: source.clone(),
                cut: false
            })
        );
        assert!(capped_peer_text("  \u{1b}[2J ", 160).is_none());
    }

    #[test]
    fn capped_peer_text_hard_cuts_a_run_with_no_whitespace() {
        let capped = capped_peer_text(&"q".repeat(300), 160).unwrap();
        assert_eq!(capped.text, format!("{}...", "q".repeat(160)));
        assert!(capped.cut);
    }

    #[test]
    fn capped_peer_text_cuts_at_a_space_sitting_exactly_on_the_budget() {
        let capped = capped_peer_text("abcd efgh", 4).unwrap();
        assert_eq!(capped.text, "abcd...");
        let capped = capped_peer_text("abcd  efgh", 5).unwrap();
        assert_eq!(capped.text, "abcd...");
    }

    #[test]
    fn capped_peer_text_cleans_before_it_measures_so_the_marker_stays_terminal() {
        // The escape is stripped without a space, so the last two runs fuse into one
        // word of 100 that no longer fits beside the first two.
        let source = format!(
            "{}\r{}\u{2028}{}\u{1b}[2J{}",
            "a".repeat(50),
            "b".repeat(50),
            "c".repeat(50),
            "d".repeat(50)
        );
        let capped = capped_peer_text(&source, 160).unwrap();
        assert_eq!(
            capped.text,
            format!("{} {}...", "a".repeat(50), "b".repeat(50))
        );
        assert!(capped.cut);
    }

    mod sentence_cut_tests {
        use super::*;

        #[test]
        fn a_cut_after_a_sentence_ends_in_three_dots_not_four() {
            let sentence = format!("{}.", long_words(13));
            let source = format!("{sentence} {}", long_words(10));
            let capped = capped_peer_text(&source, 160).unwrap();
            assert!(capped.cut);
            assert_eq!(capped.text, format!("{}...", long_words(13)));
            assert!(!capped.text.contains("...."), "{:?}", capped.text);
            let capped = capped_peer_text("abcd... efgh", 8).unwrap();
            assert_eq!(capped.text, "abcd...");
        }

        #[test]
        fn a_period_after_a_space_leaves_no_space_before_the_marker() {
            let capped = capped_peer_text("abcd . efghij", 7).unwrap();
            assert!(capped.cut);
            assert_eq!(capped.text, "abcd...");
        }
    }

    /// `untrusted_content::wrap` keeps its own invisible-character list rather than
    /// importing this module's; this ties the two together so a character
    /// `display_text` drops can never lead a marker line past the fence's quote.
    #[test]
    fn every_invisible_character_display_text_drops_cannot_lead_a_marker_past_the_fence() {
        let dropped = ('\0'..=char::MAX).filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{2028}' | '\u{2029}')
                && (announce::is_control_or_invisible(*c) || announce::is_variation_selector(*c))
        });
        for c in dropped {
            let fenced = crate::utils::untrusted_content::wrap("peer ab12", &format!("{c}=== x"));
            assert!(
                fenced.contains(&format!("\n> {c}=== x\n")),
                "U+{:04X} led an unquoted marker line: {fenced}",
                c as u32
            );
        }
    }
}
