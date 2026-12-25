//! Black-box coverage of the `<who>` pickers on the messaging, files, envoy memory and
//! naming commands, through the real `coyote` binary in a pty:
//!
//! - A bare `.mesh messaging send` offers the sessions seen and trusted; Esc returns to
//!   the prompt with nothing sent.
//! - A bare `.mesh files fetch` offers the same sessions, then asks for the path as text;
//!   Esc there returns to the prompt.
//! - A bare `.mesh people name` offers the users known, then asks for the name as text;
//!   the typed name is written.
//! - Sessions seen but not trusted are no candidates for send, request or fetch: the
//!   usage error, no picker.
//! - No retired mesh term (the `mesh::vocabulary` list) appears in a picker or a text
//!   prompt.
//!
//! A seen session is planted in the table of seen sessions before a cold start, and the
//! node joins through a loopback listener this test owns, held silent, like
//! `mesh_who_picker_repl.rs`. Every wait is bounded.
//!
//! A missing `<who>` without a terminal, or with the mesh off, keeps the usage error; the
//! unit tests cover those cases.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use expectrl::{Any, Eof, Expect, Regex};
use sha2::{Digest, Sha256};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    CURSOR_POSITION_QUERY, CURSOR_POSITION_QUERY_BYTES, Probe, Target, answer_cursor_queries,
    spawn_repl, utf8_text, wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";
const NAME_HASH: &str = "ea4f596696414cef9e38";
const MENU: &str = "type to filter";
const CONFIRM: &str = r"\(y/N\)";
const ESC: &str = "\x1b";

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

/// A peer's user ID and the session address derived from it.
struct Peer {
    user: String,
    session: String,
}

impl Peer {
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

    /// The peer as a row of the table of seen sessions, seen a minute ago.
    fn row(&self) -> String {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 60;
        format!(
            r#"{{"destination_hash":"{}","identity_hash":"{}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}}}}"#,
            self.session, self.user
        )
    }
}

fn new_probe(label: &str) -> Probe {
    let probe = Probe::fresh("coyote-who-picker-messaging", label);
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

fn plant_peers(probe: &Probe, peers: &[&Peer]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let rows: Vec<String> = peers.iter().map(|peer| peer.row()).collect();
    let path = mesh.join("peers.json");
    fs::write(
        &path,
        format!(r#"{{"version":2,"peers":[{}]}}"#, rows.join(",")),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn trust_list(probe: &Probe) -> String {
    fs::read_to_string(probe.config_dir.join("mesh").join("trust.yaml")).unwrap_or_default()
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
    wait_for_text(&mut session, SESSION_PROMPT);
    session
}

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    let _ = session.get_process().wait();
}

/// What a step ended on.
#[derive(Debug, PartialEq)]
enum End {
    Menu,
    Prompt,
}

/// Sends `keys` and waits for a menu or the next prompt drawn after the command ran.
/// Returns what it ended on and the plain text read. When `want` is the prompt, a menu
/// or y/N question repainted on the way is read past, so an unexpected question
/// surfaces as a timeout naming what was read.
fn step(session: &mut Target, keys: &str, want: &End) -> (End, String) {
    session.send(keys).expect("type");
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([
                Regex(MENU),
                Regex(CONFIRM),
                Regex(SESSION_PROMPT),
                Regex(CURSOR_POSITION_QUERY),
            ]))
            .unwrap_or_else(|err| panic!("after {keys:?}: {err}; read {:?}", utf8_text(&seen)));
        let involved = captures.as_bytes().to_vec();
        asked |= answer_cursor_queries(session, &involved);
        let matched = String::from_utf8_lossy(captures.get(0).unwrap_or_default()).to_string();
        seen.extend_from_slice(&involved);
        let text = utf8_text(&seen);
        if matched.as_bytes() == CURSOR_POSITION_QUERY_BYTES {
            continue;
        }
        if *want != End::Prompt && matched.contains(MENU) {
            return (End::Menu, text);
        }
        if matched.contains(MENU) || matched.contains("(y/N)") {
            continue;
        }
        if asked {
            return (End::Prompt, text);
        }
    }
}

/// `step` that must end on `want`.
fn expect_step(session: &mut Target, keys: &str, want: End) -> String {
    let (end, text) = step(session, keys, &want);
    assert_eq!(end, want, "after {keys:?}: {text}");
    assert_no_retired_terms(&text);
    text
}

/// Picks the highlighted option and waits for the text prompt asking `question`.
fn pick_then_text(session: &mut Target, question: &str) -> String {
    session.send("\r").expect("pick");
    let text = wait_for_text(session, question);
    assert_no_retired_terms(&text);
    text
}

fn assert_no_retired_terms(text: &str) {
    let lower = text.to_ascii_lowercase();
    for term in RETIRED {
        let hit = lower.match_indices(term).any(|(at, _)| {
            let before = lower[..at].chars().next_back();
            let after = lower[at + term.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        assert!(!hit, "retired term {term:?} in: {text}");
    }
}

fn trust_session(session: &mut Target, peer: &Peer) {
    let done = expect_step(
        session,
        &format!(".mesh access trust session {} --yes\r", peer.session),
        End::Prompt,
    );
    assert!(done.contains("Trusted"), "{done}");
}

/// A bare send offers the trusted seen session and not the untrusted one; Esc returns to
/// the prompt with nothing sent.
#[test]
fn bare_send_offers_the_trusted_session_and_esc_sends_nothing() {
    let probe = new_probe("send");
    let ada = Peer::new();
    let bob = Peer::new();
    plant_peers(&probe, &[&ada, &bob]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    let menu = expect_step(&mut session, ".mesh messaging send\r", End::Menu);
    assert!(menu.contains("Send to which session?"), "{menu}");
    assert!(menu.contains(ada.short_session()), "{menu}");
    assert!(!menu.contains(bob.short_session()), "{menu}");
    let after = expect_step(&mut session, ESC, End::Prompt);
    assert!(!after.contains("Sent "), "{after}");
    assert!(!after.contains("Usage:"), "{after}");

    exit_clean(&mut session);
}

/// A bare fetch offers the trusted seen session, then asks for the path as text; Esc
/// there returns to the prompt with nothing fetched.
#[test]
fn bare_fetch_offers_the_picker_then_asks_for_the_path() {
    let probe = new_probe("fetch");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    let menu = expect_step(&mut session, ".mesh files fetch\r", End::Menu);
    assert!(menu.contains("Fetch from which session?"), "{menu}");
    assert!(menu.contains(ada.short_session()), "{menu}");
    pick_then_text(&mut session, "Path to fetch:");
    let after = expect_step(&mut session, ESC, End::Prompt);
    assert!(!after.contains("Fetching"), "{after}");
    assert!(!after.contains("Usage:"), "{after}");

    exit_clean(&mut session);
}

/// A bare `.mesh people name` offers the user seen, asks for the name, and writes it.
#[test]
fn bare_people_name_picks_a_user_then_asks_the_name() {
    let probe = new_probe("people-name");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);

    let menu = expect_step(&mut session, ".mesh people name\r", End::Menu);
    assert!(menu.contains("Name which user?"), "{menu}");
    assert!(menu.contains(ada.short_user()), "{menu}");
    pick_then_text(&mut session, "Name to call them:");
    expect_step(&mut session, "Ada Lovelace\r", End::Prompt);
    assert!(
        trust_list(&probe).contains("Ada Lovelace"),
        "{}",
        trust_list(&probe)
    );

    exit_clean(&mut session);
}

/// A session seen but not trusted is no candidate for send, request or fetch, so each
/// prints its usage and asks nothing.
#[test]
fn an_untrusted_session_is_no_candidate_for_the_contact_verbs() {
    let probe = new_probe("untrusted");
    plant_peers(&probe, &[&Peer::new()]);
    let mut session = start(&probe);

    for (line, usage) in [
        (".mesh messaging send", "Usage: .mesh messaging send"),
        (".mesh messaging send \"hi\"", "Usage: .mesh messaging send"),
        (".mesh files request", "Usage: .mesh files request"),
        (".mesh files fetch", "Usage: .mesh files fetch"),
    ] {
        let out = expect_step(&mut session, &format!("{line}\r"), End::Prompt);
        assert!(out.contains(usage), "{line}: {out}");
    }

    exit_clean(&mut session);
}
