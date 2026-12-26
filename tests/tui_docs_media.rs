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
/// prompt-modal gif up top for all of its per-helper REPL stills.
const NO_TUI_IMAGES: [&str; 1] = ["images/tools/prompt-utils-"];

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

/// Sources leak_scan.sh the way record.sh does and scans the dump in `$2`
/// and its whitespace-free copy, printing one finding per line. When `$3`
/// names a demo HOME, the ids harvested from it are passed as allowed.
#[cfg(unix)]
const LEAK_SCAN: &str = r#"set -euo pipefail
here="$1" demo=/tmp/demo run=/tmp/coyote-demo.planted
source "$here/leak_scan.sh"
LC_ALL=C tr -d '[:space:]' < "$2" > "$2.squashed"
if [[ -n ${3:-} ]]; then
  harvest_ids "$3" > "$2.allowed"
  dump_leaks "$2" "$2.squashed" "$2.allowed"
else
  dump_leaks "$2" "$2.squashed"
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
    run_leak_scan_in(dump, user, None)
}

#[cfg(unix)]
fn run_leak_scan_in(dump: &str, user: &str, state: Option<&Path>) -> process::Output {
    let dir = TempDir::new("leak-scan");
    let file = dir.0.join("dump.txt");
    fs::write(&file, dump).unwrap();
    let mut bash = planted_bash(&dir.0, user);
    bash.args(["-c", LEAK_SCAN, "leak-scan"])
        .arg(demos())
        .arg(&file);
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
