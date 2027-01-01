//! Opt-in doc lint for the TUI screenshots and gifs: the recording scripts in
//! `scripts/record-demos/`, the README hero image, and the wiki pages that show
//! them.
//!
//! The repo-only checks (every tape has a scenario and the reverse, the README
//! hero) always run. The wiki half runs only when `COYOTE_WIKI_DIR` points at a
//! coyote.wiki checkout; a relative value is resolved against the crate root:
//!
//! ```sh
//! COYOTE_WIKI_DIR=../coyote.wiki cargo test --test tui_docs_media
//! ```

mod common;

use std::collections::BTreeSet;
use std::env;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use common::source_scan::{read, repo_root};

const WIKI_DIR: &str = "COYOTE_WIKI_DIR";
const HERO: &str = "images/tui/hero.gif";
/// Pages that show no TUI picture by design: themes need third-party
/// downloads, and the others show no REPL.
const NO_TUI_PAGES: [&str; 3] = ["Themes.md", "Shell-Integrations.md", "Clients.md"];
/// REPL images with no TUI twin by design: Bash-Prompt-Helpers shows one
/// prompt-modal gif up top for all of its per-helper REPL stills, and Mesh
/// shows an envoy escalation as the REPL line the page describes.
const NO_TUI_IMAGES: [&str; 2] = [
    "images/tools/prompt-utils-",
    "images/mesh/envoy-question.gif",
];

fn wiki_dir() -> Option<PathBuf> {
    let value = env::var_os(WIKI_DIR)
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(value) = value else {
        eprintln!("skipping: {WIKI_DIR} unset; point it at a coyote.wiki checkout");
        return None;
    };
    let dir = repo_root().join(value);
    assert!(
        dir.join("TUI.md").is_file(),
        "{WIKI_DIR}={} has no TUI.md; point it at a coyote.wiki checkout",
        dir.display()
    );
    Some(dir)
}

fn demos() -> PathBuf {
    repo_root().join("scripts").join("record-demos")
}

fn stems(dir: &Path, ext: &str) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("list {}: {err}", dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()? != ext {
                return None;
            }
            Some(path.file_stem()?.to_string_lossy().into_owned())
        })
        .collect()
}

/// The wiki-relative image paths every tape writes, per the naming rule:
/// `<area>--<name>--repl` lands as `images/<area>/<file>`, `<area>--<name>`
/// as `images/<area>/tui-<file>`, any other tape as `images/tui/<file>`.
fn recorded_images() -> BTreeSet<String> {
    let mut images = BTreeSet::new();
    for tape in stems(&demos().join("tapes"), "tape") {
        let text = read(demos().join("tapes").join(format!("{tape}.tape")));
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(cmd), Some(file)) = (parts.next(), parts.next()) else {
                continue;
            };
            if !matches!(cmd, "Output" | "Screenshot") {
                continue;
            }
            let file = file.trim_matches('"');
            if !(file.ends_with(".gif") || file.ends_with(".png")) {
                continue;
            }
            let dest = match (tape.strip_suffix("--repl"), tape.split_once("--")) {
                (Some(_), Some((area, _))) => format!("images/{area}/{file}"),
                (None, Some((area, _))) => format!("images/{area}/tui-{file}"),
                (_, None) => format!("images/tui/{file}"),
            };
            images.insert(dest);
        }
    }
    images
}

/// Image targets in markdown, normalised to wiki-relative paths, in order,
/// with their line numbers.
fn image_refs(text: &str) -> Vec<(usize, String)> {
    let raw = "https://raw.githubusercontent.com/wiki/Dark-Alex-17/coyote/";
    let mut refs = Vec::new();
    for (no, line) in text.lines().enumerate() {
        let mut rest = line;
        while let Some(at) = rest.find("![") {
            rest = &rest[at + 2..];
            let Some(open) = rest.find("](") else { break };
            let after = &rest[open + 2..];
            let Some(close) = after.find(')') else { break };
            let target = after[..close].split_whitespace().next().unwrap_or("");
            let target = target.strip_prefix(raw).unwrap_or(target);
            let target = target.trim_start_matches("./").to_string();
            refs.push((no + 1, target));
            rest = &after[close..];
        }
    }
    refs
}

fn is_tui(path: &str) -> bool {
    path.starts_with("images/tui/")
        || path
            .rsplit('/')
            .next()
            .is_some_and(|f| f.starts_with("tui-"))
}

fn pages(wiki: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = fs::read_dir(wiki)
        .unwrap()
        .filter_map(|e| {
            let path = e.ok()?.path();
            (path.extension()? == "md").then(|| {
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    read(&path),
                )
            })
        })
        .collect();
    out.sort();
    out
}

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "coyote-docs-media-{label}-{}-{unique}",
            process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs record.sh with the given args, an empty dir as PATH and a wiki dir
/// that does not exist, so whatever the host has installed, the script
/// stops at its tool check before it takes the lock or makes /tmp/demo.
#[cfg(unix)]
fn run_record(args: &[&str]) -> std::process::Output {
    let empty = TempDir::new("record-path");
    process::Command::new("/bin/bash")
        .arg(demos().join("record.sh"))
        .args(args)
        .env("PATH", &empty.0)
        .env(WIKI_DIR, empty.0.join("no-such-wiki"))
        .output()
        .expect("run record.sh")
}

#[cfg(unix)]
#[test]
fn record_script_help_lists_every_tape_and_exits_zero() {
    let out = run_record(&["--help"]);
    assert!(out.status.success(), "record.sh --help failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("Usage: ") && stdout.contains("--wiki <wiki dir>"),
        "record.sh --help prints no usage line: {stdout}"
    );
    let intro = &stdout[..stdout.find("\nTapes:\n").expect("no Tapes: heading")];
    for needle in [
        "mesh--<name>--repl",
        "rnsd",
        "\"peer\"",
        "\"mesh\"",
        ".mesh messaging send",
        "\"mode\": \"worker\"",
        "coyote --worker",
    ] {
        assert!(
            intro.contains(needle),
            "record.sh --help does not say how to record a mesh tape ({needle:?}): {intro}"
        );
    }
    let listed: BTreeSet<String> = stdout
        .lines()
        .skip_while(|line| *line != "Tapes:")
        .skip(1)
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        listed,
        stems(&demos().join("tapes"), "tape"),
        "record.sh --help does not list exactly the tapes"
    );
}

#[cfg(unix)]
#[test]
fn record_script_rejects_bad_arguments_before_touching_anything() {
    let out = run_record(&["--wiki"]);
    assert_eq!(out.status.code(), Some(1), "--wiki with no dir: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--wiki needs a directory"),
        "--wiki with no dir gives no reason: {out:?}"
    );
    let out = run_record(&["--no-such-flag"]);
    assert_eq!(out.status.code(), Some(2), "unknown flag: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).starts_with("Usage: "),
        "unknown flag prints no usage on stderr: {out:?}"
    );
    let out = run_record(&["hero", "hero"]);
    assert_eq!(out.status.code(), Some(1), "a tape named twice: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "record.sh: tape named twice: hero\n",
        "a tape named twice is not refused before the tool checks: {out:?}"
    );
    let out = run_record(&["help"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "record.sh ran with no vhs on PATH: {out:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "record.sh: vhs is not on PATH\n",
        "a missing tool is not named: {out:?}"
    );
}

/// The user, host, `$HOME` and secret the leak scan runs under, so a planted
/// dump can show them without the developer's own values reaching the test.
#[cfg(unix)]
const PLANTED_USER: &str = "quokkauser";
#[cfg(unix)]
const PLANTED_HOST: &str = "wombathost";
#[cfg(unix)]
const PLANTED_HOME: &str = "/opt/quokka-home";
#[cfg(unix)]
const PLANTED_SECRET: (&str, &str) = ("DEMO_ACCESS_TOKEN", "Zp9vQ2mXr7Lw");

/// Sources leak_scan.sh the way record.sh does and scans the dump in `$2`,
/// with the demo ids in `$3` and the resolved demo HOME in `$4` taken out,
/// and its whitespace-free copy, printing one finding per line. When `$5`
/// names a demo HOME, the ids harvested from it and the box names its sbx
/// wrapper logged are passed as allowed.
#[cfg(unix)]
const LEAK_SCAN: &str = r#"set -euo pipefail
here="$1" demo=/tmp/demo run=/tmp/coyote-demo.planted demo_ids="$3" demo_real="$4"
source "$here/leak_scan.sh"
demo_names_dropped "$2" > "$2.scanned"
LC_ALL=C tr -d '[:space:]' < "$2.scanned" > "$2.squashed"
if [[ -n ${5:-} ]]; then
  harvest_ids "$5" > "$2.allowed"
  demo_box_names "$5" >> "$2.allowed"
  dump_leaks "$2.scanned" "$2.squashed" "$2.allowed"
else
  dump_leaks "$2.scanned" "$2.squashed"
fi
"#;

/// A clean environment with only the planted values and a PATH of `bin`,
/// which holds a `hostname` that prints the planted host, then the system
/// dirs, which the scan needs for grep and tr.
#[cfg(unix)]
fn planted_bash(bin: &Path, user: &str) -> process::Command {
    use std::os::unix::fs::PermissionsExt;

    let hostname = bin.join("hostname");
    fs::write(&hostname, format!("#!/bin/sh\necho {PLANTED_HOST}\n")).unwrap();
    fs::set_permissions(&hostname, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bash = process::Command::new("/bin/bash");
    bash.env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("USER", user)
        .env("HOME", PLANTED_HOME)
        .env(PLANTED_SECRET.0, PLANTED_SECRET.1);
    bash
}

#[cfg(unix)]
fn run_leak_scan(dump: &str, user: &str) -> process::Output {
    run_leak_scan_with(dump, user, "", "/tmp/demo")
}

#[cfg(unix)]
fn run_leak_scan_with(dump: &str, user: &str, demo_ids: &str, demo_real: &str) -> process::Output {
    run_leak_scan_full(dump, user, demo_ids, demo_real, None)
}

#[cfg(unix)]
fn run_leak_scan_in(dump: &str, user: &str, state: Option<&Path>) -> process::Output {
    run_leak_scan_full(dump, user, "", "/tmp/demo", state)
}

#[cfg(unix)]
fn run_leak_scan_full(
    dump: &str,
    user: &str,
    demo_ids: &str,
    demo_real: &str,
    state: Option<&Path>,
) -> process::Output {
    let dir = TempDir::new("leak-scan");
    let file = dir.0.join("dump.txt");
    fs::write(&file, dump).unwrap();
    let mut bash = planted_bash(&dir.0, user);
    bash.args(["-c", LEAK_SCAN, "leak-scan"])
        .arg(demos())
        .arg(&file)
        .args([demo_ids, demo_real]);
    if let Some(state) = state {
        bash.arg(state);
    }
    let out = bash.output().expect("run the leak scan");
    assert!(out.status.success(), "the leak scan failed: {out:?}");
    out
}

#[cfg(unix)]
fn leak_findings(dump: &str) -> String {
    String::from_utf8(run_leak_scan(dump, PLANTED_USER).stdout).unwrap()
}

#[cfg(unix)]
fn leak_findings_with_state(dump: &str, state: &Path) -> String {
    String::from_utf8(run_leak_scan_in(dump, PLANTED_USER, Some(state)).stdout).unwrap()
}

#[cfg(unix)]
fn plant(state: &Path, rel: &str, contents: &[u8]) {
    let path = state.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[cfg(unix)]
const PLANTED_PEER_ID: &str = "3f9c2a7be14d4c0e9b5a6d8f7e2c1b04";
#[cfg(unix)]
const PLANTED_PEER_IDENTITY: &str = "8a2d6f1c0b9e4d7a3c5e2f8b1d6a9c0e";
#[cfg(unix)]
const PLANTED_INSTANCE: &str = "c71e0a9d3b4f2e6a8d5c1b7f0e9a2d4c";
#[cfg(unix)]
const PLANTED_MESSAGE_ID: &str = "e2b94d7a1f0c6e3b8a5d2c9f4b7e1a06";
#[cfg(unix)]
const PLANTED_THREAD: &str = "6d0f3a8c2e1b9d4f7a5c0e2b8d6f1a39";
/// Held only in places the harvest must not read: a lock file and trust.yaml.
#[cfg(unix)]
const PLANTED_LOCK_HEX: &str = "a4c8e2f6b0d3a7c1e5f9b2d6a0c4e8f1";
#[cfg(unix)]
const PLANTED_TRUST_HEX: &str = "0b7d3f9a5c1e8b2d6f4a0c9e7b3d5f12";

/// The 128 hex chars of the planted peer's public key, which the harvest
/// must leave out though peers.json holds it.
#[cfg(unix)]
fn planted_public_key() -> String {
    "c4a1".repeat(32)
}

/// A demo HOME laid out as a mesh run leaves it: a peer table, the peer's
/// inbox and envoy memory, a lock and a trust list holding hex of their own,
/// and a doc the peer shared, whose sha256 is returned alongside it.
#[cfg(unix)]
fn planted_mesh_state() -> (TempDir, String) {
    use sha2::{Digest, Sha256};

    let state = TempDir::new("leak-scan-state");
    let public_key = planted_public_key();
    plant(
        &state.0,
        ".cache/coyote/mesh/peers.json",
        format!(
            "{{\"version\":2,\"peers\":[{{\"destination_hash\":\"{PLANTED_PEER_ID}\",\
             \"identity_hash\":\"{PLANTED_PEER_IDENTITY}\",\"name_hash\":\"6b1f0e9d8c7a5b4e3d2c\",\
             \"public_key\":\"{public_key}\",\"display_name\":\"peer\"}}]}}\n"
        )
        .as_bytes(),
    );
    plant(
        &state.0,
        ".cache/coyote/mesh/peers.json.lock",
        format!("{PLANTED_LOCK_HEX}\n").as_bytes(),
    );
    plant(
        &state.0,
        ".config/coyote/mesh/trust.yaml",
        format!("trusted:\n- identity: {PLANTED_TRUST_HEX}\n").as_bytes(),
    );
    plant(
        &state.0,
        &format!(".demo/peer/cache/mesh/inbound-{PLANTED_INSTANCE}.jsonl"),
        format!(
            "{{\"version\":3,\"id\":\"{PLANTED_MESSAGE_ID}\",\"peer_destination\":\"{PLANTED_PEER_ID}\",\
             \"peer_identity\":\"{PLANTED_PEER_IDENTITY}\",\"thread\":\"{PLANTED_MESSAGE_ID}\"}}\n"
        )
        .as_bytes(),
    );
    plant(
        &state.0,
        &format!(".demo/peer/cache/mesh/envoy-sessions/{PLANTED_INSTANCE}/record.yaml"),
        format!("version: 1\nidentity: {PLANTED_PEER_IDENTITY}\nthread: {PLANTED_THREAD}\n")
            .as_bytes(),
    );
    let doc = b"# Plan\n\nShip the parser first.\n";
    plant(&state.0, ".demo/peer/work/docs/plan.md", doc);
    let digest = format!("{:x}", Sha256::digest(doc));
    (state, digest)
}

#[cfg(unix)]
#[test]
fn leak_scan_lets_through_an_id_from_the_runs_mesh_state() {
    let (state, _) = planted_mesh_state();
    for id in [
        PLANTED_PEER_ID,
        PLANTED_PEER_IDENTITY,
        PLANTED_INSTANCE,
        PLANTED_MESSAGE_ID,
        PLANTED_THREAD,
    ] {
        let dump = format!("to {id}\n");
        let found = leak_findings_with_state(&dump, &state.0);
        assert!(
            found.is_empty(),
            "the id {id} from the run's own mesh stores was refused for: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_lets_through_a_shared_docs_digest_whole_and_wrapped() {
    let (state, digest) = planted_mesh_state();
    let whole = format!("sha256 {digest}\n");
    let wrapped = format!("sha256 {}\n{}\n", &digest[..54], &digest[54..]);
    for dump in [whole, wrapped] {
        let found = leak_findings_with_state(&dump, &state.0);
        assert!(
            found.is_empty(),
            "the digest of the run's own plan.md in {dump:?} was refused for: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_refuses_key_shapes_the_runs_state_does_not_list() {
    let (state, _) = planted_mesh_state();
    let cases = [
        "to b7e10d4c9a2f3e5b6c8d1a0f4e7b2c9d\n".to_string(),
        format!("token {}\n", "aB3".repeat(14)),
        format!("to {}5\n", &PLANTED_PEER_ID[..31]),
        format!("lock {PLANTED_LOCK_HEX}\n"),
        format!("trusted {PLANTED_TRUST_HEX}\n"),
        format!("key {}\n", planted_public_key()),
    ];
    for dump in cases {
        let found = leak_findings_with_state(&dump, &state.0);
        assert!(
            found.lines().any(|line| line == "a long key-like string"),
            "the leak scan let {dump:?} through as an id of the run; it found: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_never_harvests_ids_from_a_key_file() {
    let (state, _) = planted_mesh_state();
    let secret = "9d4e2b7a1c6f3e8d0b5a4c7e2f1d9b3a6c8e0f2d4b7a1c3e5f9d2b4a6c8e0f1d";
    for name in ["identity.key", "identity.key.new"] {
        plant(
            &state.0,
            &format!(".config/coyote/mesh/{name}"),
            format!("{secret}\n").as_bytes(),
        );
    }
    let dump = format!("key {secret}\n");
    let found = leak_findings_with_state(&dump, &state.0);
    assert!(
        found.lines().any(|line| line == "a long key-like string"),
        "the leak scan let {dump:?} through on a value only the identity key files hold; it found: {found:?}"
    );
}

#[cfg(unix)]
#[test]
fn leak_scan_lets_through_only_the_box_names_the_sbx_wrapper_logged() {
    let state = TempDir::new("leak-scan-boxes");
    let logged = "coyote-work-5e1a9c3f7b2d4e6a8c0f1b3d";
    let unlogged = "coyote-work-9b4d2f6a0c8e1a3f5d7b9c2e";
    plant(&state.0, ".demo/boxes", format!("{logged}\n").as_bytes());

    let found = leak_findings_with_state(&format!("box {logged}\n"), &state.0);
    assert!(
        found.is_empty(),
        "the box name {logged} the sbx wrapper logged was refused for: {found:?}"
    );
    let found = leak_findings_with_state(&format!("box {unlogged}\n"), &state.0);
    assert!(
        found.lines().any(|line| line == "a long key-like string"),
        "the leak scan let {unlogged}, which no box log lists, through; it found: {found:?}"
    );
    let found = leak_findings_with_state(&format!("box {logged} in {PLANTED_HOME}\n"), &state.0);
    assert!(
        found.lines().any(|line| line == "your $HOME"),
        "the leak scan let the real HOME through beside a logged box name; it found: {found:?}"
    );
}

/// The string between the first `"` after `prefix` and the next `"`.
fn quoted_after<'a>(text: &'a str, prefix: &str) -> &'a str {
    let at = text
        .find(prefix)
        .unwrap_or_else(|| panic!("no {prefix:?} line"));
    let rest = &text[at + prefix.len()..];
    let rest = &rest[rest.find('"').expect("no opening quote") + 1..];
    &rest[..rest.find('"').expect("no closing quote")]
}

#[cfg(unix)]
#[test]
fn leak_scan_refuses_every_kind_of_planted_leak() {
    let tape = stems(&demos().join("tapes"), "tape")
        .into_iter()
        .find(|name| name.contains("--"))
        .expect("no <area>--<name> tape");
    let fallback = quoted_after(&read(demos().join("mock_llm.py")), "FALLBACK_TEXT = ").to_string();
    let cases = vec![
        ("key sk-proj1234\n".to_string(), "sk-".to_string()),
        (
            format!("token {}\n", "aB3".repeat(14)),
            "a long key-like string".to_string(),
        ),
        (
            format!("signed in as {PLANTED_USER}\n"),
            "user name".to_string(),
        ),
        (
            format!("running on {PLANTED_HOST}\n"),
            "host name".to_string(),
        ),
        (
            format!("cd {PLANTED_HOME}/notes\n"),
            "your $HOME".to_string(),
        ),
        (
            "saved to /Us\ners/alice/notes\n".to_string(),
            "/Users/".to_string(),
        ),
        (format!("{tape}\n"), format!("the tape name {tape}")),
        (
            format!("{fallback}\n"),
            "the mock model's fallback reply".to_string(),
        ),
        (
            format!("export {}\n", PLANTED_SECRET.1),
            "a secret from the environment".to_string(),
        ),
    ];
    let (state, _) = planted_mesh_state();
    for (dump, finding) in cases {
        for found in [
            leak_findings(&dump),
            leak_findings_with_state(&dump, &state.0),
        ] {
            assert!(
                found.lines().any(|line| line == finding),
                "the leak scan let {dump:?} through without {finding:?}; it found: {found:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_refuses_every_hidden_mesh_entry() {
    for label in [
        "Health check",
        "health check",
        "setup wizard",
        "S setup",
        "p public nodes",
        "Network",
        "Invites",
        "Invite someone",
        "Connect with a code",
        "Accept a reply code",
    ] {
        let dump = format!("| {label} |\n");
        let found = leak_findings(&dump);
        let finding = format!("a hidden mesh entry: {label}");
        assert!(
            found.lines().any(|line| line == finding),
            "the leak scan let {dump:?} through without {finding:?}; it found: {found:?}"
        );
    }
    let found = leak_findings("Ask anyone on the wider network.\n");
    assert!(
        found.is_empty(),
        "ordinary text naming a network was refused for: {found:?}"
    );
}

#[cfg(unix)]
#[test]
fn leak_scan_passes_a_clean_dump() {
    let found = leak_findings("> What is a lexer?\nIt splits text into tokens.\n");
    assert!(found.is_empty(), "a clean dump was refused for: {found:?}");
}

#[cfg(unix)]
#[test]
fn leak_scan_passes_escalated_question_ids_and_nothing_shaped_like_them_elsewhere() {
    let id = "060b660e7eb44f39bbdead37f4b40f2a";
    let shown = format!(
        "answer with `.mesh envoy answer {id} \"<text>\"`\n\
         `.mesh envoy dismiss {id}`\n\
         1. you / reviewer (97342d75) asked 4s ago . expires in 6d . id {id}\n"
    );
    let found = leak_findings(&shown);
    assert!(
        found.is_empty(),
        "an escalated question id was refused: {found:?}"
    );
    for dump in [
        format!("token {id}\n"),
        format!(".mesh envoy answer {id}aB3\n"),
        format!(".mesh envoy answer {}\n", id.to_uppercase()),
    ] {
        let found = leak_findings(&dump);
        assert!(
            found.lines().any(|line| line == "a long key-like string"),
            "the leak scan let {dump:?} through as a question id; it found: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_passes_steering_user_ids_and_session_addresses_and_nothing_shaped_like_them_elsewhere()
{
    let user = "399800524630e60468463aed6759f348";
    let address = "7745c4814dc5ed9e5523bdfc5bb442dc";
    let shown = format!(
        "This lets you (user ID {user}) steer your working model.\n\
         Granted you steering, bound 6 per hour (your default). \
         .mesh steering revoke user {user} takes it back.\n  \
         you / reviewer  user ID {user}  session address {address}  settled 4s ago\n\
         {user} this node . {} . trusted 2s ago\n",
        &user[..8]
    );
    let found = leak_findings(&shown);
    assert!(
        found.is_empty(),
        "a steering user ID or session address was refused: {found:?}"
    );
    for dump in [
        format!("token {user}\n"),
        format!("address {address}\n"),
        format!("(user ID {user}aB3)\n"),
        format!("session address {address}_x\n"),
        format!(".mesh steering revoke user {user}-1\n"),
        format!("(user ID {})\n", user.to_uppercase()),
        format!("session address {}\n", address.to_uppercase()),
        format!("{user} that node . {} . trusted\n", &user[..8]),
        format!("{user}aB3 this node . {} . trusted\n", &user[..8]),
        format!(
            "{} this node . {} . trusted\n",
            user.to_uppercase(),
            &user[..8]
        ),
    ] {
        let found = leak_findings(&dump);
        assert!(
            found.lines().any(|line| line == "a long key-like string"),
            "the leak scan let {dump:?} through as a steering hash; it found: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_passes_steer_handles_and_nothing_shaped_like_them_elsewhere() {
    let user = "399800524630e60468463aed6759f348";
    let address = "7745c4814dc5ed9e5523bdfc5bb442dc";
    let id = "NTFhN2NhNjA5ZTY0NDBkZWFiZTcxMDc0NmJlNjg2YTM";
    let handle = format!("steer:{user}:{address}:{id}");
    let (head, tail) = handle.split_at(70);
    let shown = format!(
        "> mesh__answer_steer({{\"steer\":\"{handle}\",\"answer\":\"Yes\"}})\n\
         Call mesh__answer_steer {{\"steer\": \"{head}    \n\
         {tail}\", \"answer\": \"Yes, go ahead.\"}}\n"
    );
    let found = leak_findings(&shown);
    assert!(found.is_empty(), "a steer handle was refused: {found:?}");
    for dump in [
        format!("token {user}:{address}:{id}\n"),
        format!("{handle}aB3\n"),
        format!("steer:{user}0:{address}:{id}\n"),
        format!("steer:{}:{address}:{id}\n", user.to_uppercase()),
        format!("steer:{user}:{}:{id}\n", address.to_uppercase()),
        format!("{head}\n\n{tail}\n"),
    ] {
        let found = leak_findings(&dump);
        assert!(
            found.lines().any(|line| line == "a long key-like string"),
            "the leak scan let {dump:?} through as a steer handle; it found: {found:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn leak_scan_skips_a_user_name_the_fixtures_show_and_says_so() {
    let out = run_leak_scan("model: demo:demo-model\n", "demo");
    let found = String::from_utf8_lossy(&out.stdout);
    assert!(
        !found.lines().any(|line| line == "user name"),
        "the user demo was flagged on a dump of fixture text: {found:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("leak_scan: not checking for user name demo: the fixtures show it"),
        "skipping the user name check printed no warning: {stderr:?}"
    );
}

/// A worker tape shows the task ids and hashes its own mesh minted, and an
/// inbox path under the demo HOME as macOS resolves it; nothing else of
/// either shape gets through.
#[cfg(unix)]
#[test]
fn leak_scan_passes_the_ids_the_demo_mesh_minted_and_the_resolved_demo_home_only() {
    let task = "e9515f299db241a0962541899eef1dad";
    let worker = "63a07f3c14c4aa74911af2cc5d985928";
    let ids = format!("{task}\n{worker}\n");
    let resolved = "/private/tmp/demo";
    let findings = |dump: &str| {
        String::from_utf8(run_leak_scan_with(dump, PLANTED_USER, &ids, resolved).stdout).unwrap()
    };
    let shown = format!(
        "Task {task}: `.mesh task list` follows it\n\
         file: notes.md (94 B) -> {resolved}/.cache/coyote/mesh/inbox/{worker}/notes.md\n"
    );
    let found = findings(&shown);
    assert!(
        found.is_empty(),
        "the demo's own ids or home were refused: {found:?}"
    );
    for (dump, finding) in [
        (
            format!("Task {}\n", "0123456789abcdef".repeat(2)),
            "a long key-like string",
        ),
        ("cd /private/tmp/notes\n".to_string(), "/private/tmp"),
    ] {
        let found = findings(&dump);
        assert!(
            found.lines().any(|line| line == finding),
            "the leak scan let {dump:?} through without {finding:?}; it found: {found:?}"
        );
    }
    let found = leak_findings(&shown);
    for finding in ["/private/tmp", "a long key-like string"] {
        assert!(
            found.lines().any(|line| line == finding),
            "with no demo ids or resolved home the scan let {shown:?} through without {finding:?}"
        );
    }
}

#[test]
fn launcher_passes_only_the_pinned_env_and_demo_dirs() {
    let script = read(demos().join("record.sh"));
    let start = script
        .find("exec env -i \\\\\n")
        .expect("the launcher no longer runs env -i");
    let body = &script[start..];
    let body = &body[body.find('\n').unwrap() + 1..body.find("alt_keys.py").unwrap()];
    let vars: Vec<(&str, &str)> = body
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .collect();
    let names: Vec<&str> = vars.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "PATH",
            "HOME",
            "TERM",
            "LANG",
            "LC_ALL",
            "TZ",
            "SHELL",
            "EDITOR",
            "VISUAL",
            "COYOTE_CONFIG_DIR",
            "COYOTE_CACHE_DIR",
        ],
        "the launcher's env -i list changed"
    );
    let conf = quoted_after(&script, "\ndemo=/tmp/demo\nconf=").to_string();
    for (name, value) in vars {
        if !matches!(name, "HOME" | "COYOTE_CONFIG_DIR" | "COYOTE_CACHE_DIR") {
            continue;
        }
        let value = value
            .trim_end_matches('\\')
            .trim()
            .trim_matches('\'')
            .replace("$conf", &conf)
            .replace("$demo", "/tmp/demo");
        assert!(
            value == "/tmp/demo" || value.starts_with("/tmp/demo/"),
            "the launcher's {name} is {value}, outside /tmp/demo"
        );
    }
}

/// The body of the shell function `name` in record.sh, from its opening line
/// to the closing brace at the start of a line.
fn shell_function(script: &str, name: &str) -> String {
    let start = script
        .find(&format!("\n{name}() {{\n"))
        .unwrap_or_else(|| panic!("record.sh has no {name} function"));
    let body = &script[start + 1..];
    body[..body.find("\n}\n").expect("unclosed function") + 2].to_string()
}

/// A mesh tape starts rnsd and a second Coyote. A triggered peer, a REPL or a
/// worker, runs on the demo config and cache dirs. A steps peer runs under the
/// env mesh_peer.py builds, under its own HOME, and on the filmed session's
/// config and cache dirs only when it is a same-user peer. The rnsd stays off
/// the LAN.
#[test]
fn mesh_tape_processes_stay_in_the_demo_home_and_off_the_network() {
    let script = read(demos().join("record.sh"));
    let peer = shell_function(&script, "start_peer") + &shell_function(&script, "start_steps_peer");
    for needle in [
        "COYOTE_CONFIG_DIR=\"$conf\"",
        "COYOTE_CACHE_DIR=\"$demo/.cache/coyote\"",
        "--model peer:demo-model",
        "peer_args=\"$binary --worker\"",
        "--mode worker",
        "\"${coyote[@]}\" \"$binary\" --worker)",
        "same_user_peer \"$here/scenarios/$name.json\"",
        "--config-dir \"$conf\" --cache-dir \"$demo/.cache/coyote\"",
        "--dir \"$meta/peer\"",
    ] {
        assert!(
            peer.contains(needle),
            "the mesh peer is not started with {needle}:\n{peer}"
        );
    }
    let driver = read(demos().join("mesh_peer.py"));
    let env = &driver[driver.find("def child_env(").expect("no child_env")..];
    let env = &env[..env.find("\n\n\n").unwrap()];
    for needle in [
        "\"HOME\": os.path.join(peer_dir, \"home\")",
        "\"PATH\": \"/usr/bin:/bin:/usr/sbin:/sbin\"",
        "config_dir or os.path.join(peer_dir, \"config\")",
        "cache_dir or os.path.join(peer_dir, \"cache\")",
    ] {
        assert!(env.contains(needle), "child_env lacks {needle:?}:\n{env}");
    }
    for (function, port) in [("start_rnsd", "$rnsd_port"), ("start_steps_rnsd", "$port")] {
        let rnsd = shell_function(&script, function);
        let config =
            &rnsd[rnsd.find("[reticulum]").expect("no rnsd config")..rnsd.find("\nEOF\n").unwrap()];
        for needle in [
            "enable_transport = No",
            "share_instance = Yes",
            &format!("shared_instance_port = {port}"),
        ] {
            assert!(
                config.contains(needle),
                "the {function} config lacks {needle:?}:\n{config}"
            );
        }
        assert!(
            config.trim_end().ends_with("[interfaces]"),
            "the {function} config names an interface:\n{config}"
        );
    }
}

/// Runs record.sh's functions `names` in bash with the demo dir at `demo`
/// and the tape's rnsd on port 4242, then `call` with `args` as `$@`.
#[cfg(unix)]
fn run_record_functions(
    names: &[&str],
    demo: &Path,
    call: &str,
    args: &[&OsStr],
) -> process::Output {
    let script = read(demos().join("record.sh"));
    let functions: String = names
        .iter()
        .map(|name| shell_function(&script, name) + "\n")
        .collect();
    process::Command::new("/bin/bash")
        .arg("-c")
        .arg(format!(
            "set -euo pipefail\n{functions}demo=\"{}\" rnsd_port=4242\n{call} \"$@\"\n",
            demo.display()
        ))
        .arg("record-functions")
        .args(args)
        .output()
        .expect("run record.sh's functions")
}

#[cfg(unix)]
#[test]
fn mesh_config_adds_the_scenario_mesh_keys_and_a_peer_client_only_for_a_peer() {
    let dir = TempDir::new("mesh-config");
    let scenario = dir.0.join("scenario.json");
    fs::write(
        &scenario,
        r#"{"mesh": {"worker": {"enabled": true, "profiles": [{"name": "review", "macro": ["Review it."]}]}}}"#,
    )
    .unwrap();
    let clients = "model: demo:demo-model\nclients:\n  - type: openai-compatible\n    name: demo\n";
    let mesh = "mesh:\n  enabled: true\n  rnsd:\n    port: 4242\n  worker: {\"enabled\": true, \"profiles\": [{\"name\": \"review\", \"macro\": [\"Review it.\"]}]}\n";
    let config = dir.0.join("config.yaml");
    let write = |port: Option<&str>| {
        fs::write(&config, clients).unwrap();
        let mut args = vec![dir.0.as_os_str(), scenario.as_os_str()];
        args.extend(port.map(OsStr::new));
        let out = run_record_functions(&["write_mesh_config"], &dir.0, "write_mesh_config", &args);
        assert!(out.status.success(), "write_mesh_config failed: {out:?}");
        read(&config)
    };

    assert_eq!(
        write(None),
        format!("{clients}{mesh}"),
        "a tape with no peer gets a peer client or loses the scenario's mesh keys"
    );
    let with_peer = write(Some("5151"));
    assert!(
        with_peer.starts_with("model: demo:demo-model\nclients:\n  - type: openai-compatible\n    name: peer\n    api_base: 'http://127.0.0.1:5151/v1'\n"),
        "a tape with a peer gets no peer client first in its clients list:\n{with_peer}"
    );
    assert!(
        with_peer.ends_with(&format!("    name: demo\n{mesh}")),
        "a tape with a peer loses the demo client or the scenario's mesh keys:\n{with_peer}"
    );
}

#[cfg(unix)]
#[test]
fn the_scenario_peer_object_picks_the_hidden_peer_and_its_mode() {
    let dir = TempDir::new("scenario-peer");
    let peer_mode = |scenario: &Path| {
        run_record_functions(
            &["die", "scenario_peer"],
            &dir.0,
            "scenario_peer",
            &[scenario.as_os_str()],
        )
    };
    for (name, expected) in [
        ("mesh--envoy-question--repl", "repl\n"),
        ("mesh--work-grants", "no\n"),
        ("mesh--work-task", "worker\n"),
    ] {
        let out = peer_mode(&demos().join("scenarios").join(format!("{name}.json")));
        assert!(
            out.status.success(),
            "scenario_peer failed on {name}: {out:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name}.json"
        );
    }
    let broken = dir.0.join("broken.json");
    fs::write(&broken, "{\"peer\": ").unwrap();
    let out = peer_mode(&broken);
    assert_eq!(
        out.status.code(),
        Some(1),
        "an unreadable scenario passed: {out:?}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .ends_with("record.sh: broken.json is not readable JSON\n"),
        "an unreadable scenario is not named: {out:?}"
    );
    let unknown = dir.0.join("unknown.json");
    fs::write(&unknown, r#"{"peer": {"mode": "relay"}}"#).unwrap();
    let out = peer_mode(&unknown);
    assert_eq!(
        out.status.code(),
        Some(1),
        "an unknown peer mode passed: {out:?}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .ends_with("record.sh: unknown.json has peer.mode relay, not repl or worker\n"),
        "an unknown peer mode is not named: {out:?}"
    );

    let record = shell_function(&read(demos().join("record.sh")), "record");
    for needle in [
        "peer=\"$(scenario_peer \"$scenario\")\"",
        "if [[ $peer == repl ]]; then\n      mkdir -p \"$meta/peer\"",
        "[[ $peer == no ]] || start_peer \"$name\" \"$peer\"",
        "if [[ $peer != no ]]; then\n    [[ -z \"$peer_failed\" ]]",
        "if [[ $peer == worker ]]; then\n    grep -qx joined",
        "elif [[ $peer == repl ]]; then\n    grep -qx sent",
    ] {
        assert!(
            record.contains(needle),
            "record.sh does not tie the hidden peer and its checks to the scenario's peer object ({needle:?}):\n{record}"
        );
    }
}

/// The ids the leak check lets through come from the tape's own mesh state:
/// the worker's start line, the work queue and the inbox dirs, and nothing
/// else the peer printed or the mesh cache holds.
#[cfg(unix)]
#[test]
fn leak_check_lets_through_only_the_ids_the_tape_mesh_minted() {
    let dir = TempDir::new("demo-ids");
    let tape = dir.0.join("tape");
    let mesh = tape.join(".cache").join("coyote").join("mesh");
    let [worker, user, task, instance, other] =
        ["a", "b", "c", "d", "e"].map(|digit| digit.repeat(32));
    fs::create_dir_all(tape.join(".demo")).unwrap();
    fs::create_dir_all(mesh.join("work")).unwrap();
    fs::create_dir_all(mesh.join("inbox").join(&instance).join(&worker)).unwrap();
    fs::write(
        tape.join(".demo").join("peer.log"),
        format!("seen {other}\nWorker up at session address {worker} (user ID {user}); SIGTERM or Ctrl-C stops it.\n"),
    )
    .unwrap();
    fs::write(
        mesh.join("work").join("queue.json"),
        format!("{{\"tasks\": [{{\"id\": \"{task}\"}}]}}"),
    )
    .unwrap();
    fs::write(
        mesh.join("peers.json"),
        format!("{{\"peer\": \"{other}\"}}"),
    )
    .unwrap();
    let ids = |tape: &Path| {
        let out = run_record_functions(
            &["demo_mesh_ids"],
            &dir.0,
            "demo_mesh_ids",
            &[tape.as_os_str()],
        );
        assert!(out.status.success(), "demo_mesh_ids failed: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let mut expected = [&worker, &user, &task, &instance];
    expected.sort();
    assert_eq!(
        ids(&tape),
        expected.map(|id| format!("{id}\n")).concat(),
        "demo_mesh_ids did not print exactly the worker's hashes, the task and the inbox dirs"
    );
    assert_eq!(
        ids(&dir.0.join("no-mesh")),
        "",
        "a tape with no mesh state has ids to let through"
    );

    let check = shell_function(&read(demos().join("record.sh")), "check_leaks");
    for needle in [
        "demo_ids=\"$(demo_mesh_ids \"$run/$name\")\"",
        "demo_names_dropped \"$dump\" > \"$scanned\"",
        "tr -d '[:space:]' < \"$scanned\"",
        "dump_leaks \"$scanned\" \"$squashed\"",
    ] {
        assert!(
            check.contains(needle),
            "check_leaks does not scan the dump with the demo's own names taken out ({needle:?}):\n{check}"
        );
    }
}

/// In worker mode mesh_peer.py types nothing: it starts the worker once the
/// screen log shows the start text, notes `joined` when the worker says it
/// is up, and stops it with SIGTERM, which a REPL peer never gets.
#[cfg(unix)]
#[test]
fn mesh_peer_runs_a_worker_until_sigterm_and_types_nothing() {
    let dir = TempDir::new("mesh-peer-worker");
    let path = |name: &str| dir.0.join(name);
    fs::write(path("screen.log"), "Granted you work\n").unwrap();
    fs::write(
        path("worker.sh"),
        format!(
            "trap 'echo stopped > {}; exit 0' TERM\necho 'Worker up at session address 1234 (user ID 5678)'\nwhile read -r -t 1 line || true; do\n  [[ -z \"$line\" ]] || echo \"typed $line\" >> {}\ndone\n",
            path("stopped").display(),
            path("typed").display()
        ),
    )
    .unwrap();
    let peer = |extra: &[&str]| {
        let mut command = process::Command::new("python3");
        command
            .arg(demos().join("mesh_peer.py"))
            .args(["--mode", "worker", "--log"])
            .arg(path("peer.log"))
            .arg("--status")
            .arg(path("peer.status"))
            .arg("--watch")
            .arg(path("screen.log"))
            .args([
                "--start-after",
                "Granted",
                "--joined",
                "Worker up at session address ",
            ])
            .args(extra)
            .args(["--", "/bin/bash"])
            .arg(path("worker.sh"));
        command
    };

    let out = peer(&["--send", "hello"])
        .output()
        .expect("run mesh_peer.py");
    assert_eq!(
        out.status.code(),
        Some(2),
        "worker mode took a send line: {out:?}"
    );

    let mut child = peer(&[]).spawn().expect("start mesh_peer.py");
    let joined = (0..200).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::read_to_string(path("peer.status")).is_ok_and(|status| status == "joined\n")
    });
    assert!(joined, "mesh_peer.py never noted the worker joined");
    let pid = child.id().to_string();
    let killed = process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success(), "could not signal mesh_peer.py");
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "mesh_peer.py did not stop its worker cleanly: {status:?}"
    );
    assert!(
        path("stopped").exists(),
        "the worker was not stopped with SIGTERM"
    );
    assert!(
        !path("typed").exists(),
        "mesh_peer.py typed into the worker"
    );
}

#[test]
fn record_script_and_mock_agree_on_the_log_markers() {
    let mock = read(demos().join("mock_llm.py"));
    let record = read(demos().join("record.sh"));
    let scan = read(demos().join("leak_scan.sh"));
    assert_eq!(
        quoted_after(&mock, "FALLBACK_TEXT = "),
        quoted_after(&scan, "fallback_text="),
        "leak_scan.sh looks for a different fallback reply than the mock sends"
    );
    for (mock_side, record_side) in [
        (r#"summary = "<FALLBACK>""#, "grep -q '^reply <FALLBACK>'"),
        (r#"\nreply %s\n"#, "grep -q '^reply <FALLBACK>'"),
        (r#""unused %s\n""#, "grep -q '^unused '"),
        (r#"+ "done\n""#, "grep -q '^done$'"),
    ] {
        assert!(
            mock.contains(mock_side),
            "mock_llm.py no longer writes {mock_side:?}"
        );
        assert!(
            record.contains(record_side),
            "record.sh no longer checks {record_side:?}"
        );
    }
}

/// Runs the Python `script` with the demo scripts importable and `args` as
/// `sys.argv[1:]`, and returns what it printed.
#[cfg(unix)]
fn run_python(script: &str, args: &[&Path]) -> String {
    let out = process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .args(args)
        .env("PYTHONPATH", demos())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(out.status.success(), "python3 failed: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Runs the record.sh function `name` with `prelude` before it and `call` after,
/// `$1` onwards being `args`.
#[cfg(unix)]
fn run_record_function(name: &str, prelude: &str, call: &str, args: &[&Path]) -> process::Output {
    let body = shell_function(&read(demos().join("record.sh")), name);
    process::Command::new("/bin/bash")
        .arg("-c")
        .arg(format!("set -euo pipefail\n{prelude}\n{body}\n{call}\n"))
        .arg(name)
        .args(args)
        .output()
        .expect("run bash")
}

#[cfg(unix)]
#[test]
fn screen_text_spaces_a_move_along_the_same_row_and_breaks_a_move_to_another() {
    let dir = TempDir::new("screen-text");
    let raw = dir.0.join("raw");
    fs::write(
        &raw,
        "\x1b[3;1H\x1b[1mJoined\x1b[0m\x1b[3;8Hthe\x1b[3;12Hmesh\x1b[4;1Hnext",
    )
    .unwrap();
    let out = process::Command::new("/bin/bash")
        .args(["-c", r#"source "$1/leak_scan.sh" && screen_text "$2""#])
        .arg("screen-text")
        .arg(demos())
        .arg(&raw)
        .output()
        .expect("run screen_text");
    assert!(out.status.success(), "screen_text failed: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\nJoined the mesh\nnext"
    );
}

/// A `capture` reply fits only once its regex is found in some message, not
/// only the last, and its tool call carries what the regex matched.
#[cfg(unix)]
#[test]
fn mock_capture_fits_once_found_in_any_message_and_fills_the_tool_call() {
    let dir = TempDir::new("mock-capture");
    let scenario = dir.0.join("scenario.json");
    fs::write(
        &scenario,
        r#"{"replies": [{"match": "answer it", "capture": "steer:[0-9a-f]+",
            "tool_calls": [{"name": "mesh__answer_steer", "arguments": {"steer": "{captured}"}}]}]}"#,
    )
    .unwrap();
    let printed = run_python(
        r#"import json, sys, mock_llm
scenario = mock_llm.Scenario(sys.argv[1])
print(json.dumps(scenario.pick([{"role": "user", "content": "answer it"}])))
reply, captured = scenario.pick([
    {"role": "assistant", "content": "handed steer:ab12"},
    {"role": "user", "content": "answer it"},
])
print(captured)
print(scenario.tool_calls(reply, captured)[0]["function"]["arguments"])
"#,
        &[&scenario],
    );
    assert_eq!(
        printed,
        "[null, null]\nsteer:ab12\n{\"steer\": \"steer:ab12\"}\n"
    );
}

/// A peer object with `"same_user": true` makes a same-user peer, which runs on
/// the dirs it is given; any other value, or none, keeps the peer's own dirs.
/// The tapes where the filmed user grants steering to themselves have a
/// same-user peer; a tape that grants it to another person does not.
#[cfg(unix)]
#[test]
fn a_same_user_peer_runs_on_the_filmed_session_s_dirs() {
    let dir = TempDir::new("peer-same-user");
    let same_user = |body: &str| {
        let scenario = dir.0.join("scenario.json");
        fs::write(&scenario, body).unwrap();
        run_record_function("same_user_peer", "", r#"same_user_peer "$1""#, &[&scenario])
            .status
            .success()
    };
    assert!(same_user(r#"{"peer": {"same_user": true}}"#));
    assert!(!same_user(r#"{"peer": {"same_user": false}}"#));
    assert!(!same_user(r#"{"peer": {"same_user": "yes"}}"#));
    assert!(!same_user(r#"{"peer": {"session": "ben"}}"#));
    for name in [
        "mesh--steering",
        "mesh--steering--repl",
        "mesh--envoy-question--repl",
    ] {
        let scenario = demos().join("scenarios").join(format!("{name}.json"));
        let out = run_record_function("same_user_peer", "", r#"same_user_peer "$1""#, &[&scenario]);
        assert!(out.status.success(), "{name} has no same-user peer");
    }

    let peer_dir = dir.0.join("peer");
    let printed = run_python(
        r#"import sys, mesh_peer
own = mesh_peer.child_env(sys.argv[1])
shared = mesh_peer.child_env(sys.argv[1], "/demo/conf", "/demo/cache")
print(own["COYOTE_CONFIG_DIR"] == sys.argv[1] + "/config", own["COYOTE_CACHE_DIR"] == sys.argv[1] + "/cache")
print(shared["COYOTE_CONFIG_DIR"], shared["COYOTE_CACHE_DIR"], shared["HOME"] == sys.argv[1] + "/home")
"#,
        &[&peer_dir],
    );
    assert_eq!(printed, "True True\n/demo/conf /demo/cache True\n");
}

/// The scenario's `mesh` string goes into the filmed session's mesh block, each
/// line under it; one that is not a string, or that sets more than a steering:
/// block, is refused.
#[cfg(unix)]
#[test]
fn the_scenario_s_mesh_string_joins_the_demo_config_s_mesh_block() {
    let dir = TempDir::new("mesh-config");
    let mesh_yaml = dir.0.join("mesh.yaml");
    let write = |scenario: &Path| {
        run_record_function(
            "write_mesh_blocks",
            "",
            r#"write_mesh_blocks "$1" "$2/peer.json" "$2/mesh.yaml" 4242"#,
            &[scenario, &dir.0],
        )
    };

    let out = write(&demos().join("scenarios").join("mesh--steering.json"));
    assert!(out.status.success(), "write_mesh_blocks failed: {out:?}");
    assert_eq!(
        fs::read_to_string(&mesh_yaml).unwrap(),
        "mesh:\n  display_name: \"ada\"\n  rnsd: {port: 4242}\n  steering:\n    enabled: true\n"
    );

    for (body, refusal) in [
        (
            r#"{"peer": {}, "mesh": {"steering": {"enabled": true}}}"#,
            "\"mesh\" must be a string of YAML lines",
        ),
        (
            r#"{"peer": {}, "mesh": "steering:\n  enabled: true\nrnsd:\n  port: 1\n"}"#,
            "\"mesh\" may set only a steering: block, not rnsd",
        ),
    ] {
        let scenario = dir.0.join("refused.json");
        fs::write(&scenario, body).unwrap();
        let out = write(&scenario);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(refusal),
            "{out:?}"
        );
    }
}

#[test]
fn every_tape_has_a_scenario_and_every_scenario_a_tape() {
    let tapes = stems(&demos().join("tapes"), "tape");
    let scenarios = stems(&demos().join("scenarios"), "json");
    assert!(!tapes.is_empty(), "no tapes in scripts/record-demos/tapes");
    assert_eq!(tapes, scenarios, "tapes and scenarios must pair up by name");
    for name in &scenarios {
        let text = read(demos().join("scenarios").join(format!("{name}.json")));
        assert!(
            text.trim_start().starts_with(['[', '{']),
            "{name}.json is not JSON"
        );
    }
}

#[test]
fn record_script_says_how_to_rerun_it() {
    let script = read(demos().join("record.sh"));
    assert!(
        script.contains("# Usage:"),
        "record.sh has no usage comment"
    );
    assert!(
        script.contains("--wiki"),
        "record.sh usage does not name --wiki"
    );
    let contributing = read(repo_root().join("CONTRIBUTING.md"));
    assert!(
        contributing.contains("scripts/record-demos/record.sh --wiki"),
        "CONTRIBUTING.md does not show the record.sh command"
    );
}

/// The leak scan reads only Coyote's output, so a tape may type while shown
/// only once Coyote is running: from the `Type` that starts the launcher,
/// alone or as the last command of an `&&` chain, until the `Ctrl+D` that
/// quits it. Before that, and after it, keys go to the bare shell, so they
/// must sit inside `Hide`. The tapes listed here film the shell on purpose
/// and may show the launcher being typed.
const SHOWN_SHELL_TAPES: [&str; 1] = ["rag--coyote-rag"];

#[test]
fn no_tape_types_at_the_shell_while_shown() {
    for name in stems(&demos().join("tapes"), "tape") {
        let tape = read(demos().join("tapes").join(format!("{name}.tape")));
        let mut shown = true;
        let mut in_coyote = false;
        for (number, line) in tape.lines().enumerate() {
            let line = line.trim();
            let directive = line.split_whitespace().next().unwrap_or("");
            match directive {
                "Hide" => shown = false,
                "Show" => shown = true,
                "Ctrl+D" => in_coyote = false,
                _ if directive.starts_with("Type") => {
                    let text = line[directive.len()..].trim().trim_matches(['"', '\'']);
                    let command = text.rsplit("&& ").next().unwrap_or(text);
                    let launches = command == "coyote-demo"
                        || command.starts_with("coyote-demo ")
                        || command.starts_with("coyote ");
                    let allowed =
                        in_coyote || (launches && SHOWN_SHELL_TAPES.contains(&name.as_str()));
                    assert!(
                        !shown || allowed,
                        "{name}.tape:{} types {text:?} at the shell while shown; put it inside Hide",
                        number + 1
                    );
                    in_coyote |= launches;
                }
                "Enter" => assert!(
                    !shown || in_coyote,
                    "{name}.tape:{} presses Enter at the shell while shown; put it inside Hide",
                    number + 1
                ),
                _ => {}
            }
        }
    }
}

/// A `--repl` tape films the REPL twin of a TUI tape, so it must start the
/// REPL, and its images must not look like TUI images to `is_tui`, or the
/// twin check would pair a REPL image with itself.
#[test]
fn repl_tapes_start_the_repl_and_name_no_tui_image() {
    for name in stems(&demos().join("tapes"), "tape") {
        let tape = read(demos().join("tapes").join(format!("{name}.tape")));
        let repl = name.ends_with("--repl");
        let starts_repl = tape
            .lines()
            .any(|line| line.trim().starts_with("Type") && line.contains("coyote-demo --repl"));
        assert_eq!(
            starts_repl, repl,
            "{name}.tape: only a tape named <area>--<name>--repl may run coyote-demo --repl, and it must"
        );
        if !repl {
            continue;
        }
        for line in tape.lines() {
            let mut parts = line.split_whitespace();
            if let (Some("Output" | "Screenshot"), Some(file)) = (parts.next(), parts.next()) {
                assert!(
                    !file.trim_matches('"').starts_with("tui-"),
                    "{name}.tape writes {file}, which the wiki checks would take for a TUI image"
                );
            }
        }
    }
}

#[test]
fn readme_leads_with_the_tui_and_keeps_the_repl_as_the_alternative() {
    let readme = read(repo_root().join("README.md"));
    let refs = image_refs(&readme);
    let first = refs
        .iter()
        .find(|(_, target)| target.starts_with("images/"))
        .expect("README shows no wiki image");
    assert_eq!(first.1, HERO, "README's first picture must be the TUI hero");
    let hero_at = readme.find(HERO).unwrap();
    let repl_at = readme
        .find("images/agents/sql.gif")
        .expect("README dropped the REPL gif");
    assert!(hero_at < repl_at, "the REPL gif comes before the TUI hero");
    let between = &readme[hero_at..repl_at];
    for needle in ["--repl", "ui: repl", "AIChat", "preference"] {
        assert!(
            between.contains(needle),
            "README's TUI/REPL sentence lacks {needle:?}"
        );
    }
    assert_eq!(
        readme.matches("personal preference").count(),
        1,
        "README states the TUI/REPL equivalence more than once"
    );
}

#[test]
fn every_recorded_image_is_on_the_wiki_and_shown_on_a_page() {
    let Some(wiki) = wiki_dir() else { return };
    let mut shown: BTreeSet<String> = BTreeSet::new();
    for (_, text) in pages(&wiki) {
        shown.extend(image_refs(&text).into_iter().map(|(_, p)| p));
    }
    shown.extend(
        image_refs(&read(repo_root().join("README.md")))
            .into_iter()
            .map(|(_, p)| p),
    );
    let recorded = recorded_images();
    assert!(recorded.contains(HERO), "no tape records the README hero");
    for image in &recorded {
        assert!(
            wiki.join(image).is_file(),
            "a tape records {image} but the wiki lacks it"
        );
        assert!(
            shown.contains(image),
            "{image} is recorded but no page shows it"
        );
    }
    for image in shown.iter().filter(|p| is_tui(p)) {
        assert!(
            recorded.contains(image),
            "{image} is shown but no tape records it"
        );
        assert!(
            wiki.join(image).is_file(),
            "{image} is shown but missing from the wiki"
        );
    }
}

#[test]
fn tui_page_shows_every_listed_area_in_its_section() {
    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join("TUI.md"));
    let mut heading = String::new();
    let mut placed: Vec<(String, String)> = Vec::new();
    for line in page.lines() {
        if line.starts_with('#') {
            heading = line.trim_start_matches('#').trim().to_string();
        }
        for (_, target) in image_refs(line) {
            placed.push((heading.clone(), target));
        }
    }
    let expect = [
        ("Layout", "images/tui/main-screen.png"),
        ("Layout", "images/tui/todo.gif"),
        ("Key help", "images/tui/help.png"),
        ("Composer", "images/tui/multiline.gif"),
        ("Command palette", "images/tui/palette.gif"),
        ("Transcript rows", "images/tui/tool-fold.gif"),
        ("Shell commands", "images/tui/bang-cmd.gif"),
        ("Diagrams", "images/tui/diagrams.gif"),
        ("Charts", "images/tui/chart.png"),
        ("Math", "images/tui/math.png"),
        ("Rewind", "images/tui/sessions.gif"),
        ("Tasks pop-up", "images/tui/tasks.png"),
        ("Transcript view", "images/tui/pager-copy.gif"),
        ("Transcript view", "images/tui/threads-tasks.gif"),
    ];
    for (section, image) in expect {
        assert!(
            placed.iter().any(|(h, t)| h == section && t == image),
            "TUI.md does not show {image} under {section:?}; placed: {placed:?}"
        );
    }
}

#[test]
fn tui_and_repl_pages_state_the_equivalence() {
    let Some(wiki) = wiki_dir() else { return };
    for page in ["TUI.md", "REPL.md"] {
        let text = read(wiki.join(page));
        let intro: String = text.lines().take(30).collect::<Vec<_>>().join("\n");
        for needle in ["--repl", "ui: repl", "AIChat", "personal preference"] {
            assert!(intro.contains(needle), "{page}'s opening lacks {needle:?}");
        }
    }
}

#[test]
fn every_repl_image_has_its_tui_twin_shown_first() {
    let Some(wiki) = wiki_dir() else { return };
    let mut missing = Vec::new();
    for (name, text) in pages(&wiki) {
        if NO_TUI_PAGES.contains(&name.as_str()) {
            continue;
        }
        let refs = image_refs(&text);
        // Each REPL image needs a TUI image within the few lines before it,
        // or sits right under a REPL image that has one.
        let mut last_tui: Option<usize> = None;
        let mut last_paired: Option<usize> = None;
        for (line, target) in &refs {
            if is_tui(target) {
                last_tui = Some(*line);
                continue;
            }
            if NO_TUI_IMAGES.iter().any(|skip| target.starts_with(skip)) {
                continue;
            }
            let near_tui =
                last_tui.is_some_and(|t| line - t <= 8 && last_paired.is_none_or(|p| p < t));
            let chained = last_paired.is_some_and(|p| p + 1 == *line);
            if near_tui || chained {
                last_paired = Some(*line);
            } else {
                missing.push(format!("{name}:{line} {target}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "REPL images with no TUI image right before them: {missing:#?}"
    );
}
