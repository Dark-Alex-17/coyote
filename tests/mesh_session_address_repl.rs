//! A named session's mesh address across a restart, through the real `coyote` binary in a
//! pty:
//!
//! - A named session whose mesh comes on writes its session file at once, with the
//!   session's `mesh_instance_id` in it, so after `.exit` and a restart under the same
//!   name it has the same address and the invite it made before still lists as open.
//!   The exit asks nothing and prints no "saved to" line.
//! - Under `save_session: false` no session file is written.
//!
//! No live mesh service is needed: the node joins through a loopback listener this test
//! owns, held silent. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

use expectrl::{Any, Eof, Expect, Regex};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Probe, Target, answer_cursor_queries,
    spawn_repl, utf8_text, wait_for, wait_for_text,
};

const SESSION: &str = "keep";
const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*keep(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / keep \([0-9a-f]{8}\)";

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

/// A fresh install with the mesh set to start, `settings` ahead of its `mesh:` block.
fn probe_with(label: &str, settings: &str) -> Probe {
    let probe = Probe::fresh("coyote-session-address", label);
    let port = silent_relay();
    DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "{settings}\
             mesh:\n\
             \x20 enabled: true\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {port}}}\n"
        ))
        .write(&probe.config_dir);
    probe
}

fn start(probe: &Probe) -> Target {
    let mut cmd = coyote_command(&probe.dirs());
    cmd.args(["--repl", "--session", SESSION]);
    cmd.env("XDG_CACHE_HOME", &probe.temp_root)
        .env("TERM", "xterm-256color")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&probe.home_dir);
    let mut session = spawn_repl(cmd);
    wait_for_text(&mut session, JOINED_PATTERN);
    wait_for(&mut session, SESSION_PROMPT);
    session
}

/// Leaves the REPL and returns what it printed on the way out. A question at exit would
/// hold the process open, so the wait for its end fails.
fn exit(session: &mut Target) -> String {
    session.send(".exit\r").expect("leave the REPL");
    let rest = session
        .expect(Eof)
        .expect("the REPL exits without asking anything");
    let _ = session.get_process().wait();
    utf8_text(rest.as_bytes())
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

/// This session's full address, as `.mesh` shows it.
fn address(session: &mut Target) -> String {
    let overview = run(session, ".mesh");
    overview
        .lines()
        .find_map(|line| line.trim().strip_prefix("session address: "))
        .unwrap_or_else(|| panic!("no session address: {overview}"))
        .trim()
        .to_string()
}

fn session_file(probe: &Probe) -> PathBuf {
    probe
        .config_dir
        .join("sessions")
        .join(format!("{SESSION}.yaml"))
}

#[test]
fn mesh_on_in_a_named_session_keeps_its_address_across_a_restart() {
    let probe = probe_with("keeps", "");
    let mut session = start(&probe);
    let before = address(&mut session);
    run(&mut session, ".mesh invite --label before-restart");
    let out = exit(&mut session);

    assert!(!out.contains("Save session?"), "{out}");
    assert!(!out.contains("saved to"), "{out}");
    let path = session_file(&probe);
    let saved = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("no session file at {}: {err}", path.display()));
    assert!(saved.contains("mesh_instance_id"), "{saved}");

    let mut session = start(&probe);
    let after = address(&mut session);
    let list = run(&mut session, ".mesh invite list");
    exit(&mut session);

    assert_eq!(after, before);
    assert!(
        list.lines().any(|line| line.contains("before-restart")),
        "the invite made before the restart is gone:\n{list}"
    );
}

#[test]
fn mesh_on_under_save_session_false_writes_no_session_file() {
    let probe = probe_with("unsaved", "save_session: false\n");
    let mut session = start(&probe);
    exit(&mut session);

    assert!(
        !session_file(&probe).exists(),
        "{} was written",
        session_file(&probe).display()
    );
}
