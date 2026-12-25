//! Black-box coverage of the `.mesh invite` group, through the real `coyote` binary in a
//! pty:
//!
//! - The group has a default action: a bare `.mesh invite`, or one that starts with a flag,
//!   makes a code exactly like `.mesh invite create`.
//! - Creating needs the mesh on; with it off the create is refused. Bad flags (`--uses`
//!   outside 1..100, `--expires` over 30d) are refused before the mesh check, so with the
//!   mesh off the refusal names the flag, not the mesh.
//! - `.mesh invite list` works with the mesh off and on; with codes outstanding it shows
//!   the columns label | trusts | uses left | expires | made, and its footer says codes are
//!   never kept, so only whoever holds one can cancel it.
//! - `.mesh invite cancel <code>` cancels a matching code; a code that matches nothing
//!   (including one already cancelled) is an error.
//! - `.mesh invite accept` alone prints its usage, and a mistyped reply code is an error.
//! - `.mesh invite help` prints the group's help, which says `.mesh on --fresh` leaves
//!   older codes naming the old address; the `.mesh on --fresh` preview says the same.
//! - No retired mesh term appears in any of it.
//!
//! No live mesh service is needed: the node joins through a loopback listener this test
//! owns, held silent, like `mesh_overview_repl.rs`. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::io::Read;
use std::net::TcpListener;
use std::thread;

use expectrl::{Any, Eof, Expect, Regex};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Probe, Target, answer_cursor_queries,
    spawn_repl, utf8_text, wait_for, wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";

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

fn new_probe(label: &str, mesh_on: bool) -> Probe {
    let probe = Probe::fresh("coyote-mesh-invite", label);
    DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "save_session: false\n\
             mesh:\n\
             \x20 enabled: {mesh_on}\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {}}}\n",
            silent_relay()
        ))
        .write(&probe.config_dir);
    probe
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

fn strip_escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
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
            let text = strip_escapes(&utf8_text(&seen).replace('\r', ""));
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

fn is_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("error") || lower.contains("not ") || lower.contains("refus")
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

/// Mesh off: bad flags name the flag (refused before the mesh check); a well-formed
/// create, bare or explicit, is refused because the mesh is off; list works and is empty;
/// cancel of an unknown code is an error.
#[test]
fn with_the_mesh_off_create_is_refused_but_list_and_cancel_work() {
    let probe = new_probe("off", false);
    let mut session = start(&probe, false);

    let bare = run(&mut session, ".mesh invite");
    let create = run(&mut session, ".mesh invite create");
    let flagged = run(&mut session, ".mesh invite --label x");
    let uses0 = run(&mut session, ".mesh invite --uses 0");
    let uses101 = run(&mut session, ".mesh invite --uses 101");
    let expires = run(&mut session, ".mesh invite --expires 31d");
    let bogus = run(&mut session, ".mesh invite --bogus");
    let list = run(&mut session, ".mesh invite list");
    let cancel = run(
        &mut session,
        ".mesh invite cancel nosuchcodeatall1234567890",
    );
    let accept_bare = run(&mut session, ".mesh invite accept");
    let accept_typo = run(
        &mut session,
        ".mesh invite accept nosuchcodeatall1234567890",
    );
    exit_clean(&mut session);

    let all = [
        ("bare", &bare),
        ("create", &create),
        ("flagged", &flagged),
        ("uses0", &uses0),
        ("uses101", &uses101),
        ("expires", &expires),
        ("bogus", &bogus),
        ("list", &list),
        ("cancel", &cancel),
        ("accept_bare", &accept_bare),
        ("accept_typo", &accept_typo),
    ];
    for (name, text) in all {
        eprintln!("--- {name}\n{text}");
    }

    let mut failures = Vec::new();
    for (name, text) in [("bare", &bare), ("create", &create), ("flagged", &flagged)] {
        let lower = text.to_ascii_lowercase();
        if !lower.contains("mesh") || !(lower.contains("off") || lower.contains(".mesh on")) {
            failures.push(format!(
                "{name}: create with the mesh off is not refused for the mesh: {text}"
            ));
        }
        if lower.contains("unknown") {
            failures.push(format!("{name}: refused as unknown: {text}"));
        }
    }
    for (name, text) in [
        ("uses0", &uses0),
        ("uses101", &uses101),
        ("expires", &expires),
        ("bogus", &bogus),
    ] {
        if !text.starts_with("Error:") {
            failures.push(format!("{name}: a bad flag is not an error: {text}"));
        }
        if text.to_ascii_lowercase().contains("mesh is off") {
            failures.push(format!(
                "{name}: the flag was checked after the mesh: {text}"
            ));
        }
    }
    if is_error(&list) && list.to_ascii_lowercase().contains("mesh is off") {
        failures.push(format!("list refused with the mesh off: {list}"));
    }
    if list.trim().is_empty() {
        failures.push("list with no codes prints nothing".to_string());
    }
    if !is_error(&cancel) {
        failures.push(format!(
            "cancel of an unknown code is not an error: {cancel}"
        ));
    }
    if !accept_bare.contains("Usage: .mesh invite accept <reply-code>") {
        failures.push(format!(
            "bare accept does not print its usage: {accept_bare}"
        ));
    }
    if !accept_typo.starts_with("Error:") {
        failures.push(format!(
            "accept of a mistyped code is not an error: {accept_typo}"
        ));
    }
    for (name, text) in all {
        let retired = retired_terms_in(text);
        if !retired.is_empty() {
            failures.push(format!("{name}: retired terms {retired:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Mesh on: bare and `create` each make a code; a flag-first call honours its flags;
/// list shows the columns and the footer; cancel removes a matching code, and cancelling
/// it again is an error.
#[test]
fn with_the_mesh_on_invites_are_made_listed_and_cancelled() {
    // A well-formed code this store never made: one from another user's cache.
    let other = new_probe("other", true);
    let mut elsewhere = start(&other, true);
    let foreign = code_in(&run(&mut elsewhere, ".mesh invite"));
    exit_clean(&mut elsewhere);

    let probe = new_probe("on", true);
    let mut session = start(&probe, true);

    let bare = run(&mut session, ".mesh invite");
    let create = run(&mut session, ".mesh invite create");
    let flagged = run(&mut session, ".mesh invite --uses 3 --expires 2h --label x");
    let list = run(&mut session, ".mesh invite list");
    let code = code_in(&flagged);
    let cancel = run(&mut session, &format!(".mesh invite cancel {code}"));
    let after = run(&mut session, ".mesh invite list");
    let again = run(&mut session, &format!(".mesh invite cancel {code}"));
    let bare_code = code_in(&bare);
    let wrong = run(&mut session, &format!(".mesh invite cancel {foreign}"));
    // List and cancel keep working with the mesh off.
    let off = run(&mut session, ".mesh off --yes");
    let off_list = run(&mut session, ".mesh invite list");
    let off_cancel = run(&mut session, &format!(".mesh invite cancel {bare_code}"));
    let off_create = run(&mut session, ".mesh invite");
    let off_after = run(&mut session, ".mesh invite list");
    exit_clean(&mut session);

    let all = [
        ("bare", &bare),
        ("create", &create),
        ("flagged", &flagged),
        ("list", &list),
        ("cancel", &cancel),
        ("after", &after),
        ("again", &again),
        ("wrong", &wrong),
        ("off", &off),
        ("off_list", &off_list),
        ("off_cancel", &off_cancel),
        ("off_create", &off_create),
        ("off_after", &off_after),
    ];
    for (name, text) in all {
        eprintln!("--- {name}\n{text}");
    }

    let mut failures = Vec::new();
    let create_code = code_in(&create);
    if bare_code == create_code || create_code == code {
        failures.push("two creates printed the same code".to_string());
    }
    for (name, text) in [("bare", &bare), ("create", &create)] {
        if !text.contains("24h") && !text.to_ascii_lowercase().contains("24 hours") {
            failures.push(format!("{name}: the default 24h is not stated: {text}"));
        }
    }
    let lower = list.to_ascii_lowercase();
    for column in ["label", "trusts", "uses left", "expires", "made"] {
        if !lower.contains(column) {
            failures.push(format!("list lacks the {column:?} column"));
        }
    }
    if !lower.contains("only whoever holds one") {
        failures.push("list footer does not say only whoever holds one can cancel".to_string());
    }
    if lower.contains(&code.to_ascii_lowercase()) {
        failures.push("list shows a code, but codes are never kept".to_string());
    }
    let label_of = |l: &str| {
        l.trim_start_matches(['\u{2502}', ' '])
            .split('\u{2506}')
            .next()
            .map(|c| c.trim().to_string())
    };
    let x_row = list.lines().find(|l| label_of(l).as_deref() == Some("x"));
    match x_row {
        Some(row)
            if row
                .split('\u{2506}')
                .nth(2)
                .is_some_and(|c| c.trim() == "3") => {}
        other => failures.push(format!("the labelled row lacks 3 uses left: {other:?}")),
    }
    if is_error(&cancel) {
        failures.push(format!("cancelling a live code failed: {cancel}"));
    }
    if after.lines().any(|l| label_of(l).as_deref() == Some("x")) {
        failures.push(format!("the cancelled code is still listed:\n{after}"));
    }
    if !is_error(&again) {
        failures.push(format!(
            "cancelling a cancelled code is not an error: {again}"
        ));
    }
    if wrong.trim() != again.trim() {
        failures.push(format!(
            "a wrong code and a cancelled one are refused differently:\n{wrong}\nvs\n{again}"
        ));
    }
    if off_list.to_ascii_lowercase().contains("mesh is off") || !off_list.contains("uses left") {
        failures.push(format!("list with the mesh off does not list:\n{off_list}"));
    }
    if is_error(&off_cancel) {
        failures.push(format!("cancel with the mesh off failed: {off_cancel}"));
    }
    if !off_create.to_ascii_lowercase().contains("mesh is off") {
        failures.push(format!(
            "create after `.mesh off` is not refused: {off_create}"
        ));
    }
    let open_rows = |t: &str| t.lines().filter(|l| l.contains("one session")).count();
    if open_rows(&off_after) != 1 {
        failures.push(format!(
            "after the off cancel one invite should remain:\n{off_after}"
        ));
    }
    for (name, text) in all {
        let retired = retired_terms_in(text);
        if !retired.is_empty() {
            failures.push(format!("{name}: retired terms {retired:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `.mesh invite help` is the group's help and says `--fresh` leaves older codes naming the
/// old address; the `.mesh on --fresh` preview says the same before it asks.
#[test]
fn invite_help_and_the_fresh_preview_say_old_codes_name_the_old_address() {
    let probe = new_probe("help", false);
    let mut session = start(&probe, false);

    let help = run(&mut session, ".mesh invite help");
    let mesh_help = run(&mut session, ".mesh help");
    session.send(".mesh on --fresh\r").unwrap();
    let preview = strip_escapes(&utf8_text(&wait_for(&mut session, r"\(y/N\)")));
    session.send("n\r").unwrap();
    wait_for(&mut session, SESSION_PROMPT);
    exit_clean(&mut session);

    eprintln!("--- help\n{help}\n--- mesh help\n{mesh_help}\n--- preview\n{preview}");
    let mut failures = Vec::new();
    for sub in ["create", "list", "cancel", ".mesh invite accept"] {
        if !help.contains(sub) {
            failures.push(format!("invite help does not name {sub}"));
        }
    }
    if !help.contains("--fresh") {
        failures.push("invite help does not mention `.mesh on --fresh`".to_string());
    }
    if !mesh_help.contains(".mesh invite") {
        failures.push("`.mesh help` does not list `.mesh invite`".to_string());
    }
    let p = preview.to_ascii_lowercase();
    if !(p.contains("invite") || p.contains("code")) {
        failures.push("the `.mesh on --fresh` preview does not mention invite codes".to_string());
    }
    let fresh_line = preview
        .lines()
        .find(|l| l.contains("fresh id"))
        .unwrap_or_default()
        .to_string();
    if !fresh_line.contains("invite codes made before it name the old address") {
        failures.push(format!(
            "the fresh preview line does not void old codes: {fresh_line:?}"
        ));
    }
    for (name, text) in [("help", &help), ("preview fresh line", &fresh_line)] {
        let retired = retired_terms_in(text);
        if !retired.is_empty() {
            failures.push(format!("{name}: retired terms {retired:?}"));
        }
        if text.to_ascii_lowercase().contains("person") {
            failures.push(format!("{name}: says \"person\""));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
