//! Black-box coverage of the mesh overview, through the real `coyote` binary in a pty:
//!
//! - Bare `.mesh` prints a one-screen summary of where this session stands on the mesh
//!   and what to do next; `.mesh help` keeps the command list, so the two differ.
//! - With the mesh off the overview says so and its next step is `.mesh on`.
//! - With the mesh on it names this session and counts the requests to be trusted.
//! - A count whose store cannot be read degrades to "not known"; the rest still renders.
//! - The overview is read-only: running it twice prints the same thing and changes nothing.
//! - Under `command_prefix: slash`, `/mesh` renders it and every command it names uses `/`.
//!   With the mesh on, its `Next:` line names a `/mesh` command as well.
//! - The `.help` row for `.mesh` reads "Show where this session stands on the mesh and what
//!   to do next".
//! - No retired mesh term (the `mesh::vocabulary` list) appears in the overview.
//!
//! No live mesh service is needed: the node joins through a loopback listener this test
//! owns, held silent, like `mesh_access_requests_walk_repl.rs`. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime};

use expectrl::{Any, Eof, Expect, Regex};
use sha2::{Digest, Sha256};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Probe, Target, answer_cursor_queries,
    spawn_repl, utf8_text, wait_for, wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";
const NAME_HASH: &str = "ea4f596696414cef9e38";
const OVERVIEW_ROW: &str = "Show where this session stands on the mesh and what to do next";

/// The retired terms of `mesh::vocabulary`, as whole words.
const RETIRED: &[&str] = &[
    "destination",
    "session hash",
    "user hash",
    "identity hash",
    "name hash",
    "announce",
    "announced",
    "announcing",
    "propagation node",
    "lxmd",
    "lxmf",
    "msgpack",
    "reticulum",
    "rnsd",
    "store-and-forward",
    "shared instance",
    "knock",
    "knocks",
    "path request",
    "link",
];

fn silent_relay() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut sink = [0u8; 1024];
                while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
            });
        }
    });
    port
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_bytes(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// One request to be trusted, as the cache keeps it.
fn request_record(secs_ago: u64) -> String {
    let user = uuid::Uuid::new_v4().simple().to_string();
    let mut hasher = Sha256::new();
    hasher.update(hex_bytes(NAME_HASH));
    hasher.update(hex_bytes(&user));
    let session = hex(&hasher.finalize()[..16]);
    let at = SystemTime::now() - Duration::from_secs(secs_ago);
    let at = chrono::DateTime::<chrono::Utc>::from(at)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    format!(
        r#"{{"version":2,"received_at":"{at}","identity_hash":"{user}","destination_hash":"{session}","name_hash":"{NAME_HASH}","display_name":null,"intro":"hello","hops":0}}"#
    )
}

struct Setup {
    mesh_on: bool,
    slash: bool,
}

fn new_probe(label: &str, setup: &Setup) -> Probe {
    let probe = Probe::fresh("coyote-mesh-overview", label);
    let mut config = DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true");
    if setup.slash {
        config = config.setting("command_prefix: slash");
    }
    config
        .append(&format!(
            "save_session: false\n\
             mesh:\n\
             \x20 enabled: {}\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {}}}\n",
            setup.mesh_on,
            silent_relay()
        ))
        .write(&probe.config_dir);
    probe
}

fn requests_path(probe: &Probe) -> PathBuf {
    probe.dirs().cache.join("mesh").join("knocks.jsonl")
}

fn plant(probe: &Probe, records: &[String]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = requests_path(probe);
    fs::write(&path, records.join("\n") + "\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Starts the REPL and returns it with the 8-hex session address the join line names
/// (empty with the mesh off).
fn start(probe: &Probe, mesh_on: bool) -> (Target, String) {
    let mut cmd = coyote_command(&probe.dirs());
    cmd.args(["--repl", "--session", "probe"]);
    cmd.env("XDG_CACHE_HOME", &probe.temp_root)
        .env("TERM", "xterm-256color")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&probe.home_dir);
    let mut session = spawn_repl(cmd);
    let mut address = String::new();
    if mesh_on {
        let joined = wait_for_text(&mut session, JOINED_PATTERN);
        let at = joined.rfind('(').expect("the join line names the address");
        address = joined[at + 1..at + 9].to_string();
    }
    wait_for(&mut session, SESSION_PROMPT);
    (session, address)
}

fn exit_clean(session: &mut Target, prefix: char) {
    session
        .send(format!("{prefix}exit\r"))
        .expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits");
    let _ = session.get_process().wait();
}

/// Sends `line` and returns the plain text printed up to the next prompt, without the
/// echo and without the prompt.
fn run(session: &mut Target, line: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([Regex(SESSION_PROMPT), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for the prompt after {line:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        asked |= answer_cursor_queries(session, &involved);
        let prompt_seen = captures.get(0).unwrap_or_default() != CURSOR_POSITION_QUERY_BYTES;
        seen.extend_from_slice(&involved);
        if prompt_seen && asked {
            let text = utf8_text(&seen).replace('\r', "");
            let mut lines: Vec<&str> = text.lines().collect();
            if !lines.is_empty() {
                lines.remove(0);
            }
            lines.pop();
            return lines.join("\n");
        }
    }
}

fn retired_terms_in(text: &str) -> Vec<&'static str> {
    let lower = text.to_ascii_lowercase();
    RETIRED
        .iter()
        .copied()
        .filter(|term| {
            lower.match_indices(term).any(|(at, _)| {
                let before = lower[..at].chars().next_back();
                let after = lower[at + term.len()..].chars().next();
                !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
        .collect()
}

fn content_lines(text: &str) -> usize {
    text.lines().filter(|l| !l.trim().is_empty()).count()
}

/// Mesh off: bare `.mesh` is a short overview that says the mesh is off and that
/// `.mesh on` is the next step; it is not the `.mesh help` command list; running it
/// twice prints the same thing (read-only), and no retired term appears.
#[test]
fn bare_mesh_with_the_mesh_off_is_an_overview_pointing_at_mesh_on() {
    let setup = Setup {
        mesh_on: false,
        slash: false,
    };
    let probe = new_probe("off", &setup);
    let (mut session, _) = start(&probe, false);

    let overview = run(&mut session, ".mesh");
    let again = run(&mut session, ".mesh");
    let help = run(&mut session, ".mesh help");
    exit_clean(&mut session, '.');

    eprintln!("{overview}");
    let mut failures = Vec::new();
    let lower = overview.to_ascii_lowercase();
    if !lower.contains("off") {
        failures.push("the overview does not say the mesh is off".to_string());
    }
    if !overview.contains(".mesh on") {
        failures.push("the next step does not name `.mesh on`".to_string());
    }
    if lower.contains("unknown .mesh command") {
        failures.push("bare `.mesh` is refused as an unknown command".to_string());
    }
    if overview.trim() == help.trim() {
        failures.push("bare `.mesh` prints the same as `.mesh help`".to_string());
    }
    if content_lines(&overview) > 40 {
        failures.push(format!(
            "the overview is longer than one screen: {} lines",
            content_lines(&overview)
        ));
    }
    if overview.trim() != again.trim() {
        failures.push(format!("a second `.mesh` differs:\n{again}"));
    }
    let retired = retired_terms_in(&overview);
    if !retired.is_empty() {
        failures.push(format!("retired terms: {retired:?}"));
    }
    assert!(failures.is_empty(), "{}\n\n{overview}", failures.join("\n"));
}

/// Mesh on, two requests waiting: the overview names this session, says it is on the
/// mesh, counts the two requests to be trusted, offers a next step, stays one screen,
/// and spells no retired term.
#[test]
fn bare_mesh_with_the_mesh_on_counts_the_requests_and_names_the_session() {
    let setup = Setup {
        mesh_on: true,
        slash: false,
    };
    let probe = new_probe("on", &setup);
    plant(&probe, &[request_record(60), request_record(600)]);
    let (mut session, address) = start(&probe, true);

    let overview = run(&mut session, ".mesh");
    let help = run(&mut session, ".mesh help");
    exit_clean(&mut session, '.');

    eprintln!("{overview}");
    let mut failures = Vec::new();
    let lower = overview.to_ascii_lowercase();
    if !overview.contains(&address) {
        failures.push(format!(
            "the overview does not name this session ({address})"
        ));
    }
    if lower.contains("mesh is off") {
        failures.push("the overview says the mesh is off".to_string());
    }
    let request_line = overview
        .lines()
        .find(|l| l.to_ascii_lowercase().contains("request"));
    match request_line {
        Some(line) if line.contains('2') => {}
        other => failures.push(format!("the requests count is not 2: {other:?}")),
    }
    if !lower.contains("next") {
        failures.push("the overview offers no next step".to_string());
    }
    if overview.trim() == help.trim() {
        failures.push("bare `.mesh` prints the same as `.mesh help`".to_string());
    }
    if content_lines(&overview) > 40 {
        failures.push(format!(
            "the overview is longer than one screen: {} lines",
            content_lines(&overview)
        ));
    }
    let retired = retired_terms_in(&overview);
    if !retired.is_empty() {
        failures.push(format!("retired terms: {retired:?}"));
    }
    assert!(failures.is_empty(), "{}\n\n{overview}", failures.join("\n"));
}

/// A store that cannot be read degrades its count to "not known"; the overview still
/// renders and the REPL keeps going.
#[test]
fn bare_mesh_degrades_an_unreadable_count_to_not_known() {
    let setup = Setup {
        mesh_on: true,
        slash: false,
    };
    let probe = new_probe("degrade", &setup);
    plant(&probe, &[request_record(60)]);
    let (mut session, address) = start(&probe, true);
    fs::set_permissions(requests_path(&probe), fs::Permissions::from_mode(0o000)).unwrap();

    let overview = run(&mut session, ".mesh");
    let after = run(&mut session, ".mesh help");
    fs::set_permissions(requests_path(&probe), fs::Permissions::from_mode(0o600)).unwrap();
    exit_clean(&mut session, '.');

    eprintln!("{overview}");
    let mut failures = Vec::new();
    if !overview.to_ascii_lowercase().contains("not known") {
        failures.push("no count reads \"not known\"".to_string());
    }
    if !overview.contains(&address) {
        failures.push("the rest of the overview did not render".to_string());
    }
    if after.trim().is_empty() {
        failures.push("the REPL stopped answering after the overview".to_string());
    }
    assert!(failures.is_empty(), "{}\n\n{overview}", failures.join("\n"));
}

/// Under `command_prefix: slash`, `/mesh` renders the overview and every command it
/// names is spelled with `/`.
#[test]
fn slash_mesh_renders_the_overview_with_slash_commands() {
    let setup = Setup {
        mesh_on: false,
        slash: true,
    };
    let probe = new_probe("slash", &setup);
    let (mut session, _) = start(&probe, false);

    let overview = run(&mut session, "/mesh");
    let help = run(&mut session, "/mesh help");
    exit_clean(&mut session, '/');

    eprintln!("{overview}");
    let mut failures = Vec::new();
    if !overview.contains("/mesh on") {
        failures.push("the next step does not name `/mesh on`".to_string());
    }
    if overview.contains(".mesh") {
        failures.push("the overview names a `.mesh` command under the slash prefix".to_string());
    }
    if overview.trim() == help.trim() {
        failures.push("bare `/mesh` prints the same as `/mesh help`".to_string());
    }
    assert!(failures.is_empty(), "{}\n\n{overview}", failures.join("\n"));
}

/// Under `command_prefix: slash` with the mesh on and a request waiting, the `Next:` line
/// names a `/mesh` command and no line names a `.mesh` one.
#[test]
fn slash_mesh_with_the_mesh_on_names_a_slash_command_as_the_next_step() {
    let setup = Setup {
        mesh_on: true,
        slash: true,
    };
    let probe = new_probe("slash-on", &setup);
    plant(&probe, &[request_record(60)]);
    let (mut session, address) = start(&probe, true);

    let overview = run(&mut session, "/mesh");
    exit_clean(&mut session, '/');

    eprintln!("{overview}");
    let mut failures = Vec::new();
    if !overview.contains(&address) {
        failures.push(format!("the overview is not the on block ({address})"));
    }
    match overview
        .lines()
        .find(|l| l.trim_start().starts_with("Next:"))
    {
        Some(next) if next.contains("`/mesh ") => {}
        other => failures.push(format!("the next step is not a `/mesh` command: {other:?}")),
    }
    if overview.contains(".mesh") {
        failures.push("the overview names a `.mesh` command under the slash prefix".to_string());
    }
    assert!(failures.is_empty(), "{}\n\n{overview}", failures.join("\n"));
}

/// `.help` lists `.mesh` with the overview's description.
#[test]
fn help_lists_mesh_with_the_overview_description() {
    let setup = Setup {
        mesh_on: false,
        slash: false,
    };
    let probe = new_probe("help-row", &setup);
    let (mut session, _) = start(&probe, false);
    let help = run(&mut session, ".help");
    exit_clean(&mut session, '.');

    let row = help
        .lines()
        .find(|l| l.trim_start().starts_with(".mesh ") || l.trim() == ".mesh");
    assert!(
        row.is_some_and(|row| row.contains(OVERVIEW_ROW)),
        "the `.mesh` row: {row:?}\n\n{help}"
    );
}

/// Joined, then `.mesh off`: the overview follows the live state, says off and points at
/// `.mesh on`; after `.mesh on` it says on again.
#[test]
fn bare_mesh_follows_mesh_off_and_mesh_on_at_the_prompt() {
    let setup = Setup {
        mesh_on: true,
        slash: false,
    };
    let probe = new_probe("toggle", &setup);
    let (mut session, address) = start(&probe, true);

    session.send(".mesh off --yes\r").unwrap();
    wait_for_text(&mut session, r"it stays off for the rest of this run");
    wait_for(&mut session, SESSION_PROMPT);
    let off = run(&mut session, ".mesh");
    session.send(".mesh on --yes\r").unwrap();
    wait_for_text(&mut session, JOINED_PATTERN);
    wait_for(&mut session, SESSION_PROMPT);
    let on = run(&mut session, ".mesh");
    exit_clean(&mut session, '.');

    eprintln!("{off}\n---\n{on}");
    let mut failures = Vec::new();
    if !off.to_ascii_lowercase().contains("off") || !off.contains(".mesh on") {
        failures.push(format!(
            "after `.mesh off` the overview is not the off block:\n{off}"
        ));
    }
    if off.contains(&address) {
        failures.push("the off block still names the session address".to_string());
    }
    if !on.contains(&address) || on.to_ascii_lowercase().contains("mesh: off") {
        failures.push(format!(
            "after `.mesh on` the overview is not the on block:\n{on}"
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
