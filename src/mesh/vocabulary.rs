//! The mesh glossary held to every string a user can read: no production string literal
//! under `src/mesh`, `src/repl/mesh`, `src/function/mesh` and `src/config/mesh*.rs` spells
//! a retired term, except the files `ALLOW` justifies. Log and assert macros are skipped (a
//! developer reads those), and so is a literal that is one bare token as written, with no
//! whitespace and no brace, which is a key, a file name or a wire value.
//!
//! The mesh screen under `src/tui/popups/mesh` is held to the same terms and to
//! `SCREEN_RETIRED` as well, the words its rows dropped while the REPL still prints them.
//!
//! The terms are plain literals here: this file is test-gated, so no production scan,
//! this one included, reads it back.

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

/// Terms the mesh screen no longer spells though the REPL's output still does: a session is
/// seen, not heard, and is known by its user ID.
const SCREEN_RETIRED: &[(&str, &str, &[&str])] = &[
    ("heard", "heard", &[""]),
    ("mesh key", "mesh key", &["", "s"]),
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

/// `(file, term, why)` for a term a file may spell for good: a wire or JSON key, a config
/// key, a verb or flag name, a log target, a model-facing machine value, or text the
/// protocol requires.
const ALLOW: &[(&str, &str, &str)] = &[
    (
        "src/config/mesh_config.rs",
        "announce",
        "the `.info` row names the config key mesh.announce",
    ),
    (
        "src/config/mesh_config.rs",
        "rnsd",
        "the startup refusals name the config keys mesh.rnsd.instance and mesh.rnsd.port",
    ),
    (
        "src/config/mesh_envoy.rs",
        "link",
        "the envoy prompt's Via value, a model-facing machine value",
    ),
    (
        "src/mesh/service_install.rs",
        "reticulum",
        "the steps by hand link the upstream install guide, which the user opens by that name",
    ),
    (
        "src/mesh/service_install.rs",
        "rnsd",
        "the steps by hand name the program the user starts, as typed at a shell",
    ),
    (
        "src/mesh/service_restart.rs",
        "rnsd",
        "the scheduled task name the relay script registers, which a restart must name exactly",
    ),
    (
        "src/repl/mesh/help.rs",
        "reticulum",
        "the overview names what the mesh runs on, once",
    ),
    (
        "src/repl/mesh/network.rs",
        "reticulum",
        "the steps by hand name the config section [reticulum] the settings go under",
    ),
    (
        "src/repl/mesh/network.rs",
        "rnsd",
        "the preview names the program behind the mesh service once, so its config can be found",
    ),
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
    matches_in(RETIRED, prose)
}

fn matches_in(terms: &[(&'static str, &str, &[&str])], prose: &str) -> Vec<&'static str> {
    terms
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
    literal_hits_in(code, RETIRED)
}

/// `(line, term, literal)` for each of `terms` a production literal of `code` spells.
fn literal_hits_in(
    code: &str,
    terms: &[(&'static str, &str, &[&str])],
) -> Vec<(usize, &'static str, String)> {
    source_scan::string_literals(code, SKIPPED)
        .into_iter()
        .flat_map(|(line, literal)| {
            prose(&literal)
                .map(|prose| matches_in(terms, &prose))
                .unwrap_or_default()
                .into_iter()
                .map(move |term| (line, term, literal.clone()))
        })
        .collect()
}

/// The production files the scan reads: every file under `src/mesh` and
/// `src/function/mesh`, the REPL's `mesh` module, the `src/config/mesh*.rs` files that
/// hold the mesh config and `src/config/rns_block.rs`, without the test-only ones.
fn sources(root: &Path) -> Vec<PathBuf> {
    let src = root.join("src");
    let mut files =
        source_scan::rust_files(&[&src.join("mesh"), &src.join("function").join("mesh")]);
    files.extend(source_scan::module_files(&src.join("repl"), "mesh"));
    let config = src.join("config");
    files.extend(
        source_scan::rust_files(&[&config])
            .into_iter()
            .filter(|path| {
                path.parent() == Some(config.as_path())
                    && path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("mesh"))
            }),
    );
    files.push(config.join("rns_block.rs"));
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
                .any(|&(file, listed, _)| file == shown && listed == term);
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
}

#[test]
fn the_scan_reads_the_invite_setup_network_and_service_modules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read: BTreeSet<String> = sources(root)
        .iter()
        .map(|path| source_scan::crate_relative(path))
        .collect();
    for file in [
        "src/mesh/service_install.rs",
        "src/mesh/public_nodes.rs",
        "src/mesh/service_restart.rs",
        "src/repl/mesh/network.rs",
        "src/repl/mesh/service_restart.rs",
        "src/mesh/invite.rs",
        "src/mesh/invites.rs",
        "src/mesh/doctor.rs",
        "src/mesh/setup.rs",
        "src/mesh/overview.rs",
        "src/repl/mesh/invite.rs",
        "src/repl/mesh/doctor.rs",
        "src/repl/mesh/setup.rs",
        "src/repl/mesh/overview.rs",
        "src/config/mesh_block.rs",
        "src/config/rns_block.rs",
    ] {
        assert!(read.contains(file), "the scan does not read {file}");
    }
}

#[test]
fn every_allowed_entry_is_a_retired_term_listed_once() {
    let mut seen = BTreeSet::new();
    for (file, term, _) in ALLOW {
        assert!(
            RETIRED.iter().any(|(label, _, _)| label == term),
            "{file}: {term} is not a retired term"
        );
        assert!(seen.insert((file, term)), "{file} {term} is listed twice");
    }
}

#[test]
fn no_mesh_screen_string_spells_a_retired_term() {
    let terms: Vec<_> = RETIRED.iter().chain(SCREEN_RETIRED).copied().collect();
    let fixture =
        "fn shown() {\n    out(\"Quiet, last heard\");\n    out(\"Rotate the mesh key\");\n}\n";
    let fixture_terms: Vec<&str> = literal_hits_in(fixture, &terms)
        .into_iter()
        .map(|(_, term, _)| term)
        .collect();
    assert_eq!(fixture_terms, ["heard", "mesh key"]);

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let screen = root.join("src").join("tui").join("popups").join("mesh");
    let mut read = 0;
    let mut reached = BTreeSet::new();
    let mut hits = Vec::new();
    for path in source_scan::rust_files(&[&screen]) {
        if source_scan::is_test_file(&path) {
            continue;
        }
        let shown = source_scan::crate_relative(&path);
        let code = source_scan::production_code(&path).join("\n");
        let literals = source_scan::string_literals(&code, SKIPPED);
        if !literals.is_empty() {
            reached.insert(shown.clone());
        }
        read += literals.len();
        for (line, term, literal) in literal_hits_in(&code, &terms) {
            hits.push(format!("{shown}:{line}: {term} in {literal:?}"));
        }
    }

    assert!(read > 500, "the scan read only {read} literals");
    for file in [
        "src/tui/popups/mesh/tabs/me.rs",
        "src/tui/popups/mesh/tabs/requests.rs",
    ] {
        assert!(reached.contains(file), "the scan read no literal of {file}");
    }
    hits.sort();
    assert!(
        hits.is_empty(),
        "{} mesh screen string(s) spell a retired term:\n{}",
        hits.len(),
        hits.join("\n")
    );
}
