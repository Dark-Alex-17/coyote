//! What the composer colours in a draft's markdown: one line at a time,
//! each character given the construct it belongs to. The marks stay in
//! the text and are only styled, so the draft and its cursor are what
//! was typed.
//!
//! Coloured: headings, bullet and numbered list items, fenced code,
//! inline code, bold, italic, links and images. Blockquotes,
//! strikethrough, task boxes and tables are left plain.

use crate::render::{
    BOLD_AST_RE, BOLD_US_RE, BULLET_ITEM_RE, HEADING_RE, IMAGE_RE, INLINE_CODE_RE, ITALIC_AST_RE,
    ITALIC_US_RE, LINK_RE, NUMBERED_ITEM_RE,
};
use fancy_regex::Regex;
use std::ops::Range;

const FENCE: &str = "```";

/// The longest line, in characters, that is marked. A longer one, such
/// as a pasted blob, is drawn plain, because every draw tokenizes each
/// line in view afresh and a line of hundreds of kilobytes would make
/// each frame pay for all of it.
const MAX_MARKED_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    Code,
    Bold,
    Italic,
    Heading,
    /// A mark the construct is typed with: backticks, `**`, `_`, `#`, a
    /// link's brackets and address, an image's `!` as well.
    Marker,
    Link,
    List,
}

/// Whether `line` opens or closes a fenced code block.
pub(super) fn is_fence(line: &str) -> bool {
    line.trim_start().starts_with(FENCE)
}

/// The mark of each character of `line`, by character index; `in_fence`
/// says whether a fence above left a code block open. Where constructs
/// overlap, the one applied later wins, so inline code beats the
/// emphasis around it. A line over `MAX_MARKED_CHARS` gets no marks.
pub(super) fn line_marks(line: &str, in_fence: bool) -> Vec<Option<Mark>> {
    if line.chars().nth(MAX_MARKED_CHARS).is_some() {
        return Vec::new();
    }
    let mut bytes = vec![None; line.len()];
    let mut mark = |range: Range<usize>, mark: Mark| bytes[range].fill(Some(mark));
    if is_fence(line) {
        let start = line.len() - line.trim_start().len();
        mark(start..start + FENCE.len(), Mark::Marker);
        mark(start + FENCE.len()..line.len(), Mark::Code);
    } else if in_fence {
        mark(0..line.len(), Mark::Code);
    } else {
        block_marks(line, &mut mark);
        inline_marks(line, &mut mark);
    }
    line.char_indices().map(|(at, _)| bytes[at]).collect()
}

/// The marks of every line of `text`, each run of one mark merged into a
/// byte range over the whole text; a fence codes the lines after it up to
/// the next one.
pub(super) fn text_marks(text: &str) -> Vec<(Range<usize>, Mark)> {
    let mut ranges: Vec<(Range<usize>, Mark)> = Vec::new();
    let mut in_fence = false;
    let mut line_start = 0;
    for line in text.split('\n') {
        let marks = line_marks(line, in_fence);
        for ((at, c), mark) in line.char_indices().zip(marks) {
            let Some(mark) = mark else {
                continue;
            };
            let (start, end) = (line_start + at, line_start + at + c.len_utf8());
            match ranges.last_mut() {
                Some((range, last)) if *last == mark && range.end == start => range.end = end,
                _ => ranges.push((start..end, mark)),
            }
        }
        in_fence ^= is_fence(line);
        line_start += line.len() + 1;
    }
    ranges
}

fn block_marks(line: &str, mark: &mut impl FnMut(Range<usize>, Mark)) {
    let heading = HEADING_RE.captures(line).ok().flatten();
    if let Some(hashes) = heading.and_then(|caps| caps.get(1)) {
        mark(hashes.range(), Mark::Marker);
        mark(hashes.end()..line.len(), Mark::Heading);
        return;
    }
    let start = line.len() - line.trim_start().len();
    if BULLET_ITEM_RE.is_match(line).unwrap_or(false) {
        mark(start..start + 1, Mark::List);
    } else if NUMBERED_ITEM_RE.is_match(line).unwrap_or(false) {
        let digits = line[start..].find('.').unwrap_or(0);
        mark(start..start + digits + 1, Mark::List);
    }
}

fn inline_marks(line: &str, mark: &mut impl FnMut(Range<usize>, Mark)) {
    for re in [&*IMAGE_RE, &*LINK_RE] {
        for (whole, text) in spans(re, line) {
            mark(whole, Mark::Marker);
            mark(text, Mark::Link);
        }
    }
    for (re, inner) in [
        (&*BOLD_AST_RE, Mark::Bold),
        (&*BOLD_US_RE, Mark::Bold),
        (&*ITALIC_AST_RE, Mark::Italic),
        (&*ITALIC_US_RE, Mark::Italic),
    ] {
        for (whole, text) in spans(re, line) {
            mark(whole, Mark::Marker);
            mark(text, inner);
        }
    }
    for (whole, text) in spans(&INLINE_CODE_RE, line) {
        mark(whole, Mark::Marker);
        mark(text, Mark::Code);
    }
}

/// Each match of `re` in `line`, with the range of its first group.
fn spans(re: &Regex, line: &str) -> Vec<(Range<usize>, Range<usize>)> {
    re.captures_iter(line)
        .flatten()
        .filter_map(|caps| Some((caps.get(0)?.range(), caps.get(1)?.range())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The characters of `line` given `wanted`, in order.
    fn marked(line: &str, in_fence: bool, wanted: Mark) -> String {
        line.chars()
            .zip(line_marks(line, in_fence))
            .filter(|(_, mark)| *mark == Some(wanted))
            .map(|(c, _)| c)
            .collect()
    }

    #[test]
    fn each_construct_marks_its_text_and_its_marks() {
        let line = "a `code` **bold** *it* [site](https://x.io)";
        assert_eq!(marked(line, false, Mark::Code), "code");
        assert_eq!(marked(line, false, Mark::Bold), "bold");
        assert_eq!(marked(line, false, Mark::Italic), "it");
        assert_eq!(marked(line, false, Mark::Link), "site");
        assert_eq!(
            marked(line, false, Mark::Marker),
            "``******[](https://x.io)"
        );
    }

    #[test]
    fn underscore_emphasis_marks_like_the_asterisk_pair() {
        let line = "a __bold__ and _it_";
        assert_eq!(marked(line, false, Mark::Bold), "bold");
        assert_eq!(marked(line, false, Mark::Italic), "it");
        assert_eq!(marked(line, false, Mark::Marker), "______");
    }

    #[test]
    fn an_image_marks_its_bang_with_its_brackets() {
        let line = "see ![chart](a.png) and ![](b.png)";
        assert_eq!(marked(line, false, Mark::Link), "chart");
        assert_eq!(marked(line, false, Mark::Marker), "![](a.png)![](b.png)");
    }

    #[test]
    fn underscores_inside_a_word_are_not_emphasis() {
        let line = "call snake_case_name now";
        assert_eq!(marked(line, false, Mark::Italic), "");
        assert_eq!(marked(line, false, Mark::Marker), "");
    }

    #[test]
    fn headings_and_list_items_mark_their_lead() {
        assert_eq!(marked("## Title", false, Mark::Marker), "##");
        assert_eq!(marked("## Title", false, Mark::Heading), " Title");
        assert_eq!(marked("  - item", false, Mark::List), "-");
        assert_eq!(marked("12. item", false, Mark::List), "12.");
        assert_eq!(marked("#nospace", false, Mark::Marker), "");
    }

    #[test]
    fn a_fence_marks_its_backticks_and_codes_its_body() {
        assert_eq!(marked("```rust", false, Mark::Marker), "```");
        assert_eq!(marked("```rust", false, Mark::Code), "rust");
        assert_eq!(marked("**not bold**", true, Mark::Code), "**not bold**");
        assert!(is_fence("  ```"));
        assert!(!is_fence("a ```"));
    }

    #[test]
    fn inline_code_beats_the_emphasis_inside_it() {
        assert_eq!(marked("`**x**`", false, Mark::Code), "**x**");
        assert_eq!(marked("`**x**`", false, Mark::Bold), "");
    }

    #[test]
    fn multibyte_text_is_marked_by_character() {
        assert_eq!(
            marked("\u{e9} **\u{e9}t\u{e9}**", false, Mark::Bold),
            "\u{e9}t\u{e9}"
        );
    }

    #[test]
    fn a_line_over_the_limit_is_left_unmarked() {
        let fits = format!("**bold**{}", "\u{e9}".repeat(MAX_MARKED_CHARS - 8));
        assert_eq!(marked(&fits, false, Mark::Bold), "bold");
        assert!(line_marks(&format!("{fits}x"), false).is_empty());
    }

    /// The text under each range `text_marks` gives `wanted`, in order.
    fn text_marked(text: &str, wanted: Mark) -> Vec<&str> {
        text_marks(text)
            .into_iter()
            .filter(|(_, mark)| *mark == wanted)
            .map(|(range, _)| &text[range])
            .collect()
    }

    #[test]
    fn text_marks_merge_each_run_into_one_byte_range_per_line() {
        let text = "# Head\n- a `code` **b**";
        assert_eq!(text_marked(text, Mark::Heading), [" Head"]);
        assert_eq!(text_marked(text, Mark::List), ["-"]);
        assert_eq!(text_marked(text, Mark::Code), ["code"]);
        assert_eq!(text_marked(text, Mark::Bold), ["b"]);
        assert_eq!(text_marked(text, Mark::Marker), ["#", "`", "`", "**", "**"]);
    }

    #[test]
    fn text_marks_code_the_lines_inside_a_fence_and_not_after_it() {
        let text = "```\n**x**\n```\n**y**";
        assert_eq!(text_marked(text, Mark::Code), ["**x**"]);
        assert_eq!(text_marked(text, Mark::Marker), ["```", "```", "**", "**"]);
        assert_eq!(text_marked(text, Mark::Bold), ["y"]);
    }

    #[test]
    fn text_marks_range_multibyte_text_by_its_bytes() {
        let text = "\u{e9}\n**\u{e9}t\u{e9}**";
        assert_eq!(text_marked(text, Mark::Bold), ["\u{e9}t\u{e9}"]);
    }

    #[test]
    fn text_marks_leave_a_line_over_the_limit_plain() {
        let long = format!("**bold**{}x", "\u{e9}".repeat(MAX_MARKED_CHARS - 8));
        let text = format!("{long}\n**b**");
        assert_eq!(text_marked(&text, Mark::Bold), ["b"]);
    }
}
