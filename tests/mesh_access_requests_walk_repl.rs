//! Black-box coverage of the per-request menu `.mesh access requests` offers at a
//! terminal, through the real `coyote` binary in a pty, written from the spec of the
//! command rather than from the code:
//!
//! - After the table, each session that asked is asked about once, newest first, with
//!   the menu `Trust this session` / `Decline` / `Block this session` / `Skip`.
//! - `Skip` leaves the request listed and moves on; Esc stops the walk and leaves every
//!   request listed.
//! - `Trust this session` trusts that session, `Block this session` blocks it, and
//!   `Decline` drops the request only (nothing is written to the trust list; the
//!   session may ask again). Each takes the session's requests off the list.
//! - No question says "knock".
//!
//! The requests are planted in the cache before a cold start (consistent session
//! addresses derived from the user IDs), so no second user or live mesh service is
//! needed: the node joins through a loopback listener this test owns, held silent,
//! like `mesh_envoy_prune_repl.rs`. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime};

use expectrl::{Eof, Expect};
use sha2::{Digest, Sha256};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{Probe, Target, spawn_repl, strip_escapes, wait_for, wait_for_text};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";
/// The name hash every coyote session address is derived under.
const NAME_HASH: &str = "ea4f596696414cef9e38";
const DOWN: &str = "\x1b[B";
const MENU_READY: &str = r"type to filter";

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

/// A user ID and the session address derived from it, as a peer would send them.
struct Asker {
    user: String,
    session: String,
}

impl Asker {
    fn new() -> Self {
        let user = uuid::Uuid::new_v4().simple().to_string();
        let mut hasher = Sha256::new();
        hasher.update(hex_bytes(NAME_HASH));
        hasher.update(hex_bytes(&user));
        let session = hex(&hasher.finalize()[..16]);
        Self { user, session }
    }

    fn short_user(&self) -> &str {
        &self.user[..8]
    }

    fn short_session(&self) -> &str {
        &self.session[..8]
    }

    fn record(&self, intro: &str, secs_ago: u64) -> String {
        let at = SystemTime::now() - Duration::from_secs(secs_ago);
        let at = chrono::DateTime::<chrono::Utc>::from(at)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        format!(
            r#"{{"version":2,"received_at":"{at}","identity_hash":"{}","destination_hash":"{}","name_hash":"{NAME_HASH}","display_name":null,"intro":"{intro}","hops":0}}"#,
            self.user, self.session
        )
    }
}

fn hex_bytes(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn new_probe(label: &str) -> Probe {
    let probe = Probe::fresh("coyote-access-requests-walk", label);
    DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "save_session: false\n\
             mesh:\n\
             \x20 enabled: true\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {}}}\n",
            silent_relay()
        ))
        .write(&probe.config_dir);
    probe
}

fn knocks_path(probe: &Probe) -> PathBuf {
    probe.dirs().cache.join("mesh").join("knocks.jsonl")
}

/// Plants `records` (newest first, as the cache keeps them) before the session starts.
fn plant(probe: &Probe, records: &[String]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = knocks_path(probe);
    fs::write(&path, records.join("\n") + "\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn command(probe: &Probe) -> Command {
    let mut cmd = coyote_command(&probe.dirs());
    cmd.args(["--repl", "--session", "probe"]);
    cmd.env("XDG_CACHE_HOME", &probe.temp_root)
        .env("TERM", "xterm-256color")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&probe.home_dir);
    cmd
}

fn start(probe: &Probe) -> Target {
    let mut session = spawn_repl(command(probe));
    wait_for_text(&mut session, JOINED_PATTERN);
    wait_for(&mut session, SESSION_PROMPT);
    session
}

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    let _ = session.get_process().wait();
}

/// Runs `.mesh access requests` and returns the text through the summary line.
fn list(session: &mut Target) -> String {
    session.send(".mesh access requests\r").unwrap();
    wait_for_text(
        session,
        r"([0-9]+ requests?\. Names and intros|No requests to be trusted\.)",
    )
}

/// Waits for the question about `asker` and its menu, and returns the question text.
fn question(session: &mut Target, lead: &str, asker: &Asker) -> String {
    let pattern = format!(
        "{lead} to be trusted from {} / {}",
        asker.short_user(),
        asker.short_session()
    );
    let text = wait_for_text(session, &pattern);
    let menu = wait_for_text(session, MENU_READY);
    format!("{text}{menu}")
}

fn pick(session: &mut Target, downs: usize) {
    for _ in 0..downs {
        session.send(DOWN).unwrap();
        thread::sleep(Duration::from_millis(150));
    }
    session.send("\r").unwrap();
}

fn planted_rows(probe: &Probe) -> Vec<String> {
    fs::read_to_string(knocks_path(probe))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// Skip on every question walks all of them and leaves every request; Esc at the first
/// question stops the walk and leaves every request too.
#[test]
fn skip_and_esc_leave_every_request_listed() {
    let probe = new_probe("skip-esc");
    let (newest, older) = (Asker::new(), Asker::new());
    plant(
        &probe,
        &[newest.record("newest", 5), older.record("older", 30)],
    );
    let mut session = start(&probe);

    let table = list(&mut session);
    assert!(table.contains("2 requests."), "{table}");
    let first = question(&mut session, "Request", &newest);
    for option in [
        "Trust this session",
        "Decline",
        "Block this session",
        "Skip",
    ] {
        assert!(first.contains(option), "menu lacks {option:?}: {first}");
    }
    assert!(!first.to_lowercase().contains("knock"), "{first}");
    pick(&mut session, 3);
    let second = question(&mut session, "Request", &older);
    assert!(!second.to_lowercase().contains("knock"), "{second}");
    pick(&mut session, 3);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(
        !after.contains("Trusted") && !after.contains("Blocked") && !after.contains("Declined"),
        "{after}"
    );
    assert_eq!(planted_rows(&probe).len(), 2);

    let table = list(&mut session);
    assert!(
        table.contains("2 requests."),
        "Skip took a request off: {table}"
    );
    question(&mut session, "Request", &newest);
    session.send("\x1b").unwrap();
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(
        !after.contains(&format!("from {}", older.short_user())),
        "Esc must stop the walk, not move to the next session: {after}"
    );
    assert_eq!(planted_rows(&probe).len(), 2);
    let table = list(&mut session);
    assert!(
        table.contains("2 requests."),
        "Esc took a request off: {table}"
    );
    question(&mut session, "Request", &newest);
    session.send("\x1b").unwrap();
    wait_for(&mut session, SESSION_PROMPT);

    exit_clean(&mut session);
}

/// Block, Decline and Trust each take the session's requests off the list; a session
/// that asked twice is asked about once. Block and Trust land in the trust list;
/// Decline writes nothing there.
#[test]
fn block_decline_and_trust_take_requests_off_and_only_decline_records_nothing() {
    let probe = new_probe("act");
    let (blocked, declined, trusted) = (Asker::new(), Asker::new(), Asker::new());
    plant(
        &probe,
        &[
            blocked.record("let me in", 5),
            declined.record("hi", 10),
            trusted.record("again", 15),
            trusted.record("first", 20),
        ],
    );
    let mut session = start(&probe);

    let table = list(&mut session);
    assert!(table.contains("4 requests."), "{table}");
    question(&mut session, "Request", &blocked);
    pick(&mut session, 2);
    let out = wait_for_text(&mut session, r"Blocked [^\r\n]*lifts it\.");
    assert!(out.contains(&blocked.session), "{out}");
    question(&mut session, "Request", &declined);
    pick(&mut session, 1);
    let out = wait_for_text(&mut session, r"Declined [^\r\n]*ask again\.");
    assert!(
        out.contains(&format!(
            "Declined the request to be trusted from {} / {}",
            declined.short_user(),
            declined.short_session()
        )),
        "{out}"
    );
    question(&mut session, "2 requests", &trusted);
    pick(&mut session, 0);
    let out = wait_for_text(&mut session, r"Trusted [^\r\n]*");
    assert!(out.contains(trusted.short_session()), "{out}");
    wait_for(&mut session, SESSION_PROMPT);

    assert!(
        planted_rows(&probe).is_empty(),
        "every acted-on request is taken off: {:?}",
        planted_rows(&probe)
    );
    let table = list(&mut session);
    assert!(table.contains("No requests to be trusted."), "{table}");
    wait_for(&mut session, SESSION_PROMPT);

    let trust =
        fs::read_to_string(probe.config_dir.join("mesh").join("trust.yaml")).unwrap_or_default();
    assert!(trust.contains(&blocked.session), "{trust}");
    assert!(trust.contains(&trusted.session), "{trust}");
    assert!(
        !trust.contains(&declined.session) && !trust.contains(&declined.user),
        "Decline must record nothing: {trust}"
    );

    exit_clean(&mut session);
}
