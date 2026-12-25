//! Black-box coverage of the `<who>` pickers on the people and access commands, through
//! the real `coyote` binary in a pty:
//!
//! - A bare `.mesh access trust` (likewise revoke, block, unblock) is a two-step picker:
//!   "One session" / "A user and every session of theirs", then the candidate. Giving
//!   `session` or `user` skips step one; `forget` (user only) and `ask` / `people info`
//!   (session) skip it too.
//! - Esc at either step changes nothing and returns to the prompt.
//! - After a pick, the command behaves as for a typed address: the same confirmation,
//!   `--yes` skips it, and the answer `n` changes nothing.
//! - Candidate sets: trust offers sessions seen and not trusted; revoke offers sessions
//!   with their own grant; ask offers sessions seen whose session and user are not
//!   blocked; unblock offers blocked users; forget offers users you know.
//! - No candidates, or the mesh off: the usage error, no picker.
//! - No retired mesh term (the `mesh::vocabulary` list) appears in a picker.
//!
//! A seen session is planted in the table of seen sessions before a cold start, and the
//! node joins through a loopback listener this test owns, held silent, like
//! `mesh_access_requests_walk_repl.rs`. Every wait is bounded.
//!
//! A missing `<who>` without a terminal keeps the usage error; the REPL refuses to start
//! without a terminal, so the unit tests cover that case.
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
const DOWN: &str = "\x1b[B";
const ESC: &str = "\x1b";
const ONE_SESSION: &str = "One session";
const A_USER: &str = "A user and every session of theirs";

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

fn new_probe(label: &str, mesh_on: bool) -> Probe {
    let probe = Probe::fresh("coyote-who-picker", label);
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

fn start(probe: &Probe, mesh_on: bool) -> Target {
    let mut session = spawn_repl(command(probe));
    if mesh_on {
        wait_for_text(&mut session, JOINED_PATTERN);
    }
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
    Confirm,
    Prompt,
}

/// Sends `keys` and waits for a menu, a y/N question, or the next prompt drawn after
/// the command ran. Returns what it ended on and the plain text read. When `want` is
/// the prompt, a menu or question repainted on the way (the y/N line redraws as the
/// answer is typed) is read past, so an unexpected question surfaces as a timeout
/// naming what was read.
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
        if *want != End::Prompt && matched.contains("(y/N)") {
            return (End::Confirm, text);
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

/// The y/N question's own lines, from the "This ..." sentence through `(y/N)`.
fn question_of(text: &str) -> String {
    let at = text
        .rfind("This ")
        .expect("the confirmation explains itself");
    text[at..].trim().to_string()
}

/// A bare trust asks "One session" / "A user and every session of theirs"; Esc at
/// step one and Esc at step two each return to the prompt with nothing trusted.
#[test]
fn bare_trust_is_two_steps_and_esc_at_either_changes_nothing() {
    let probe = new_probe("trust-esc", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);
    let before = trust_list(&probe);

    let menu = expect_step(&mut session, ".mesh access trust\r", End::Menu);
    assert!(
        menu.contains(ONE_SESSION) && menu.contains(A_USER),
        "{menu}"
    );
    let after = expect_step(&mut session, ESC, End::Prompt);
    assert!(!after.contains("Trusted"), "{after}");
    assert_eq!(trust_list(&probe), before, "Esc at step one wrote trust");

    expect_step(&mut session, ".mesh access trust\r", End::Menu);
    let candidates = expect_step(&mut session, "\r", End::Menu);
    assert!(candidates.contains(ada.short_session()), "{candidates}");
    let after = expect_step(&mut session, ESC, End::Prompt);
    assert!(!after.contains("Trusted"), "{after}");
    assert_eq!(trust_list(&probe), before, "Esc at step two wrote trust");

    exit_clean(&mut session);
}

/// A picked session gets the same confirmation a typed address gets; `n` changes
/// nothing, `y` trusts it. Once trusted it is no longer a trust candidate (nothing
/// left: usage), and it becomes a revoke candidate.
#[test]
fn picked_session_confirms_like_a_typed_address_then_moves_from_trust_to_revoke() {
    let probe = new_probe("trust-pick", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let typed = expect_step(
        &mut session,
        &format!(".mesh access trust session {}\r", ada.session),
        End::Confirm,
    );
    let typed_question = question_of(&typed);
    expect_step(&mut session, "n\r", End::Prompt);
    assert!(!trust_list(&probe).contains(&ada.session));

    let reach = expect_step(&mut session, ".mesh access trust\r", End::Menu);
    assert!(reach.contains(ONE_SESSION), "{reach}");
    expect_step(&mut session, "\r", End::Menu);
    let picked = expect_step(&mut session, "\r", End::Confirm);
    assert_eq!(
        question_of(&picked),
        typed_question,
        "a pick must confirm as the typed address does"
    );
    let no = expect_step(&mut session, "n\r", End::Prompt);
    assert!(!no.contains("Trusted"), "{no}");
    assert!(
        !trust_list(&probe).contains(&ada.session),
        "answering n trusted anyway"
    );

    expect_step(&mut session, ".mesh access trust\r", End::Menu);
    expect_step(&mut session, "\r", End::Menu);
    expect_step(&mut session, "\r", End::Confirm);
    let yes = expect_step(&mut session, "y\r", End::Prompt);
    assert!(yes.contains("Trusted"), "{yes}");
    assert!(
        trust_list(&probe).contains(&ada.session),
        "{}",
        trust_list(&probe)
    );

    let none = expect_step(&mut session, ".mesh access trust session\r", End::Prompt);
    assert!(
        none.contains("Usage: .mesh access trust"),
        "a trusted session is no candidate, so nothing is left: {none}"
    );

    let revoke = expect_step(&mut session, ".mesh access revoke session\r", End::Menu);
    assert!(
        !revoke.contains(ONE_SESSION),
        "`session` skips step one: {revoke}"
    );
    assert!(revoke.contains(ada.short_session()), "{revoke}");
    expect_step(&mut session, ESC, End::Prompt);
    assert!(trust_list(&probe).contains(&ada.session));

    exit_clean(&mut session);
}

/// `--yes` on a bare verb still offers the picker, then acts without the y/N question.
#[test]
fn yes_flag_survives_the_pick() {
    let probe = new_probe("trust-yes", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let menu = expect_step(
        &mut session,
        ".mesh access trust session --yes\r",
        End::Menu,
    );
    assert!(!menu.contains(ONE_SESSION), "{menu}");
    assert!(menu.contains(ada.short_session()), "{menu}");
    let done = expect_step(&mut session, "\r", End::Prompt);
    assert!(done.contains("Trusted"), "{done}");
    assert!(trust_list(&probe).contains(&ada.session));

    exit_clean(&mut session);
}

/// Bare `ask` and bare `people info` go straight to a session list; info on the
/// picked session shows its full user ID and address.
#[test]
fn bare_ask_and_info_pick_a_session_without_step_one() {
    let probe = new_probe("ask-info", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let ask = expect_step(&mut session, ".mesh access ask\r", End::Menu);
    assert!(!ask.contains(ONE_SESSION), "{ask}");
    assert!(ask.contains(ada.short_session()), "{ask}");
    expect_step(&mut session, ESC, End::Prompt);

    let info = expect_step(&mut session, ".mesh people info\r", End::Menu);
    assert!(!info.contains(ONE_SESSION), "{info}");
    assert!(info.contains(ada.short_session()), "{info}");
    let shown = expect_step(&mut session, "\r", End::Prompt);
    assert!(
        shown.contains(&ada.session) && shown.contains(&ada.user),
        "info on the pick names the full user ID and address: {shown}"
    );

    exit_clean(&mut session);
}

/// Block by user through both steps: `n` blocks nothing; `--yes` blocks. A blocked
/// user's session is then no `ask` candidate (none left: usage), and the user is an
/// `unblock` candidate.
#[test]
fn block_user_pick_then_ask_has_none_and_unblock_offers_the_user() {
    let probe = new_probe("block", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let none = expect_step(&mut session, ".mesh access unblock\r", End::Prompt);
    assert!(
        none.contains("Usage: .mesh access unblock"),
        "nothing is blocked yet: {none}"
    );

    expect_step(&mut session, ".mesh access block\r", End::Menu);
    session.send(DOWN).unwrap();
    thread::sleep(Duration::from_millis(200));
    let users = expect_step(&mut session, "\r", End::Menu);
    assert!(users.contains(ada.short_user()), "{users}");
    expect_step(&mut session, "\r", End::Confirm);
    expect_step(&mut session, "n\r", End::Prompt);
    assert!(
        !trust_list(&probe).contains(&ada.user),
        "answering n blocked anyway"
    );

    let users = expect_step(&mut session, ".mesh access block user --yes\r", End::Menu);
    assert!(!users.contains(ONE_SESSION), "{users}");
    let done = expect_step(&mut session, "\r", End::Prompt);
    assert!(done.contains("Blocked"), "{done}");
    assert!(
        trust_list(&probe).contains(&ada.user),
        "{}",
        trust_list(&probe)
    );

    let ask = expect_step(&mut session, ".mesh access ask\r", End::Prompt);
    assert!(
        ask.contains("Usage: .mesh access ask"),
        "a blocked user's session is no ask candidate: {ask}"
    );

    expect_step(&mut session, ".mesh access unblock\r", End::Menu);
    session.send(DOWN).unwrap();
    thread::sleep(Duration::from_millis(200));
    let blocked = expect_step(&mut session, "\r", End::Menu);
    assert!(blocked.contains(ada.short_user()), "{blocked}");
    expect_step(&mut session, ESC, End::Prompt);
    assert!(trust_list(&probe).contains(&ada.user));

    exit_clean(&mut session);
}

/// Bare `forget` is user-only, so it skips step one and lists users you know.
#[test]
fn bare_forget_skips_step_one() {
    let probe = new_probe("forget", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    expect_step(&mut session, ".mesh access trust user --yes\r", End::Menu);
    let done = expect_step(&mut session, "\r", End::Prompt);
    assert!(done.contains("Trusted"), "{done}");

    let forget = expect_step(&mut session, ".mesh access forget\r", End::Menu);
    assert!(!forget.contains(ONE_SESSION), "{forget}");
    assert!(forget.contains(ada.short_user()), "{forget}");
    expect_step(&mut session, ESC, End::Prompt);
    assert!(trust_list(&probe).contains(&ada.user));

    exit_clean(&mut session);
}

/// With nobody seen, or the mesh off, every bare verb prints its usage and asks nothing.
#[test]
fn no_candidates_or_mesh_off_prints_the_usage() {
    for mesh_on in [true, false] {
        let probe = new_probe(if mesh_on { "empty" } else { "off" }, mesh_on);
        if !mesh_on {
            plant_peers(&probe, &[&Peer::new()]);
        }
        let mut session = start(&probe, mesh_on);
        for (line, usage) in [
            (".mesh access trust", "Usage: .mesh access trust"),
            (".mesh access trust session", "Usage: .mesh access trust"),
            (".mesh access block", "Usage: .mesh access block"),
            (".mesh access ask", "Usage: .mesh access ask"),
            (".mesh access forget", "Usage: .mesh access forget"),
            (".mesh people info", "Usage: .mesh people info"),
        ] {
            let out = expect_step(&mut session, &format!("{line}\r"), End::Prompt);
            assert!(out.contains(usage), "mesh on={mesh_on} {line}: {out}");
        }
        exit_clean(&mut session);
    }
}

/// Spec-first (owner ruling b): trust offers users not trusted for every session;
/// revoke offers users trusted for every session and sessions with their own grant.
/// After `trust user`, the user leaves trust's user list and joins revoke's, while
/// the session (covered by the user grant, no grant of its own) is no revoke
/// candidate. With nothing trusted, a bare revoke prints the usage.
#[test]
fn trusted_user_moves_from_trust_to_revoke_and_session_has_no_own_grant() {
    let probe = new_probe("trust-user", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let none = expect_step(&mut session, ".mesh access revoke\r", End::Prompt);
    assert!(
        none.contains("Usage: .mesh access revoke"),
        "nothing is trusted yet: {none}"
    );

    let users = expect_step(&mut session, ".mesh access trust user --yes\r", End::Menu);
    assert!(!users.contains(ONE_SESSION), "{users}");
    assert!(users.contains(ada.short_user()), "{users}");
    let done = expect_step(&mut session, "\r", End::Prompt);
    assert!(done.contains("Trusted"), "{done}");
    assert!(
        trust_list(&probe).contains(&ada.user),
        "{}",
        trust_list(&probe)
    );

    let again = expect_step(&mut session, ".mesh access trust user\r", End::Prompt);
    assert!(
        again.contains("Usage: .mesh access trust"),
        "a user trusted for every session is no trust candidate: {again}"
    );

    let revoke = expect_step(&mut session, ".mesh access revoke user\r", End::Menu);
    assert!(revoke.contains(ada.short_user()), "{revoke}");
    expect_step(&mut session, ESC, End::Prompt);
    assert!(trust_list(&probe).contains(&ada.user), "Esc revoked");

    let sessions = expect_step(&mut session, ".mesh access revoke session\r", End::Prompt);
    assert!(
        sessions.contains("Usage: .mesh access revoke"),
        "the session has no grant of its own: {sessions}"
    );

    exit_clean(&mut session);
}

/// Spec-first (owner ruling b): block offers sessions not blocked; unblock offers
/// blocked sessions; ask offers sessions not blocked. Blocking the one session through
/// the picker empties block-session and ask, and fills unblock-session.
#[test]
fn blocked_session_leaves_block_and_ask_and_joins_unblock() {
    let probe = new_probe("block-session", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    let menu = expect_step(&mut session, ".mesh access block --yes\r", End::Menu);
    assert!(
        menu.contains(ONE_SESSION) && menu.contains(A_USER),
        "{menu}"
    );
    let sessions = expect_step(&mut session, "\r", End::Menu);
    assert!(sessions.contains(ada.short_session()), "{sessions}");
    let done = expect_step(&mut session, "\r", End::Prompt);
    assert!(done.contains("Blocked"), "{done}");
    assert!(
        trust_list(&probe).contains(&ada.session),
        "{}",
        trust_list(&probe)
    );

    let again = expect_step(&mut session, ".mesh access block session\r", End::Prompt);
    assert!(
        again.contains("Usage: .mesh access block"),
        "a blocked session is no block candidate: {again}"
    );
    let ask = expect_step(&mut session, ".mesh access ask\r", End::Prompt);
    assert!(
        ask.contains("Usage: .mesh access ask"),
        "a blocked session is no ask candidate: {ask}"
    );

    let unblock = expect_step(&mut session, ".mesh access unblock session\r", End::Menu);
    assert!(!unblock.contains(ONE_SESSION), "{unblock}");
    assert!(unblock.contains(ada.short_session()), "{unblock}");
    expect_step(&mut session, ESC, End::Prompt);
    assert!(trust_list(&probe).contains(&ada.session), "Esc unblocked");

    exit_clean(&mut session);
}

/// Spec-first (owner ruling b): info lists sessions seen, then users known.
#[test]
fn bare_info_lists_sessions_then_users() {
    let probe = new_probe("info-order", true);
    let ada = Peer::new();
    plant_peers(&probe, &[&ada]);
    let mut session = start(&probe, true);

    expect_step(&mut session, ".mesh access trust user --yes\r", End::Menu);
    expect_step(&mut session, "\r", End::Prompt);

    let info = expect_step(&mut session, ".mesh people info\r", End::Menu);
    let menu = &info[info.rfind("Show which").unwrap_or(0)..];
    let at_session = menu.find(&format!("{} / {}", ada.short_user(), ada.short_session()));
    let at_user = menu.find(&format!("({})", ada.short_user()));
    assert!(
        matches!((at_session, at_user), (Some(s), Some(u)) if s < u),
        "the session, then the user: {menu}"
    );
    expect_step(&mut session, ESC, End::Prompt);

    exit_clean(&mut session);
}
