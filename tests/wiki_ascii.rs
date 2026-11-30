//! Opt-in doc lint: the prose of every `*.md` file in the wiki is plain
//! ASCII. Fenced code blocks and inline code spans are skipped, so text that
//! quotes exactly what Coyote prints may keep its Unicode. Everything else,
//! image alt text included, must be ASCII. The scan is over the file's bytes,
//! so an HTML entity such as `&nbsp;` is plain ASCII and passes.
//!
//! The wiki is a separate clone, so the scan runs only when
//! `COYOTE_WIKI_DIR` points at it; a relative value is resolved against the
//! crate root:
//!
//! ```sh
//! COYOTE_WIKI_DIR=../coyote.wiki cargo test --test wiki_ascii
//! ```
//!
//! Without the variable the scan is skipped (printed as `skipping:`) and only
//! the unit tests of the scanner run, so a plain `cargo test` is unaffected.
//! With it set to a directory that has no `Home.md` the test fails rather
//! than passes against nothing.

mod common;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use common::source_scan::repo_root;

const WIKI_DIR: &str = "COYOTE_WIKI_DIR";
const RECIPE: &str = "`COYOTE_WIKI_DIR=../coyote.wiki cargo test --test wiki_ascii`";
const PAGE: &str = "Home.md";

/// The wiki checkout, or `None` after printing the conventional `skipping:`
/// line. A set variable that does not point at the wiki is a failure, not a
/// skip.
fn wiki_dir() -> Option<PathBuf> {
    let value = env::var_os(WIKI_DIR)
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(value) = value else {
        eprintln!(
            "skipping: {WIKI_DIR} unset; point it at a coyote.wiki checkout and run {RECIPE}"
        );
        return None;
    };
    let dir = repo_root().join(value);
    assert!(
        dir.join(PAGE).is_file(),
        "{WIKI_DIR}={} has no {PAGE}; point it at a coyote.wiki checkout",
        dir.display()
    );
    Some(dir)
}

/// Every `*.md` file under `dir`, outside `.git`, in a stable order.
fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name != ".git") {
                files.extend(markdown_files(&path));
            }
        } else if path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// An open fenced code block: its fence char, run length, blockquote depth
/// and the 1-based line that opened it.
#[derive(Clone, Copy)]
struct Fence {
    marker: char,
    run: usize,
    depth: usize,
    line: usize,
}

/// The blockquote depth of `line` and the text after its markers: any number
/// of `>`, each optionally followed by one space, with whitespace allowed
/// before each.
fn quote_prefix(line: &str) -> (usize, &str) {
    let mut depth = 0;
    let mut rest = line;
    while let Some(after) = rest.trim_start().strip_prefix('>') {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
    (depth, rest)
}

/// The fence that `line` opens, if any: after the blockquote markers, a run
/// of 3 or more backticks or tildes, optionally followed by an info string
/// that for a backtick fence holds no backtick. Indentation is not bounded,
/// so fences nested in lists are recognised.
fn fence_opener(line: &str, line_number: usize) -> Option<Fence> {
    let (depth, rest) = quote_prefix(line);
    let trimmed = rest.trim_start();
    let fence = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = trimmed.chars().take_while(|c| *c == fence).count();
    let info = &trimmed[run * fence.len_utf8()..];
    (run >= 3 && !(fence == '`' && info.contains('`'))).then_some(Fence {
        marker: fence,
        run,
        depth,
        line: line_number,
    })
}

/// Whether `line` closes `fence`: after blockquote markers of the same depth,
/// whitespace and at least that many of the same char, nothing else.
fn closes_fence(line: &str, fence: Fence) -> bool {
    let (depth, rest) = quote_prefix(line);
    let trimmed = rest.trim();
    depth == fence.depth
        && trimmed.chars().all(|c| c == fence.marker)
        && trimmed.chars().count() >= fence.run
}

/// The 0-based char column and value of the first non-ASCII char of `line`
/// outside inline code spans. A run of n backticks closes at the next run of
/// exactly n backticks on the same line; a run with no such close is literal
/// text.
fn first_prose_non_ascii(line: &str) -> Option<(usize, char)> {
    let chars: Vec<char> = line.chars().collect();
    let run_at = |start: usize| chars[start..].iter().take_while(|c| **c == '`').count();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            if !chars[i].is_ascii() {
                return Some((i, chars[i]));
            }
            i += 1;
            continue;
        }
        let open = run_at(i);
        let mut j = i + open;
        let mut close = None;
        while j < chars.len() {
            if chars[j] == '`' {
                let run = run_at(j);
                if run == open {
                    close = Some(j + run);
                    break;
                }
                j += run;
            } else {
                j += 1;
            }
        }
        i = close.unwrap_or(i + open);
    }
    None
}

/// One `<label>:<line>:<col> U+XXXX` hit for the first non-ASCII prose
/// character of each line in `bytes`, skipping fenced code blocks and inline
/// code spans. A fence still open at the end fails closed with a hit at its
/// opener line, since the lines after it were not scanned. Invalid UTF-8
/// surfaces as U+FFFD.
fn prose_non_ascii_hits(label: &str, bytes: &[u8]) -> Vec<String> {
    let mut fence: Option<Fence> = None;
    let mut hits = Vec::new();
    for (i, line) in String::from_utf8_lossy(bytes).lines().enumerate() {
        if let Some(open) = fence {
            if closes_fence(line, open) {
                fence = None;
            }
            continue;
        }
        if let Some(opener) = fence_opener(line, i + 1) {
            fence = Some(opener);
            continue;
        }
        if let Some((col, c)) = first_prose_non_ascii(line) {
            hits.push(format!("{label}:{}:{} U+{:04X}", i + 1, col + 1, c as u32));
        }
    }
    if let Some(open) = fence {
        hits.push(format!(
            "{label}:{}: unclosed fence opened here; the rest of the page was not scanned",
            open.line
        ));
    }
    hits
}

#[test]
fn wiki_prose_is_ascii() {
    let Some(wiki) = wiki_dir() else { return };
    let files = markdown_files(&wiki);
    assert!(
        files.iter().any(|path| path.ends_with(PAGE)) && files.len() > 10,
        "the walk of {} found {} pages; expected {PAGE} and more than 10",
        wiki.display(),
        files.len()
    );
    let hits: Vec<String> = files
        .iter()
        .flat_map(|path| {
            let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let label = path
                .strip_prefix(&wiki)
                .unwrap_or(path)
                .display()
                .to_string();
            prose_non_ascii_hits(&label, &bytes)
        })
        .collect();
    assert!(
        hits.is_empty(),
        "non-ASCII characters in wiki prose:\n{}",
        hits.join("\n")
    );
}

/// The hits for `text` scanned as a page named `P.md`.
fn scan(text: &str) -> Vec<String> {
    prose_non_ascii_hits("P.md", text.as_bytes())
}

#[test]
fn plain_ascii_prose_passes() {
    assert!(scan("# Title\n\nplain `code` and ![alt](x.png)\n").is_empty());
}

#[test]
fn glyphs_inside_fenced_blocks_pass() {
    assert!(scan("intro\n```text\n\u{2713} done\n```\nafter\n").is_empty());
    assert!(scan("intro\n~~~\n\u{2713} done\n~~~\nafter\n").is_empty());
    assert!(scan("````md\n```\n\u{2713} done\n```\n````\nafter\n").is_empty());
}

#[test]
fn glyph_in_a_fence_info_string_passes() {
    assert!(scan("```text \u{2713}\nok\n```\n").is_empty());
}

#[test]
fn glyph_inside_a_quoted_fence_passes() {
    assert!(scan("> intro\n> ```text\n> \u{2713} done\n> ```\n").is_empty());
}

#[test]
fn glyph_in_quoted_prose_after_a_quoted_fence_fails() {
    assert_eq!(
        scan("> ```\n> ok\n> ```\n> \u{2713} after\n"),
        vec!["P.md:4:3 U+2713".to_string()]
    );
}

#[test]
fn a_longer_closer_closes_the_fence() {
    assert_eq!(
        scan("```\nok\n````\n\u{2713} after\n"),
        vec!["P.md:4:1 U+2713".to_string()]
    );
}

#[test]
fn a_backtick_line_does_not_close_a_tilde_fence() {
    assert!(scan("~~~\n```\n\u{2713} done\n~~~\n").is_empty());
}

#[test]
fn backtick_run_with_a_backtick_in_its_info_string_is_not_a_fence() {
    assert_eq!(
        scan("```json`` is the format \u{2713}\n"),
        vec!["P.md:1:25 U+2713".to_string()]
    );
}

#[test]
fn unclosed_fence_fails_at_its_opener_line() {
    assert_eq!(
        scan("intro\n```\n\u{2713}\n"),
        vec![
            "P.md:2: unclosed fence opened here; the rest of the page was not scanned".to_string()
        ]
    );
}

#[test]
fn glyphs_inside_inline_spans_pass() {
    assert!(scan("shows `like \u{2713}` here\n").is_empty());
    assert!(scan("shows `` a ` \u{2713} `` here\n").is_empty());
}

#[test]
fn glyph_in_prose_after_a_closed_span_fails_at_its_column() {
    assert_eq!(scan("`a` \u{2713}\n"), vec!["P.md:1:5 U+2713".to_string()]);
}

#[test]
fn glyph_in_prose_after_a_closed_fence_fails() {
    assert_eq!(
        scan("```\nok\n```\n\u{2713} after\n"),
        vec!["P.md:4:1 U+2713".to_string()]
    );
}

#[test]
fn glyph_after_an_unmatched_backtick_fails() {
    assert_eq!(scan("a ` \u{2713}\n"), vec!["P.md:1:5 U+2713".to_string()]);
}

#[test]
fn glyph_in_a_heading_fails() {
    assert_eq!(
        scan("# Done \u{2713}\n"),
        vec!["P.md:1:8 U+2713".to_string()]
    );
}

#[test]
fn em_dash_in_prose_reports_line_and_column() {
    assert_eq!(
        scan("# Title\nfirst \u{2014} second\n"),
        vec!["P.md:2:7 U+2014".to_string()]
    );
}

#[test]
fn invalid_utf8_in_prose_reports_replacement_char() {
    assert_eq!(
        prose_non_ascii_hits("P.md", b"ok\n\xff\n"),
        vec!["P.md:2:1 U+FFFD".to_string()]
    );
}
