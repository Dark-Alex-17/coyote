//! Black-box coverage of `.mesh doctor` and `.mesh doctor <who>`, through the real
//! `coyote` binary in a pty:
//!
//! - Every report has the same layout: a header line, one line per check marked `pass`,
//!   `warn` or `FAIL`, an indented `next step:` line under a check that has one, and a
//!   closing `Summary: F failed, W to look at, P passed.` whose counts match the marks.
//!   No colour is written inside the report.
//! - With the mesh off, `.mesh doctor` says so and its next step is `.mesh on`; and
//!   `.mesh doctor <who>` prints this same mesh-off report.
//! - With the mesh on (a silent relay), `.mesh doctor` renders the session's report.
//! - `.mesh doctor <who>` for a session never seen is refused by name and the REPL goes
//!   on; for a seen session it renders that session's report, and for a seen session on
//!   another protocol it names the Coyote version check in its own words.
//! - No retired mesh term (the `mesh::vocabulary` list) appears in any report.
//! - `.mesh help` lists `.mesh doctor`.
//!
//! No live mesh service is needed: the node joins through a loopback listener this test
//! owns, held silent, like `mesh_overview_repl.rs`. A seen session is planted in the
//! cache's table of seen sessions before the REPL starts. Every wait is bounded.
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
const PEER_COMPATIBLE: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";
/// A seen session on a protocol this Coyote does not speak.
const PEER_NEWER: &str = "f9e8d7c6b5a493827160f5e4d3c2b1a0";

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
    let probe = Probe::fresh("coyote-mesh-doctor", label);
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

/// One row of the table of seen sessions, seen a minute ago.
fn peer_row(destination: &str, protocol_version: u16) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let identity: String = destination.chars().rev().collect();
    format!(
        r#"{{"destination_hash":"{destination}","identity_hash":"{identity}","name_hash":"","display_name":null,"protocol_version":{protocol_version},"first_seen":{{"secs_since_epoch":{f},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{l},"nanos_since_epoch":0}}}}"#,
        f = now - 120,
        l = now - 60,
    )
}

fn plant_peers(probe: &Probe, rows: &[String]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = mesh.join("peers.json");
    fs::write(
        &path,
        format!(r#"{{"version":2,"peers":[{}]}}"#, rows.join(",")),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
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

/// What a command printed: the plain text without the echo and the prompt, and the raw
/// bytes, escapes kept.
struct Printed {
    text: String,
    raw: String,
}

fn run(session: &mut Target, line: &str) -> Printed {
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
            return Printed {
                text: lines.join("\n"),
                raw: String::from_utf8_lossy(&seen).into_owned(),
            };
        }
    }
}

fn retired_terms_in(text: &str) -> Vec<&'static str> {
    // A pasteable `run:` command must name programs exactly, so it is not held to the glossary.
    let lower = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("run: "))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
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

/// The report's lines, from its header to its summary, or `None` when no summary line
/// was printed.
fn report_lines(text: &str) -> Option<Vec<&str>> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let end = lines.iter().rposition(|l| l.starts_with("Summary: "))?;
    let first_mark = lines[..end].iter().position(|l| mark_of(l).is_some())?;
    let start = first_mark.checked_sub(1)?;
    Some(lines[start..=end].to_vec())
}

fn mark_of(line: &str) -> Option<&'static str> {
    let trimmed = line.trim_start();
    if trimmed.len() == line.len() {
        return None;
    }
    ["pass", "warn", "FAIL"]
        .into_iter()
        .find(|mark| trimmed.starts_with(&format!("{mark} ")))
}

/// The owner's layout rules for one report; an empty list when it holds them all.
fn layout_failures(printed: &Printed) -> Vec<String> {
    let mut failures = Vec::new();
    let Some(lines) = report_lines(&printed.text) else {
        return vec!["no report: no marked check followed by a `Summary:` line".to_string()];
    };
    let header = lines[0];
    if mark_of(header).is_some() || header.trim().is_empty() || header.starts_with(' ') {
        failures.push(format!("the first line is not a header: {header:?}"));
    }
    let (mut failed, mut warned, mut passed) = (0, 0, 0);
    let mut previous_was_check = false;
    for line in &lines[1..lines.len() - 1] {
        match mark_of(line) {
            Some("pass") => passed += 1,
            Some("warn") => warned += 1,
            Some("FAIL") => failed += 1,
            _ => {}
        }
        if mark_of(line).is_some() {
            previous_was_check = true;
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("next step: ") {
            if trimmed.len() == line.len() {
                failures.push(format!("a next step is not indented: {line:?}"));
            }
            if !previous_was_check {
                failures.push(format!("a next step stands under no check: {line:?}"));
            }
            previous_was_check = false;
            continue;
        }
        failures.push(format!(
            "a line is neither a check nor a next step: {line:?}"
        ));
    }
    let summary = lines[lines.len() - 1];
    let expected = format!("Summary: {failed} failed, {warned} to look at, {passed} passed.");
    if summary != expected {
        failures.push(format!(
            "the summary does not match the marks: {summary:?}, expected {expected:?}"
        ));
    }
    if failed + warned + passed == 0 {
        failures.push("the report has no checks".to_string());
    }
    let start = printed.raw.find(header.trim()).unwrap_or(0);
    let end = printed
        .raw
        .rfind("Summary: ")
        .map_or(printed.raw.len(), |at| at + summary.len());
    let body = &printed.raw[start..end.max(start)];
    let coloured: Vec<&str> = body
        .match_indices('\x1b')
        .map(|(at, _)| &body[at..(at + 8).min(body.len())])
        .filter(|seq| {
            seq.strip_prefix("\x1b[")
                .and_then(|rest| rest.split_once('m'))
                .is_some_and(|(params, _)| params.chars().all(|c| c.is_ascii_digit() || c == ';'))
        })
        .collect();
    if !coloured.is_empty() {
        failures.push(format!("the report writes colour: {coloured:?}"));
    }
    let retired = retired_terms_in(&lines.join("\n"));
    if !retired.is_empty() {
        failures.push(format!("retired terms: {retired:?}"));
    }
    failures
}

/// Mesh off: `.mesh doctor` keeps the layout, says the mesh is off, points at `.mesh on`,
/// and prints the same thing twice. `.mesh doctor <who>` prints this same report, and
/// `.mesh help` lists `.mesh doctor`.
#[test]
fn doctor_with_the_mesh_off_reports_it_and_who_prints_the_same_report() {
    let probe = new_probe("off", false);
    let mut session = start(&probe, false);

    let report = run(&mut session, ".mesh doctor");
    let again = run(&mut session, ".mesh doctor");
    let who = run(&mut session, ".mesh doctor ann/laptop");
    let help = run(&mut session, ".mesh help");
    exit_clean(&mut session);

    eprintln!("{}\n---\n{}", report.text, who.text);
    let mut failures = layout_failures(&report);
    if !report.text.to_ascii_lowercase().contains("off") {
        failures.push("the report does not say the mesh is off".to_string());
    }
    if !report
        .text
        .lines()
        .any(|l| l.trim_start().starts_with("next step:") && l.contains(".mesh on"))
    {
        failures.push("no next step names `.mesh on`".to_string());
    }
    if report.text.trim() != again.text.trim() {
        failures.push(format!("a second `.mesh doctor` differs:\n{}", again.text));
    }
    if who.text.trim() != report.text.trim() {
        failures.push(format!(
            "`.mesh doctor <who>` with the mesh off is not this session's mesh-off report:\n{}",
            who.text
        ));
    }
    if !help.text.contains(".mesh doctor") {
        failures.push("`.mesh help` does not list `.mesh doctor`".to_string());
    }
    assert!(
        failures.is_empty(),
        "{}\n\n{}",
        failures.join("\n"),
        report.text
    );
}

/// Mesh on, a silent relay: `.mesh doctor` keeps the layout and does not say the mesh is
/// off.
#[test]
fn doctor_with_the_mesh_on_renders_this_sessions_report() {
    let probe = new_probe("on", true);
    let mut session = start(&probe, true);
    let report = run(&mut session, ".mesh doctor");
    let after = run(&mut session, ".mesh help");
    exit_clean(&mut session);

    eprintln!("{}", report.text);
    let mut failures = layout_failures(&report);
    if report.text.to_ascii_lowercase().contains("mesh is off") {
        failures.push("the report says the mesh is off".to_string());
    }
    if after.text.trim().is_empty() {
        failures.push("the REPL stopped answering after the report".to_string());
    }
    assert!(
        failures.is_empty(),
        "{}\n\n{}",
        failures.join("\n"),
        report.text
    );
}

/// Mesh on: a session never seen is refused by name, with no report and no retired term,
/// and the REPL goes on. Two names are a usage error.
#[test]
fn doctor_who_for_a_session_never_seen_is_refused_by_name() {
    let probe = new_probe("unknown", true);
    let mut session = start(&probe, true);
    let unknown = run(&mut session, ".mesh doctor nobody/nowhere");
    let extra = run(&mut session, ".mesh doctor one two");
    let after = run(&mut session, ".mesh help");
    exit_clean(&mut session);

    eprintln!("{}\n---\n{}", unknown.text, extra.text);
    let mut failures = Vec::new();
    if !unknown.text.contains("nobody/nowhere") {
        failures.push("the refusal does not name what was asked for".to_string());
    }
    if unknown.text.contains("Summary: ") {
        failures.push("a session never seen got a report".to_string());
    }
    let retired = retired_terms_in(&unknown.text);
    if !retired.is_empty() {
        failures.push(format!("retired terms: {retired:?}"));
    }
    if extra.text.contains("Summary: ") || extra.text.trim().is_empty() {
        failures.push(format!("two names are not refused:\n{}", extra.text));
    }
    if after.text.trim().is_empty() {
        failures.push("the REPL stopped answering after the refusal".to_string());
    }
    assert!(
        failures.is_empty(),
        "{}\n\n{}",
        failures.join("\n"),
        unknown.text
    );
}

/// Mesh on, two seen sessions: each gets a report in the layout, headed by the session it
/// checks; the one on another protocol names the Coyote version check in the owner's
/// wording, with a next step.
#[test]
fn doctor_who_for_a_seen_session_renders_its_report() {
    let probe = new_probe("seen", true);
    plant_peers(
        &probe,
        &[peer_row(PEER_COMPATIBLE, 1), peer_row(PEER_NEWER, 99)],
    );
    let mut session = start(&probe, true);
    let compatible = run(
        &mut session,
        &format!(".mesh doctor {}", &PEER_COMPATIBLE[..8]),
    );
    let newer = run(&mut session, &format!(".mesh doctor {}", &PEER_NEWER[..8]));
    exit_clean(&mut session);

    eprintln!("{}\n---\n{}", compatible.text, newer.text);
    let mut failures = Vec::new();
    for (printed, hash) in [(&compatible, PEER_COMPATIBLE), (&newer, PEER_NEWER)] {
        failures.extend(layout_failures(printed));
        let header = report_lines(&printed.text).map(|l| l[0].to_string());
        if !header.as_deref().is_some_and(|h| h.contains(&hash[..8])) {
            failures.push(format!(
                "the header does not name {}: {header:?}",
                &hash[..8]
            ));
        }
    }
    let version = newer.text.lines().find(|l| l.contains("Coyote version: "));
    match version {
        Some(line)
            if mark_of(line) == Some("FAIL")
                && line.contains(
                    "Coyote version: their Coyote speaks mesh protocol 99 and yours speaks ",
                )
                && line.ends_with(", so nothing can be sent to them") => {}
        other => failures.push(format!(
            "the version check is not the owner's FAIL wording: {other:?}"
        )),
    }
    let lines: Vec<&str> = newer.text.lines().collect();
    let at = lines.iter().position(|l| l.contains("Coyote version: "));
    if !at.is_some_and(|at| {
        lines
            .get(at + 1)
            .is_some_and(|l| l.trim_start().starts_with("next step: "))
    }) {
        failures.push("the version check has no next step".to_string());
    }
    if compatible
        .text
        .lines()
        .any(|l| l.contains("Coyote version: ") && mark_of(l) == Some("FAIL"))
    {
        failures.push("a session on this protocol fails the version check".to_string());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
