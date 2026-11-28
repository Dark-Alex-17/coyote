//! Opt-in doc lint: every `*.md` file in the wiki is plain ASCII, including
//! image alt text and code blocks. The scan is over the file's bytes, so an
//! HTML entity such as `&nbsp;` is plain ASCII and passes.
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
//! the unit test of the scanner runs, so a plain `cargo test` is unaffected.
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

/// One `<label>:<line>:<col> U+XXXX` hit for the first non-ASCII character
/// of each line in `bytes`. Invalid UTF-8 surfaces as U+FFFD.
fn non_ascii_hits(label: &str, bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let (col, c) = line.chars().enumerate().find(|(_, c)| !c.is_ascii())?;
            Some(format!("{label}:{}:{} U+{:04X}", i + 1, col + 1, c as u32))
        })
        .collect()
}

#[test]
fn every_wiki_page_is_ascii() {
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
            non_ascii_hits(&label, &bytes)
        })
        .collect();
    assert!(
        hits.is_empty(),
        "non-ASCII characters in the wiki:\n{}",
        hits.join("\n")
    );
}

#[test]
fn non_ascii_hits_reports_line_column_and_codepoint() {
    assert!(non_ascii_hits("Page.md", b"# Title\n\nplain `code` and ![alt](x.png)\n").is_empty());

    let text = "# Title\nfirst \u{2014} second\n";
    assert_eq!(
        non_ascii_hits("Page.md", text.as_bytes()),
        vec!["Page.md:2:7 U+2014".to_string()]
    );

    assert_eq!(
        non_ascii_hits("P.md", b"ok\n\xff\n"),
        vec!["P.md:2:1 U+FFFD".to_string()]
    );
}
