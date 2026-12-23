//! The mesh glossary held to every string a user can read: no production string literal
//! under `src/mesh`, `src/repl/mesh` and `src/function/mesh` spells a retired term, except
//! the files `ALLOW` justifies and the ones `PENDING` lists until the wording pass each
//! entry names rewrites them. Log and assert macros are skipped (a developer reads those),
//! and so is a literal that is one bare token as written, with no whitespace and no brace,
//! which is a key, a file name or a wire value.
//!
//! The terms are plain literals here: this file is test-gated, so no production scan,
//! this one included, reads it back.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::source_scan::{self, follows_word, is_word_boundary};

/// The retired terms as `(label, stem, suffixes)`: a term matches where its stem starts a
/// word and one of its suffixes ends it. `destination` covers "destination hash" as well,
/// and `link` is the noun alone, so "linked" and "link_id" pass.
const RETIRED: &[(&str, &str, &[&str])] = &[
    ("destination", "destination", &["", "s"]),
    ("session hash", "session hash", &["", "es"]),
    ("user hash", "user hash", &["", "es"]),
    ("identity hash", "identity hash", &["", "es"]),
    ("name hash", "name hash", &["", "es"]),
    (
        "announce",
        "announc",
        &["e", "es", "ed", "ing", "ement", "ements"],
    ),
    ("propagation node", "propagation node", &["", "s"]),
    ("lxmd", "lxmd", &[""]),
    ("lxmf", "lxmf", &[""]),
    ("msgpack", "msgpack", &[""]),
    ("reticulum", "reticulum", &[""]),
    ("rnsd", "rnsd", &[""]),
    ("store-and-forward", "store-and-forward", &[""]),
    ("shared instance", "shared instance", &["", "s"]),
    ("knock", "knock", &["", "s", "ed", "ing", "er", "ers"]),
    ("path request", "path request", &["", "s"]),
    ("link", "link", &["", "s"]),
];

/// The macros whose literals are developer text, never shown to a user: the log macros
/// (the log is off by default and written for whoever debugs the code) and the asserts.
const SKIPPED: &[&str] = &[
    "debug",
    "trace",
    "info",
    "warn",
    "error",
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "unreachable",
];

const PEOPLE_PASS: &str = "people and access wording pass";
const MESSAGING_PASS: &str = "messaging, envoy and notifier wording pass";
const FILES_PASS: &str = "files wording pass";
const ON_OFF_PASS: &str = "on/off/setup wording pass";
const CONFIG_SHOW_PASS: &str = "config show wording pass";
const TOOL_RESULT_PASS: &str = "tool result wording pass";
const TOOL_DECLARATION_PASS: &str = "tool declaration wording pass";

/// The wording passes a `PENDING` entry may name as the one that rewrites its file.
const PENDING_PASSES: &[&str] = &[
    PEOPLE_PASS,
    MESSAGING_PASS,
    FILES_PASS,
    ON_OFF_PASS,
    CONFIG_SHOW_PASS,
    TOOL_RESULT_PASS,
    TOOL_DECLARATION_PASS,
];

/// `(file, term, why)` for a term a file may spell for good: a wire or JSON key, a config
/// key, a verb or flag name, a log target, a model-facing machine value, or text the
/// protocol requires.
const ALLOW: &[(&str, &str, &str)] = &[(
    "src/repl/mesh/help.rs",
    "reticulum",
    "the overview names what the mesh runs on, once",
)];

/// `(file, term, pass, count)` for a term a file still spells in `count` literals until the
/// wording pass it names, one of `PENDING_PASSES`, rewrites the file. The counts are exact,
/// so the list only shrinks: a literal more fails the scan, and so does a literal fewer
/// until its count is lowered.
const PENDING: &[(&str, &str, &str, usize)] = &[
    (
        "src/function/mesh/declarations.rs",
        "announce",
        TOOL_DECLARATION_PASS,
        1,
    ),
    (
        "src/function/mesh/declarations.rs",
        "destination",
        TOOL_DECLARATION_PASS,
        1,
    ),
    (
        "src/function/mesh/declarations.rs",
        "link",
        TOOL_DECLARATION_PASS,
        2,
    ),
    (
        "src/function/mesh/declarations.rs",
        "propagation node",
        TOOL_DECLARATION_PASS,
        2,
    ),
    (
        "src/function/mesh/declarations.rs",
        "rnsd",
        TOOL_DECLARATION_PASS,
        1,
    ),
    (
        "src/function/mesh/declarations.rs",
        "session hash",
        TOOL_DECLARATION_PASS,
        12,
    ),
    (
        "src/function/mesh/declarations.rs",
        "user hash",
        TOOL_DECLARATION_PASS,
        3,
    ),
    (
        "src/function/mesh/handlers.rs",
        "session hash",
        TOOL_RESULT_PASS,
        1,
    ),
    (
        "src/function/mesh/results.rs",
        "session hash",
        TOOL_RESULT_PASS,
        1,
    ),
    ("src/mesh/access.rs", "announce", PEOPLE_PASS, 1),
    ("src/mesh/access.rs", "link", PEOPLE_PASS, 1),
    ("src/mesh/access.rs", "propagation node", PEOPLE_PASS, 4),
    ("src/mesh/announce.rs", "announce", ON_OFF_PASS, 1),
    (
        "src/mesh/envoy_sessions.rs",
        "destination",
        MESSAGING_PASS,
        2,
    ),
    (
        "src/mesh/envoy_sessions.rs",
        "identity hash",
        MESSAGING_PASS,
        1,
    ),
    ("src/mesh/grants.rs", "destination", FILES_PASS, 1),
    ("src/mesh/idle.rs", "announce", MESSAGING_PASS, 2),
    ("src/mesh/idle.rs", "propagation node", MESSAGING_PASS, 1),
    ("src/mesh/knock.rs", "link", PEOPLE_PASS, 1),
    ("src/mesh/knock.rs", "propagation node", PEOPLE_PASS, 2),
    ("src/mesh/knock.rs", "session hash", PEOPLE_PASS, 1),
    ("src/mesh/knocks.rs", "knock", PEOPLE_PASS, 9),
    ("src/mesh/lan_count.rs", "rnsd", CONFIG_SHOW_PASS, 3),
    ("src/mesh/lock.rs", "destination", ON_OFF_PASS, 2),
    ("src/mesh/message/send.rs", "announce", MESSAGING_PASS, 4),
    ("src/mesh/message/send.rs", "link", MESSAGING_PASS, 3),
    (
        "src/mesh/message/send.rs",
        "propagation node",
        MESSAGING_PASS,
        13,
    ),
    ("src/mesh/node/announces.rs", "announce", ON_OFF_PASS, 2),
    ("src/mesh/node/announces.rs", "destination", ON_OFF_PASS, 2),
    ("src/mesh/node/delivery.rs", "announce", ON_OFF_PASS, 2),
    ("src/mesh/node/delivery.rs", "destination", ON_OFF_PASS, 2),
    ("src/mesh/node/delivery.rs", "link", ON_OFF_PASS, 7),
    (
        "src/mesh/node/delivery.rs",
        "store-and-forward",
        ON_OFF_PASS,
        1,
    ),
    ("src/mesh/node/interfaces.rs", "rnsd", ON_OFF_PASS, 6),
    (
        "src/mesh/node/interfaces.rs",
        "shared instance",
        ON_OFF_PASS,
        2,
    ),
    ("src/mesh/node/runtime.rs", "announce", ON_OFF_PASS, 3),
    ("src/mesh/node/runtime.rs", "destination", ON_OFF_PASS, 6),
    (
        "src/mesh/node/runtime.rs",
        "propagation node",
        ON_OFF_PASS,
        1,
    ),
    ("src/mesh/node/watcher.rs", "announce", ON_OFF_PASS, 4),
    ("src/mesh/node/watcher.rs", "rnsd", ON_OFF_PASS, 2),
    ("src/mesh/peers.rs", "destination", PEOPLE_PASS, 1),
    ("src/mesh/peers.rs", "identity hash", PEOPLE_PASS, 1),
    ("src/mesh/peers.rs", "name hash", PEOPLE_PASS, 1),
    (
        "src/mesh/propagation_fetch.rs",
        "announce",
        MESSAGING_PASS,
        4,
    ),
    (
        "src/mesh/propagation_fetch.rs",
        "destination",
        MESSAGING_PASS,
        1,
    ),
    ("src/mesh/propagation_fetch.rs", "link", MESSAGING_PASS, 4),
    ("src/mesh/propagation_fetch.rs", "lxmf", MESSAGING_PASS, 1),
    (
        "src/mesh/propagation_fetch.rs",
        "propagation node",
        MESSAGING_PASS,
        13,
    ),
    (
        "src/mesh/propagation_nodes.rs",
        "announce",
        MESSAGING_PASS,
        2,
    ),
    ("src/mesh/propagation_nodes.rs", "lxmf", MESSAGING_PASS, 1),
    (
        "src/mesh/propagation_nodes.rs",
        "propagation node",
        MESSAGING_PASS,
        6,
    ),
    ("src/mesh/propagation_nodes.rs", "rnsd", MESSAGING_PASS, 1),
    ("src/mesh/propagation.rs", "announce", MESSAGING_PASS, 3),
    ("src/mesh/propagation.rs", "destination", MESSAGING_PASS, 3),
    ("src/mesh/propagation.rs", "link", MESSAGING_PASS, 5),
    ("src/mesh/propagation.rs", "lxmf", MESSAGING_PASS, 1),
    ("src/mesh/propagation.rs", "msgpack", MESSAGING_PASS, 2),
    ("src/mesh/propagation.rs", "name hash", MESSAGING_PASS, 1),
    (
        "src/mesh/propagation.rs",
        "propagation node",
        MESSAGING_PASS,
        14,
    ),
    ("src/mesh/request/dispatch.rs", "knock", PEOPLE_PASS, 1),
    ("src/mesh/request/error.rs", "link", PEOPLE_PASS, 7),
    ("src/mesh/request/link.rs", "destination", PEOPLE_PASS, 2),
    ("src/mesh/request/link.rs", "link", PEOPLE_PASS, 1),
    ("src/mesh/shares.rs", "session hash", FILES_PASS, 1),
    ("src/mesh/trust/events.rs", "destination", PEOPLE_PASS, 6),
    ("src/mesh/trust/file.rs", "destination", PEOPLE_PASS, 4),
    ("src/mesh/trust/file.rs", "knock", PEOPLE_PASS, 1),
    ("src/mesh/trust/mod.rs", "announce", PEOPLE_PASS, 3),
    ("src/mesh/trust/mod.rs", "knock", PEOPLE_PASS, 1),
    ("src/mesh/trust/mod.rs", "name hash", PEOPLE_PASS, 2),
    ("src/mesh/trust/mod.rs", "session hash", PEOPLE_PASS, 1),
    ("src/mesh/trust/mod.rs", "user hash", PEOPLE_PASS, 1),
    ("src/repl/mesh.rs", "announce", PEOPLE_PASS, 5),
    ("src/repl/mesh.rs", "link", MESSAGING_PASS, 2),
    ("src/repl/mesh.rs", "session hash", PEOPLE_PASS, 2),
    ("src/repl/mesh/access.rs", "announce", PEOPLE_PASS, 1),
    ("src/repl/mesh/access.rs", "link", PEOPLE_PASS, 1),
    (
        "src/repl/mesh/access.rs",
        "propagation node",
        PEOPLE_PASS,
        4,
    ),
    (
        "src/repl/mesh/access.rs",
        "store-and-forward",
        PEOPLE_PASS,
        1,
    ),
    ("src/repl/mesh/config.rs", "announce", CONFIG_SHOW_PASS, 11),
    (
        "src/repl/mesh/config.rs",
        "propagation node",
        CONFIG_SHOW_PASS,
        1,
    ),
    ("src/repl/mesh/config.rs", "rnsd", CONFIG_SHOW_PASS, 6),
    (
        "src/repl/mesh/config.rs",
        "session hash",
        CONFIG_SHOW_PASS,
        1,
    ),
    ("src/repl/mesh/config.rs", "user hash", CONFIG_SHOW_PASS, 3),
    ("src/repl/mesh/files.rs", "link", FILES_PASS, 12),
    ("src/repl/mesh/files.rs", "propagation node", FILES_PASS, 1),
    ("src/repl/mesh/files.rs", "session hash", FILES_PASS, 1),
    ("src/repl/mesh/messaging.rs", "announce", MESSAGING_PASS, 1),
    ("src/repl/mesh/messaging.rs", "link", MESSAGING_PASS, 4),
    (
        "src/repl/mesh/messaging.rs",
        "propagation node",
        MESSAGING_PASS,
        7,
    ),
    (
        "src/repl/mesh/messaging.rs",
        "store-and-forward",
        MESSAGING_PASS,
        1,
    ),
    ("src/repl/mesh/people.rs", "announce", PEOPLE_PASS, 4),
    ("src/repl/mesh/people.rs", "session hash", PEOPLE_PASS, 1),
    ("src/repl/mesh/people.rs", "user hash", PEOPLE_PASS, 3),
];

/// The retired terms `text` spells, each once. `text` is rendered, as a help line is: it
/// has no escapes or placeholders left, and it is never a key, so only its single-token
/// code spans are dropped before the match.
pub(crate) fn retired_terms(text: &str) -> Vec<&'static str> {
    matches(&normalized(text))
}

/// `literal`, as written in the source, decoded to the prose to match the terms in, or
/// `None` when it is a machine value: one token with no whitespace and no brace, so no
/// placeholder and no `\u{..}` escape.
fn prose(literal: &str) -> Option<String> {
    let token = literal.trim();
    if !token.contains(char::is_whitespace) && !token.contains('{') {
        return None;
    }
    Some(normalized(&without_placeholders(&unescaped(literal))))
}

/// `text` without its single-token code spans, lowercased, with its whitespace runs
/// collapsed to one space.
fn normalized(text: &str) -> String {
    without_code_tokens(text)
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `literal` with its escapes decoded: line continuations joined, `\u{..}` read as its
/// character, and escaped line breaks and tabs read as spaces.
fn unescaped(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    let mut chars = literal.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\n') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some('n' | 't' | 'r') => out.push(' '),
            Some('u') if chars.next_if_eq(&'{').is_some() => {
                let hex: String = chars.by_ref().take_while(|&c| c != '}').collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// `text` without its format placeholders, such as `{destination}` or `{hash:>8}`, and
/// with `{{` and `}}` read as the braces they print.
fn without_placeholders(text: &str) -> String {
    let mut prose = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        prose.push_str(&rest[..at]);
        let brace = &rest[at..];
        if brace.starts_with("{{") || brace.starts_with("}}") {
            prose.push_str(&brace[..1]);
            rest = &brace[2..];
            continue;
        }
        let after = &brace[1..];
        rest = match after.find('}') {
            Some(close) if brace.starts_with('{') && is_placeholder(&after[..close]) => {
                &after[close + 1..]
            }
            _ => {
                prose.push_str(&brace[..1]);
                after
            }
        };
    }
    prose + rest
}

/// Whether `inner`, the text between a `{` and its `}`, is a format placeholder: an
/// argument name, index or nothing, then an optional `:` and format spec.
fn is_placeholder(inner: &str) -> bool {
    let name = inner.split(':').next().unwrap_or_default();
    name.chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
}

/// `text` without the backtick spans that hold one token, such as a key or a flag; a span
/// with a space in it is a command or a phrase and stays.
fn without_code_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        match after.find('`') {
            Some(close) if !after[..close].contains(char::is_whitespace) => {
                out.push_str(&rest[..open]);
                rest = &after[close + 1..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out + rest
}

fn matches(prose: &str) -> Vec<&'static str> {
    RETIRED
        .iter()
        .filter(|(_, stem, suffixes)| {
            follows_word(prose, stem, |rest| {
                suffixes.iter().any(|suffix| {
                    rest.starts_with(suffix.as_bytes()) && is_word_boundary(rest.get(suffix.len()))
                })
            })
        })
        .map(|(label, _, _)| *label)
        .collect()
}

/// `(line, term, literal)` for each retired term a production literal of `code` spells.
fn literal_hits(code: &str) -> Vec<(usize, &'static str, String)> {
    source_scan::string_literals(code, SKIPPED)
        .into_iter()
        .flat_map(|(line, literal)| {
            prose(&literal)
                .map(|prose| matches(&prose))
                .unwrap_or_default()
                .into_iter()
                .map(move |term| (line, term, literal.clone()))
        })
        .collect()
}

/// The production files the scan reads: every file under `src/mesh` and
/// `src/function/mesh`, and the REPL's `mesh` module, without the test-only ones.
fn sources(root: &Path) -> Vec<PathBuf> {
    let src = root.join("src");
    let mut files =
        source_scan::rust_files(&[&src.join("mesh"), &src.join("function").join("mesh")]);
    files.extend(source_scan::module_files(&src.join("repl"), "mesh"));
    files.retain(|path| !source_scan::is_test_file(path));
    files
}

#[test]
fn the_matcher_reads_its_fixture() {
    let fixture = r#"
fn shown() {
    out("Announced again");
    out("sent as a knock");
    out("Sent over LXMF");
    out("held on a propagation \
         node for now");
    out("two links up");
    out("it linked twice");
    out("the link_id field");
    out("to {destination} now");
    out("the `destination` field");
    out("a destination_hash key");
    debug!("x announce y");
    let wire = b"an announce";
    let key = "announce";
    out("{shown} (link)");
    out("destination {hex}");
    out("{{destination}} field");
    out("\u{41}nnounced");
    out("{destination} now");
}
"#;
    let hits: Vec<(usize, &str)> = literal_hits(fixture)
        .into_iter()
        .map(|(line, term, _)| (line, term))
        .collect();
    assert_eq!(
        hits,
        [
            (3, "announce"),
            (4, "knock"),
            (5, "lxmf"),
            (6, "propagation node"),
            (8, "link"),
            (17, "link"),
            (18, "destination"),
            (19, "destination"),
            (20, "announce"),
        ],
        "the scan misreads its fixture"
    );
    assert_eq!(retired_terms("Over Reticulum"), ["reticulum"]);
    assert_eq!(retired_terms("to {destination}"), ["destination"]);
    assert!(retired_terms("`destination`").is_empty());
}

#[test]
fn no_production_mesh_string_spells_a_retired_term() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut read = 0;
    let mut reached = BTreeSet::new();
    let mut group_summary_seen = false;
    let mut counted: BTreeMap<(String, &str), usize> = BTreeMap::new();
    let mut hits = Vec::new();
    for path in sources(root) {
        let shown = source_scan::crate_relative(&path);
        assert!(!shown.starts_with("src/tui"), "the scan read {shown}");
        let code = source_scan::production_code(&path).join("\n");
        let literals = source_scan::string_literals(&code, SKIPPED);
        if !literals.is_empty() {
            reached.insert(shown.clone());
        }
        read += literals.len();
        group_summary_seen |= literals
            .iter()
            .any(|(_, literal)| literal == crate::repl::mesh::GROUPS[0].summary);
        for (line, term, literal) in literal_hits(&code) {
            *counted.entry((shown.clone(), term)).or_default() += 1;
            let listed = ALLOW
                .iter()
                .map(|&(file, listed, _)| (file, listed))
                .chain(PENDING.iter().map(|&(file, listed, _, _)| (file, listed)))
                .any(|(file, listed)| file == shown && listed == term);
            if !listed {
                hits.push(format!("{shown}:{line}: {term} in {literal:?}"));
            }
        }
    }

    assert!(read > 1000, "the scan read only {read} literals");
    for file in [
        "src/repl/mesh/help.rs",
        "src/repl/mesh.rs",
        "src/function/mesh/declarations.rs",
        "src/mesh/request/error.rs",
    ] {
        assert!(reached.contains(file), "the scan read no literal of {file}");
    }
    assert!(
        group_summary_seen,
        "the scan never read the first group's summary"
    );
    hits.sort();
    assert!(
        hits.is_empty(),
        "{} production mesh string(s) spell a retired term:\n{}",
        hits.len(),
        hits.join("\n")
    );
    let found = |file: &str, term: &str| {
        counted
            .get(&(file.to_string(), term))
            .copied()
            .unwrap_or_default()
    };
    let unused: Vec<_> = ALLOW
        .iter()
        .filter(|(file, term, _)| found(file, term) == 0)
        .collect();
    assert!(
        unused.is_empty(),
        "allowed entries no literal needs: {unused:?}"
    );
    let miscounted: Vec<String> = PENDING
        .iter()
        .filter_map(|&(file, term, _, count)| {
            let n = found(file, term);
            match n.cmp(&count) {
                Ordering::Equal => None,
                Ordering::Greater => Some(format!(
                    "{file} {term}: {n} hit(s), PENDING records {count}; reword the new ones"
                )),
                Ordering::Less if n == 0 => {
                    Some(format!("{file} {term}: no hit left; remove the entry"))
                }
                Ordering::Less => Some(format!(
                    "{file} {term}: {n} hit(s), PENDING records {count}; lower the count"
                )),
            }
        })
        .collect();
    assert!(
        miscounted.is_empty(),
        "pending counts are off:\n{}",
        miscounted.join("\n")
    );
}

#[test]
fn every_entry_is_listed_once_with_the_reason_its_list_takes() {
    for (file, term, why, count) in PENDING {
        assert!(
            PENDING_PASSES.contains(why),
            "{file} {term}: {why} is not a wording pass"
        );
        assert!(*count > 0, "{file} {term}: a count of 0 is a removed entry");
    }
    for (file, term, why) in ALLOW {
        assert!(
            !PENDING_PASSES.contains(why),
            "{file} {term} is pending, not allowed"
        );
    }
    let mut seen = BTreeSet::new();
    let listed = ALLOW
        .iter()
        .map(|(file, term, _)| (file, term))
        .chain(PENDING.iter().map(|(file, term, _, _)| (file, term)));
    for (file, term) in listed {
        assert!(
            RETIRED.iter().any(|(label, _, _)| label == term),
            "{file}: {term} is not a retired term"
        );
        assert!(seen.insert((file, term)), "{file} {term} is listed twice");
    }
}
