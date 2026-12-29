//! Black-box coverage of small mesh UX behaviours through the real `coyote` binary in a
//! pty, asserting the exact sentences the REPL prints:
//!
//! - `.mesh invite accept <text that is no code>` says it is not an invite or reply code
//!   and never that the code is cut off.
//! - An invite made with `--expires 2h` lists as `in 2h`, not `in 1h`.
//! - The `.mesh on --fresh` preview counts the invites still open,
//!   `` (N still open: `.mesh invite list`) ``, and drops the note when none are open.
//! - `.mesh doctor` after `.mesh off` in a session set to start does not tell the user to
//!   set `mesh.enabled`, which is already true.
//! - `.mesh doctor <who>` with a reply code waiting for that session (a `connects.jsonl`
//!   row) has a `reply code` check pointing at the reply code, never "try again in a
//!   minute"; with no row there is no such check.
//! - `.mesh setup` refuses a `mesh: {...}` flow mapping before its first question.
//! - The overview's connection line names the mesh service's address once.
//! - A fetch that gets no answer while a reply code waits for that session warns once
//!   that the session has not accepted it, and leaves the row on file.
//!
//! No live mesh service is needed: the node joins through a loopback listener this test
//! owns, held silent. Seen sessions and pending connections are planted in the cache
//! before the REPL starts. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use expectrl::{Any, Eof, Expect, Regex};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Probe, Target, answer_cursor_queries,
    spawn_repl, utf8_text, wait_for, wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";

/// A seen session on this Coyote's protocol.
const PEER: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";

const NOT_A_CODE: &str = "This is not an invite or reply code. Codes start with `mesh-`; check that you copied all of it.";
const RESEND: &str =
    "Send them the reply code again: `.mesh connect <code>` with their invite code shows it again.";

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

/// A fresh install whose `mesh:` block is `block` (with `{port}` replaced by a silent
/// relay's port); returns the probe and the port.
fn probe_with(label: &str, block: &str) -> (Probe, u16) {
    let probe = Probe::fresh("coyote-mesh-ux", label);
    let port = silent_relay();
    DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "save_session: false\n{}",
            block.replace("{port}", &port.to_string())
        ))
        .write(&probe.config_dir);
    (probe, port)
}

fn block_style(mesh_on: bool) -> String {
    format!(
        "mesh:\n\
         \x20 enabled: {mesh_on}\n\
         \x20 announce: false\n\
         \x20 rnsd: {{port: {{port}}}}\n"
    )
}

fn start(probe: &Probe, mesh_on: bool) -> Target {
    let mut cmd = coyote_command(&probe.dirs());
    cmd.args(["--repl", "--session", "probe"]);
    cmd.env("XDG_CACHE_HOME", &probe.temp_root)
        .env("TERM", "xterm-256color")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&probe.home_dir);
    let mut session = spawn_repl(cmd);
    if mesh_on {
        wait_for_text(&mut session, JOINED_PATTERN);
    }
    wait_for(&mut session, SESSION_PROMPT);
    session
}

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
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

fn mesh_dir(probe: &Probe) -> std::path::PathBuf {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    mesh
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn peer_identity() -> String {
    PEER.chars().rev().collect()
}

/// Plants `PEER` in the table of seen sessions, seen a minute ago.
fn plant_seen_peer(probe: &Probe) {
    let now = now_secs();
    let row = format!(
        r#"{{"destination_hash":"{PEER}","identity_hash":"{identity}","name_hash":"","display_name":null,"protocol_version":{PROTOCOL},"first_seen":{{"secs_since_epoch":{f},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{l},"nanos_since_epoch":0}}}}"#,
        identity = peer_identity(),
        f = now - 120,
        l = now - 60,
    );
    let path = mesh_dir(probe).join("peers.json");
    fs::write(&path, format!(r#"{{"version":2,"peers":[{row}]}}"#)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The protocol version the doctor's seen-session test plants as compatible.
const PROTOCOL: u16 = 1;

/// Plants a pending connection to `PEER`, as `.mesh connect` files one.
fn plant_pending_connection(probe: &Probe) {
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let path = mesh_dir(probe).join("connects.jsonl");
    fs::write(
        &path,
        format!(
            "{{\"version\":1,\"destination\":\"{PEER}\",\"identity\":\"{}\",\"scope\":\"session\",\"created\":\"{created}\"}}\n",
            peer_identity()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Turns the mesh off at the prompt and returns what it printed.
fn mesh_off(session: &mut Target) -> String {
    session.send(".mesh off --yes\r").unwrap();
    let text = wait_for_text(session, r"it stays off for the rest of this run");
    wait_for(session, SESSION_PROMPT);
    text
}

/// A text that is no code at all is called that, not "cut off".
#[test]
fn a_text_that_is_no_code_is_refused_as_no_code() {
    let (probe, _) = probe_with("not-a-code", &block_style(false));
    let mut session = start(&probe, false);
    let garbage = run(&mut session, ".mesh invite accept garbage");
    let after = run(&mut session, ".mesh help");
    exit_clean(&mut session);

    eprintln!("{garbage}");
    assert!(garbage.contains(NOT_A_CODE), "{garbage}");
    assert!(!garbage.contains("cut off"), "{garbage}");
    assert!(!after.trim().is_empty(), "the REPL stopped answering");
}

/// A two-hour invite lists as `in 2h`; the fresh preview counts the
/// invites still open, and drops the note once none are.
#[test]
fn a_two_hour_invite_lists_in_2h_and_the_fresh_preview_counts_open_invites() {
    let (probe, _) = probe_with("invites", &block_style(true));
    let mut session = start(&probe, true);
    let two = run(&mut session, ".mesh invite --expires 2h --label two");
    let other = run(&mut session, ".mesh invite --label other");
    let list = run(&mut session, ".mesh invite list");
    let off = mesh_off(&mut session);

    session.send(".mesh on --fresh\r").unwrap();
    let preview = utf8_text(&wait_for(&mut session, r"\(y/N\)"));
    session.send("n\r").unwrap();
    wait_for(&mut session, SESSION_PROMPT);

    let code_two = code_in(&two);
    let code_other = code_in(&other);
    let cancel_a = run(&mut session, &format!(".mesh invite cancel {code_two}"));
    let cancel_b = run(&mut session, &format!(".mesh invite cancel {code_other}"));
    session.send(".mesh on --fresh\r").unwrap();
    let preview_none = utf8_text(&wait_for(&mut session, r"\(y/N\)"));
    session.send("n\r").unwrap();
    wait_for(&mut session, SESSION_PROMPT);
    exit_clean(&mut session);

    eprintln!(
        "--- list\n{list}\n--- off\n{off}\n--- preview\n{preview}\n--- cancels\n{cancel_a}\n{cancel_b}\n--- preview none\n{preview_none}"
    );
    let row = list
        .lines()
        .find(|line| line.contains("two"))
        .unwrap_or_else(|| panic!("no row for the 2h invite:\n{list}"));
    assert!(row.contains("in 2h"), "{row}");
    assert!(!row.contains("in 1h"), "{row}");

    let fresh = preview
        .lines()
        .find(|line| line.contains("fresh id:"))
        .unwrap_or_else(|| panic!("no fresh id row:\n{preview}"));
    assert!(
        fresh
            .trim_end()
            .ends_with("(2 still open: `.mesh invite list`)"),
        "{fresh}"
    );
    let fresh_none = preview_none
        .lines()
        .find(|line| line.contains("fresh id:"))
        .unwrap_or_else(|| panic!("no fresh id row:\n{preview_none}"));
    assert!(!fresh_none.contains("still open"), "{fresh_none}");
}

/// The code a create printed: its longest whitespace-separated token of code characters.
fn code_in(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == '`' || c == '"' || c == '\'')
        .filter(|t| {
            t.len() >= 16
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.:+/=".contains(c))
        })
        .max_by_key(|t| t.len())
        .unwrap_or_else(|| panic!("no code in the create output:\n{text}"))
        .to_string()
}

/// With `mesh.enabled: true` and the mesh turned off at the prompt, doctor points
/// at `.mesh on` and does not ask for a setting already in place.
#[test]
fn doctor_after_mesh_off_in_a_session_set_to_start_does_not_ask_to_set_it() {
    let (probe, _) = probe_with("doctor-off", &block_style(true));
    let mut session = start(&probe, true);
    let off = mesh_off(&mut session);
    let report = run(&mut session, ".mesh doctor");
    exit_clean(&mut session);

    eprintln!("--- off\n{off}\n--- doctor\n{report}");
    assert!(report.contains("Summary: "), "{report}");
    assert!(!report.contains("mesh.enabled"), "{report}");
    assert!(
        report
            .lines()
            .any(|l| l.trim_start().starts_with("next step:") && l.contains(".mesh on")),
        "{report}"
    );
}

/// Doctor `<who>` with a reply code waiting for that session warns under a `reply
/// code` check and points at sending the reply code again; with no row, no such check.
#[test]
fn doctor_who_with_a_reply_code_waiting_points_at_the_reply_code() {
    let (plain, _) = probe_with("doctor-no-row", &block_style(true));
    plant_seen_peer(&plain);
    let mut session = start(&plain, true);
    let without = run(&mut session, &format!(".mesh doctor {}", &PEER[..8]));
    exit_clean(&mut session);

    let (pending, _) = probe_with("doctor-row", &block_style(true));
    plant_seen_peer(&pending);
    plant_pending_connection(&pending);
    let mut session = start(&pending, true);
    let with = run(&mut session, &format!(".mesh doctor {}", &PEER[..8]));
    exit_clean(&mut session);

    eprintln!("--- without\n{without}\n--- with\n{with}");
    assert!(without.contains("Summary: "), "{without}");
    assert!(!without.contains("reply code"), "{without}");
    assert!(with.contains("Summary: "), "{with}");
    let check = with
        .lines()
        .position(|l| l.trim_start().starts_with("warn  reply code: "))
        .unwrap_or_else(|| panic!("no warn reply code check:\n{with}"));
    let next = with.lines().nth(check + 1).unwrap_or_default();
    assert_eq!(next.trim_start(), format!("next step: {RESEND}"), "{with}");
    assert!(!with.contains("try again in a minute"), "{with}");
}

/// A flow-mapping `mesh:` block is refused before the first question, and
/// config.yaml is left as it was.
#[test]
fn setup_refuses_a_flow_mapping_mesh_block_before_the_first_question() {
    let (probe, _) = probe_with(
        "setup-flow",
        "mesh: {enabled: false, announce: false, rnsd: {port: {port}}}\n",
    );
    let config = probe.config_dir.join("config.yaml");
    let before = fs::read(&config).unwrap();
    let mut session = start(&probe, false);
    let setup = run(&mut session, ".mesh setup");
    let after = run(&mut session, ".mesh help");
    exit_clean(&mut session);

    eprintln!("{setup}");
    assert!(setup.contains("flow mapping"), "{setup}");
    assert!(
        !setup.contains("What name should other sessions see"),
        "a question came before the refusal:\n{setup}"
    );
    assert_eq!(fs::read(&config).unwrap(), before, "config.yaml changed");
    assert!(!after.trim().is_empty(), "the REPL stopped answering");
}

/// The overview's connection line names the mesh service's address once.
#[test]
fn the_overview_connection_line_names_the_address_once() {
    let (probe, port) = probe_with("overview", &block_style(true));
    let mut session = start(&probe, true);
    let overview = run(&mut session, ".mesh");
    exit_clean(&mut session);

    eprintln!("{overview}");
    let line = overview
        .lines()
        .find(|l| l.starts_with("connection: "))
        .unwrap_or_else(|| panic!("no connection line:\n{overview}"));
    let address = format!("127.0.0.1:{port}");
    assert_eq!(line.matches(&address).count(), 1, "{line}");
    assert!(!overview.contains("sessions on this network"), "{overview}");
}

/// The sentence a contact verb adds while a reply code waits for the session.
const REPLY_CODE_WARNING_TAIL: &str = " has not accepted your reply code yet, so they cannot hear you and this will not reach them. Send them the reply code again: `.mesh connect <code>` with their invite code shows it again.";

/// This Coyote's mesh name hash, as the seen-session table records it.
const NAME_HASH: &str = "ea4f596696414cef9e38";

/// A seen session whose address derives from its user ID, so it can be trusted offline.
/// Returns its session address.
fn plant_verifiable_peer(probe: &Probe) -> String {
    use sha2::{Digest, Sha256};
    let user = "5c0ffee0123456789abcdef012345678";
    let bytes = |text: &str| -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    };
    let mut hasher = Sha256::new();
    hasher.update(bytes(NAME_HASH));
    hasher.update(bytes(user));
    let session: String = hasher.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let at = now_secs() - 60;
    let row = format!(
        r#"{{"destination_hash":"{session}","identity_hash":"{user}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}}}}"#
    );
    let path = mesh_dir(probe).join("peers.json");
    fs::write(&path, format!(r#"{{"version":2,"peers":[{row}]}}"#)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    session
}

/// Files a pending connection to `session`, as `.mesh connect` does.
fn plant_pending_connection_to(probe: &Probe, session: &str) {
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let path = mesh_dir(probe).join("connects.jsonl");
    fs::write(
        &path,
        format!(
            "{{\"version\":1,\"destination\":\"{session}\",\"identity\":null,\"scope\":\"session\",\"created\":\"{created}\"}}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Trusts a planted seen session at the prompt.
fn trust_peer(session: &mut Target, peer: &str) {
    let out = run(session, &format!(".mesh access trust session {peer} --yes"));
    assert!(out.contains("Trusted"), "{out}");
}

/// A fetch that gets no answer while a reply code waits for that session says the
/// session has not accepted the reply code; with no row on file it says nothing of it.
#[test]
fn a_failed_fetch_with_a_reply_code_waiting_warns_and_without_one_does_not() {
    let (plain, _) = probe_with("fetch-no-row", &block_style(true));
    let peer = plant_verifiable_peer(&plain);
    let mut session = start(&plain, true);
    trust_peer(&mut session, &peer);
    let without = run(
        &mut session,
        &format!(".mesh files fetch {} src/a.rs", &peer[..8]),
    );
    exit_clean(&mut session);

    let (pending, _) = probe_with("fetch-row", &block_style(true));
    plant_verifiable_peer(&pending);
    let mut session = start(&pending, true);
    trust_peer(&mut session, &peer);
    // Filed after the trust, as `.mesh connect` trusts first and then files the row.
    plant_pending_connection_to(&pending, &peer);
    let with = run(
        &mut session,
        &format!(".mesh files fetch {} src/a.rs", &peer[..8]),
    );
    let rows = fs::read_to_string(mesh_dir(&pending).join("connects.jsonl")).unwrap_or_default();
    exit_clean(&mut session);

    eprintln!("--- without\n{without}\n--- with\n{with}\n--- rows\n{rows}");
    assert!(!with.contains("Fetched"), "{with}");
    assert!(!without.contains("reply code"), "{without}");
    let warning = with
        .lines()
        .find(|l| l.ends_with(REPLY_CODE_WARNING_TAIL))
        .unwrap_or_else(|| panic!("no reply-code warning:\n{with}"));
    assert!(warning.contains(&peer[..8]), "{warning}");
    assert_eq!(
        with.matches(REPLY_CODE_WARNING_TAIL).count(),
        1,
        "the warning repeats:\n{with}"
    );
    assert!(rows.contains(&peer), "a failed fetch spent the row: {rows}");
}
