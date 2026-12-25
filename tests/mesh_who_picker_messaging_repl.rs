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
//! - Send, request and fetch list trusted sessions newest first, leaving out a blocked
//!   session and a session whose user is blocked.
//! - Text given in quotes survives the pick; text typed at the text prompt is text, so
//!   an `--attach` inside it attaches nothing; a blank answer sends nothing.
//! - A bare `.mesh files request` asks for the paths after the pick; a bare
//!   `.mesh session name` asks for the label; a bare `.mesh envoy memory forget` offers
//!   the users the envoy remembers, with no `all` entry.
//! - `.mesh files list` and `.mesh files allow --peer` take `<who>` as optional: no
//!   picker.
//! - With no candidates, or with the mesh off, each bare verb prints its usage.
//! - No retired mesh term (the `mesh::vocabulary` list) appears in a picker or a text
//!   prompt.
//!
//! A seen session is planted in the table of seen sessions before a cold start, and the
//! node joins through a loopback listener this test owns, held silent, like
//! `mesh_who_picker_repl.rs`. Every wait is bounded.
//!
//! A missing `<who>` without a terminal keeps the usage error; the unit tests cover it.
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

    /// The peer as a row of the table of seen sessions, seen `secs_ago` seconds ago.
    fn row_seen(&self, secs_ago: u64) -> String {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - secs_ago;
        format!(
            r#"{{"destination_hash":"{}","identity_hash":"{}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}}}}"#,
            self.session, self.user
        )
    }
}

fn new_probe(label: &str) -> Probe {
    new_probe_mesh(label, true)
}

fn new_probe_mesh(label: &str, mesh_on: bool) -> Probe {
    let probe = Probe::fresh("coyote-who-picker-messaging", label);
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

fn plant_peers(probe: &Probe, peers: &[&Peer]) {
    let seen: Vec<(&Peer, u64)> = peers.iter().map(|peer| (*peer, 60)).collect();
    plant_peers_seen(probe, &seen);
}

/// Plants each peer as seen the given number of seconds ago.
fn plant_peers_seen(probe: &Probe, peers: &[(&Peer, u64)]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let rows: Vec<String> = peers
        .iter()
        .map(|(peer, ago)| peer.row_seen(*ago))
        .collect();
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

/// `start` for a probe with the mesh off: no join line comes.
fn start_off(probe: &Probe) -> Target {
    let mut session = spawn_repl(command(probe));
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

/// Plants one envoy store remembering one thread of `peer`, as if the envoy had
/// answered them once.
fn plant_envoy_memory(probe: &Probe, peer: &Peer) -> std::path::PathBuf {
    let mesh = probe.dirs().cache.join("mesh");
    let stores = mesh.join("envoy-sessions");
    let store = stores.join(uuid::Uuid::new_v4().simple().to_string());
    fs::create_dir_all(&store).unwrap();
    for dir in [probe.dirs().cache, mesh, stores, store.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let key = hex(&Sha256::digest(peer.user.as_bytes()));
    let record = store.join(format!("{key}.yaml"));
    fs::write(
        &record,
        format!(
            "version: 1\nidentity: {}\ndestination: {}\nthread: t1\nlast_used: {now}\nturns:\n- role: user\n  text: hi\n",
            peer.user, peer.session
        ),
    )
    .unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    let index = store.join("index.json");
    fs::write(
        &index,
        format!(
            r#"{{"version":1,"entries":[{{"key":"{key}","identity":"{}","destination":"{}","thread":"t1","last_used":"{now}","turns":1,"bytes":2}}],"store_last_used":"{now}"}}"#,
            peer.user, peer.session
        ),
    )
    .unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    index
}

/// Spec: after a pick the line is re-read with the full address in front, so text given
/// in quotes is kept and only the confirmation follows; no text prompt.
#[test]
fn send_with_quoted_text_picks_then_confirms_the_given_text() {
    let probe = new_probe("send-quoted");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    let menu = expect_step(
        &mut session,
        ".mesh messaging send \"hello there\"\r",
        End::Menu,
    );
    assert!(menu.contains("Send to which session?"), "{menu}");
    session.send("\r").expect("pick");
    let preview = wait_for_text(&mut session, CONFIRM);
    assert_no_retired_terms(&preview);
    assert!(preview.contains(ada.short_session()), "{preview}");
    assert!(!preview.contains("Text to send:"), "{preview}");
    assert!(!preview.contains("Usage:"), "{preview}");
    let after = expect_step(&mut session, "n\r", End::Prompt);
    assert!(!after.contains("Sent "), "{after}");

    exit_clean(&mut session);
}

/// Spec: with only flags on the line the target is picked, then the text is asked for.
/// Typed text is sent as typed: a quote or `--attach` inside it cannot change parsing.
/// A blank answer sends nothing.
#[test]
fn send_text_prompt_takes_text_verbatim_and_blank_sends_nothing() {
    let probe = new_probe("send-typed");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    // Blank answer: back to the prompt, no confirmation, no usage, nothing sent.
    expect_step(&mut session, ".mesh messaging send\r", End::Menu);
    pick_then_text(&mut session, "Text to send:");
    let blank = expect_step(&mut session, "\r", End::Prompt);
    assert!(!blank.contains("Sent "), "{blank}");
    assert!(!blank.contains("Usage:"), "{blank}");
    assert!(!blank.contains("(y/N)"), "{blank}");

    // Only a flag on the line still counts as missing.
    let menu = expect_step(&mut session, ".mesh messaging send --yes\r", End::Menu);
    assert!(menu.contains(ada.short_session()), "{menu}");
    let esc = expect_step(&mut session, ESC, End::Prompt);
    assert!(!esc.contains("Sent "), "{esc}");

    // Control: a typed `--attach` on the line is parsed and the preview names the file.
    tempfile_in(&probe, "attached.txt");
    session
        .send(format!(
            ".mesh messaging send {} \"x\" --attach attached.txt\r",
            ada.session
        ))
        .expect("type");
    let control = wait_for_text(&mut session, CONFIRM);
    expect_step(&mut session, "n\r", End::Prompt);

    // The same words typed at the text prompt are text: no attachment in the preview.
    let typed = "say \"hi\" --attach attached.txt";
    expect_step(&mut session, ".mesh messaging send\r", End::Menu);
    pick_then_text(&mut session, "Text to send:");
    session.send(format!("{typed}\r")).expect("type the text");
    let preview = wait_for_text(&mut session, CONFIRM);
    assert_no_retired_terms(&preview);
    assert!(!preview.contains("Usage:"), "{preview}");
    let name = "attached.txt";
    assert!(
        control.contains(name),
        "control preview names no file: {control}"
    );
    // Only the echo of the typed answer may name the file.
    let tail = preview.rsplit(typed).next().unwrap_or_default();
    assert!(
        !tail.contains(name),
        "typed text was parsed as --attach: {preview}"
    );
    let after = expect_step(&mut session, "n\r", End::Prompt);
    assert!(!after.contains("Sent "), "{after}");

    exit_clean(&mut session);
}

fn tempfile_in(probe: &Probe, name: &str) -> std::path::PathBuf {
    let path = probe.home_dir.join(name);
    fs::write(&path, "attached\n").unwrap();
    path
}

/// Spec: send's candidates are sessions seen and trusted, with neither the session nor
/// its user blocked, newest first.
#[test]
fn send_candidates_are_newest_first_and_skip_blocked_sessions_and_users() {
    let probe = new_probe("send-order");
    let ada = Peer::new();
    let bob = Peer::new();
    let cyd = Peer::new();
    let dan = Peer::new();
    plant_peers_seen(&probe, &[(&ada, 300), (&bob, 30), (&cyd, 10), (&dan, 20)]);
    let mut session = start(&probe);
    for peer in [&ada, &bob, &cyd, &dan] {
        trust_session(&mut session, peer);
    }
    let blocked = expect_step(
        &mut session,
        &format!(".mesh access block session {} --yes\r", cyd.session),
        End::Prompt,
    );
    assert!(blocked.contains("Blocked"), "{blocked}");
    let blocked = expect_step(
        &mut session,
        &format!(".mesh access block user {} --yes\r", dan.user),
        End::Prompt,
    );
    assert!(blocked.contains("Blocked"), "{blocked}");

    for line in [
        ".mesh messaging send",
        ".mesh files request",
        ".mesh files fetch",
    ] {
        let menu = expect_step(&mut session, &format!("{line}\r"), End::Menu);
        let at_ada = menu.find(ada.short_session());
        let at_bob = menu.find(bob.short_session());
        assert!(at_ada.is_some() && at_bob.is_some(), "{line}: {menu}");
        assert!(at_bob < at_ada, "{line}: not newest first: {menu}");
        assert!(
            !menu.contains(cyd.short_session()),
            "{line}: blocked session: {menu}"
        );
        assert!(
            !menu.contains(dan.short_session()),
            "{line}: blocked user: {menu}"
        );
        expect_step(&mut session, ESC, End::Prompt);
    }

    exit_clean(&mut session);
}

/// Spec: a bare files request picks the session, then asks for the paths; Esc there
/// returns to the prompt with nothing asked.
#[test]
fn bare_request_picks_then_asks_for_paths_and_esc_asks_nothing() {
    let probe = new_probe("request");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    let menu = expect_step(&mut session, ".mesh files request\r", End::Menu);
    assert!(menu.contains("Ask which session for files?"), "{menu}");
    assert!(menu.contains(ada.short_session()), "{menu}");
    pick_then_text(&mut session, "Paths to ask for");
    let after = expect_step(&mut session, ESC, End::Prompt);
    assert!(!after.contains("Usage:"), "{after}");
    assert!(!after.contains("(y/N)"), "{after}");

    exit_clean(&mut session);
}

/// Spec: a bare `.mesh session name` offers the sessions seen, then asks for the label;
/// a blank answer writes nothing.
#[test]
fn bare_session_name_picks_a_session_then_asks_the_label() {
    let probe = new_probe("session-name");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);

    let menu = expect_step(&mut session, ".mesh session name\r", End::Menu);
    assert!(menu.contains("Label which session?"), "{menu}");
    assert!(menu.contains(ada.short_session()), "{menu}");
    pick_then_text(&mut session, "Label for this session:");
    let blank = expect_step(&mut session, "\r", End::Prompt);
    assert!(!blank.contains("Usage:"), "{blank}");
    let before = trust_list(&probe);

    expect_step(&mut session, ".mesh session name\r", End::Menu);
    pick_then_text(&mut session, "Label for this session:");
    let done = expect_step(&mut session, "laptop\r", End::Prompt);
    assert!(!done.contains("Usage:"), "{done}");
    assert!(!before.contains("laptop"), "blank wrote a label: {before}");
    let menu = expect_step(&mut session, ".mesh session name\r", End::Menu);
    assert!(
        menu.contains("laptop"),
        "the label did not land: {done}\n{menu}"
    );
    expect_step(&mut session, ESC, End::Prompt);

    exit_clean(&mut session);
}

/// Spec: a bare envoy memory forget offers the users the envoy remembers (never an
/// "all" entry); Esc forgets nothing, a pick forgets that user.
#[test]
fn bare_envoy_memory_forget_offers_remembered_users() {
    let probe = new_probe("forget");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let index = plant_envoy_memory(&probe, &ada);
    let mut session = start(&probe);

    let menu = expect_step(&mut session, ".mesh envoy memory forget\r", End::Menu);
    assert!(
        menu.contains("Forget what the envoy remembers of which user?"),
        "{menu}"
    );
    assert!(menu.contains(ada.short_user()), "{menu}");
    assert!(
        !menu
            .lines()
            .any(|line| line.trim().trim_start_matches('>').trim() == "all"),
        "an all entry is listed: {menu}"
    );
    expect_step(&mut session, ESC, End::Prompt);
    assert!(
        fs::read_to_string(&index).unwrap().contains(&ada.user),
        "Esc forgot"
    );

    expect_step(&mut session, ".mesh envoy memory forget\r", End::Menu);
    session.send("\r").expect("pick");
    let ask = wait_for_text(&mut session, CONFIRM);
    assert_no_retired_terms(&ask);
    assert!(ask.contains(ada.short_user()), "{ask}");
    let done = expect_step(&mut session, "y\r", End::Prompt);
    assert!(!done.contains("Usage:"), "{done}");
    assert!(
        !fs::read_to_string(&index)
            .unwrap_or_default()
            .contains(&ada.user),
        "the pick forgot nothing: {done}"
    );

    exit_clean(&mut session);
}

/// Spec (owner ruling): files list and files allow --peer take `<who>` as optional, so
/// they get no picker.
#[test]
fn optional_who_verbs_get_no_picker() {
    let probe = new_probe("optional");
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe);
    trust_session(&mut session, &ada);

    for line in [".mesh files list", ".mesh files allow --peer"] {
        let out = expect_step(&mut session, &format!("{line}\r"), End::Prompt);
        assert!(!out.contains(MENU), "{line}: {out}");
        assert!(!out.contains("which session?"), "{line}: {out}");
    }

    exit_clean(&mut session);
}

/// Spec U7: with no candidates (mesh on, nothing seen) or with the mesh off, every bare
/// verb prints its usage and asks nothing.
#[test]
fn no_candidates_or_mesh_off_prints_the_usage() {
    for mesh_on in [true, false] {
        let probe = new_probe_mesh(if mesh_on { "empty" } else { "off" }, mesh_on);
        if !mesh_on {
            let ada = Peer::new();
            plant_peers(&probe, &[&ada]);
            plant_envoy_memory(&probe, &ada);
        }
        let mut session = if mesh_on {
            start(&probe)
        } else {
            start_off(&probe)
        };
        for (line, usage) in [
            (".mesh messaging send", "Usage: .mesh messaging send"),
            (".mesh files request", "Usage: .mesh files request"),
            (".mesh files fetch", "Usage: .mesh files fetch"),
            (
                ".mesh envoy memory forget",
                "Usage: .mesh envoy memory forget",
            ),
            (".mesh people name", "Usage: .mesh people name"),
            (".mesh session name", "Usage: .mesh session name"),
        ] {
            let out = expect_step(&mut session, &format!("{line}\r"), End::Prompt);
            assert!(!out.contains(MENU), "mesh on={mesh_on} {line}: {out}");
            assert!(out.contains(usage), "mesh on={mesh_on} {line}: {out}");
        }
        exit_clean(&mut session);
    }
}
