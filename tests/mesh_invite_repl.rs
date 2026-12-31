//! Black-box coverage of the `.mesh invite` group, through the real `coyote` binary in a
//! pty:
//!
//! - The group has a default action: a bare `.mesh invite`, or one that starts with a flag,
//!   makes a code exactly like `.mesh invite create`.
//! - Creating needs the mesh on; with it off the create is refused. Bad flags (`--uses`
//!   outside 1..100, `--expires` over 30d) are refused before the mesh check, so with the
//!   mesh off the refusal names the flag, not the mesh.
//! - `.mesh invite list` works with the mesh off and on; with codes outstanding it shows
//!   the columns label | trusts | uses left | expires | made | id, and its footer says
//!   codes are never kept and names `.mesh invite cancel <label or id>`.
//! - `.mesh invite cancel <code|label|id>` cancels an open invite by its code, its exact
//!   label or a prefix of its id; one that matches nothing (including a code already
//!   cancelled) is an error.
//! - `.mesh invite accept` alone prints its usage, and a mistyped reply code is refused
//!   with the code's decode error, before the mesh check.
//! - Creating names the accept step, `.mesh invite accept <reply-code>`.
//! - Accept refuses an invite code pasted in place of a reply, a reply naming this
//!   session, and a reply from a session you blocked; none of them trusts anyone or
//!   spends a use.
//! - A reply from a session not yet seen is refused as not reachable yet, trusting no
//!   one and spending no use.
//! - A reply for an invite this session never made and one for a cancelled invite get
//!   the same refusal.
//! - With the mesh off, a well-formed reply code is refused, naming `.mesh on`.
//! - A reply from a seen session for an open invite trusts that session and spends
//!   exactly one use.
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

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use expectrl::{Any, Eof, Expect, Regex};
use sha2::{Digest, Sha256};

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
    if !accept_typo.starts_with("Error:") || !accept_typo.contains("This code cannot contain 'u'") {
        failures.push(format!(
            "accept of a mistyped code is not the decode error: {accept_typo}"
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
    for column in ["label", "trusts", "uses left", "expires", "made", "id"] {
        if !lower.contains(column) {
            failures.push(format!("list lacks the {column:?} column"));
        }
    }
    if !lower.contains(".mesh invite cancel <label or id>")
        || !lower.contains("codes are never kept")
    {
        failures
            .push("list footer does not say codes are never kept and name the cancel".to_string());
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

// Reply codes for `.mesh invite accept` are built here from the code layout in
// `src/mesh/invite.rs` (version, 16-byte session address, 10-byte token, base32 in
// groups of four, two GF(32) check symbols, the reply offset folded into the check).
// The token is read back from the invite code a real `.mesh invite create` printed. A
// replying session counts as seen once a peer-table row is planted before a cold start.

/// The name hash every coyote session address is derived under.
const NAME_HASH: &str = "ea4f596696414cef9e38";
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PAYLOAD_LEN: usize = 1 + 16 + 10;
const DATA_SYMBOLS: usize = (PAYLOAD_LEN * 8).div_ceil(5);
const REPLY_OFFSET: [u8; 2] = [1, 0b1_0010];
/// The refusal for a reply from a session this one has not seen.
const NOT_REACHABLE: &str = "not reachable yet; try again once both sessions are on the mesh";

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        b >>= 1;
        a <<= 1;
        if a & 0b10_0000 != 0 {
            a ^= 0b10_0101;
        }
    }
    product
}

fn checksum(reply: bool, data: &[u8]) -> [u8; 2] {
    let (mut c1, mut c2, mut weight) = (0, 0, 1);
    for (i, &value) in data.iter().enumerate() {
        if i % 30 == 0 {
            weight = 1;
        }
        c1 ^= value;
        c2 ^= gf_mul(weight, value);
        weight = gf_mul(weight, 2);
    }
    if reply {
        [c1 ^ REPLY_OFFSET[0], c2 ^ REPLY_OFFSET[1]]
    } else {
        [c1, c2]
    }
}

fn encode(reply: bool, address: &[u8], token: &[u8]) -> String {
    let mut payload = vec![1u8];
    payload.extend_from_slice(address);
    payload.extend_from_slice(token);
    let bit = |i: usize| {
        if i < PAYLOAD_LEN * 8 {
            (payload[i / 8] >> (7 - i % 8)) & 1
        } else {
            0
        }
    };
    let data: Vec<u8> = (0..DATA_SYMBOLS)
        .map(|k| (0..5).fold(0, |acc, j| (acc << 1) | bit(k * 5 + j)))
        .collect();
    let symbols: Vec<char> = data
        .iter()
        .chain(&checksum(reply, &data))
        .map(|&v| char::from(ALPHABET[usize::from(v)]))
        .collect();
    let groups: Vec<String> = symbols.chunks(4).map(|g| g.iter().collect()).collect();
    format!("mesh-{}", groups.join("-"))
}

/// The token an invite code carries, when it checks out as an invite code.
fn invite_token(code: &str) -> Vec<u8> {
    let values: Vec<u8> = code["mesh-".len()..]
        .chars()
        .filter(|&c| c != '-')
        .map(|c| {
            ALPHABET
                .iter()
                .position(|&s| char::from(s) == c)
                .map(|v| v as u8)
                .unwrap_or_else(|| panic!("not a code symbol {c:?} in {code}"))
        })
        .collect();
    assert_eq!(values.len(), DATA_SYMBOLS + 2, "not a whole code: {code}");
    let (data, sent) = values.split_at(DATA_SYMBOLS);
    assert_eq!(
        checksum(false, data),
        [sent[0], sent[1]],
        "not an invite code: {code}"
    );
    let mut payload = [0u8; PAYLOAD_LEN];
    for i in 0..PAYLOAD_LEN * 8 {
        let bit = (data[i / 5] >> (4 - i % 5)) & 1;
        payload[i / 8] |= bit << (7 - i % 8);
    }
    payload[17..].to_vec()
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

/// A user ID and the session address derived from it, as a peer's session would carry them.
struct Replier {
    user: String,
    session: String,
}

impl Replier {
    fn new() -> Self {
        let user = uuid::Uuid::new_v4().simple().to_string();
        let mut hasher = Sha256::new();
        hasher.update(hex_bytes(NAME_HASH));
        hasher.update(hex_bytes(&user));
        let session = hex(&hasher.finalize()[..16]);
        Self { user, session }
    }

    /// The reply code this session would send back for the invite `token`.
    fn reply(&self, token: &[u8]) -> String {
        encode(true, &hex_bytes(&self.session), token)
    }
}

fn identity_log(probe: &Probe) -> PathBuf {
    probe.config_dir.join("mesh-own-identity.log")
}

/// `new_probe` plus a `mesh.started` hook that records this session's address.
fn accept_probe(label: &str, mesh_on: bool) -> Probe {
    let probe = Probe::fresh("coyote-mesh-accept", label);
    let started = format!(
        r#"echo "$COYOTE_MESH_DESTINATION" > "{}""#,
        identity_log(&probe).display()
    );
    DryRunConfig::default()
        .vault_password_file(&probe.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "save_session: false\n\
             hooks:\n\
             \x20 mesh.started:\n\
             \x20   - name: mark\n\
             \x20     command: '{started}'\n\
             mesh:\n\
             \x20 enabled: {mesh_on}\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {}}}\n",
            silent_relay()
        ))
        .write(&probe.config_dir);
    probe
}

fn own_session(probe: &Probe) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(identity_log(probe)) {
            let id = text.trim();
            if id.len() == 32 {
                return id.to_string();
            }
        }
        assert!(
            Instant::now() < deadline,
            "mesh.started never wrote the session"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Plants a peer-table row for each replier, seen just now, before the session starts.
fn plant_heard(probe: &Probe, repliers: &[&Replier]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rows: Vec<String> = repliers
        .iter()
        .map(|p| {
            format!(
                r#"{{"destination_hash":"{}","identity_hash":"{}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{now},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{now},"nanos_since_epoch":0}}}}"#,
                p.session, p.user
            )
        })
        .collect();
    let path = mesh.join("peers.json");
    fs::write(
        &path,
        format!(r#"{{"version":2,"peers":[{}]}}"#, rows.join(",")),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn trust_file(probe: &Probe) -> String {
    fs::read_to_string(probe.config_dir.join("mesh").join("trust.yaml")).unwrap_or_default()
}

/// The "uses left" cell of the invite row labelled `label`, if listed.
fn uses_left(list: &str, label: &str) -> Option<String> {
    list.lines()
        .find(|l| {
            l.trim_start_matches(['\u{2502}', ' '])
                .split('\u{2506}')
                .next()
                .is_some_and(|c| c.trim() == label)
        })
        .and_then(|row| row.split('\u{2506}').nth(2))
        .map(|c| c.trim().to_string())
}

/// Create names the accept step; an invite code, this session's own reply code, and a
/// session you blocked are each refused, with nothing trusted and no use spent.
#[test]
fn accept_refuses_an_invite_code_its_own_session_and_a_blocked_session() {
    let blocked = Replier::new();
    let probe = accept_probe("accept-refusals", true);
    plant_heard(&probe, &[&blocked]);
    let mut session = start(&probe, true);
    let own = own_session(&probe);

    let create = run(&mut session, ".mesh invite --uses 2 --label acc");
    let code = code_in(&create);
    let token = invite_token(&code);
    let as_invite = run(&mut session, &format!(".mesh invite accept {code}"));
    let own_reply = encode(true, &hex_bytes(&own), &token);
    let as_own = run(&mut session, &format!(".mesh invite accept {own_reply}"));
    let block = run(
        &mut session,
        &format!(".mesh access block session {} --yes", blocked.session),
    );
    let trust_before = trust_file(&probe);
    let as_blocked = run(
        &mut session,
        &format!(".mesh invite accept {}", blocked.reply(&token)),
    );
    let list = run(&mut session, ".mesh invite list");
    exit_clean(&mut session);

    let all = [
        ("create", &create),
        ("as_invite", &as_invite),
        ("as_own", &as_own),
        ("block", &block),
        ("as_blocked", &as_blocked),
        ("list", &list),
    ];
    for (name, text) in all {
        eprintln!("--- {name}\n{text}");
    }
    let mut failures = Vec::new();
    if !create.contains(".mesh invite accept <reply-code>") {
        failures.push(format!("create does not name the accept step: {create}"));
    }
    if !as_invite.starts_with("Error:") || !as_invite.contains("reply code") {
        failures.push(format!("an invite code is not refused as one: {as_invite}"));
    }
    if !as_own.starts_with("Error:") || !as_own.contains("names this session") {
        failures.push(format!("this session's own reply is not refused: {as_own}"));
    }
    if trust_file(&probe).contains(&own) {
        failures.push("this session was trusted".to_string());
    }
    if !as_blocked.starts_with("Error:") || !as_blocked.contains("blocked") {
        failures.push(format!("a blocked session is not refused: {as_blocked}"));
    }
    if trust_file(&probe) != trust_before {
        failures.push("the blocked refusal changed the trust list".to_string());
    }
    if uses_left(&list, "acc").as_deref() != Some("2") {
        failures.push(format!("a refusal spent a use:\n{list}"));
    }
    for (name, text) in all {
        let retired = retired_terms_in(text);
        if !retired.is_empty() {
            failures.push(format!("{name}: retired terms {retired:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A reply from a session not seen on a silent relay is refused as not reachable yet;
/// nothing is trusted and the invite keeps its uses.
#[test]
fn accept_from_an_unheard_session_is_not_reachable_and_spends_no_use() {
    let replier = Replier::new();
    let probe = accept_probe("accept-unheard", true);
    let mut session = start(&probe, true);

    let create = run(&mut session, ".mesh invite --uses 1 --label acc");
    let token = invite_token(&code_in(&create));
    let started = Instant::now();
    let out = run(
        &mut session,
        &format!(".mesh invite accept {}", replier.reply(&token)),
    );
    let took = started.elapsed();
    let list = run(&mut session, ".mesh invite list");
    exit_clean(&mut session);

    eprintln!("--- accept ({took:?})\n{out}\n--- list\n{list}");
    let mut failures = Vec::new();
    if !out.contains("Error:") {
        failures.push(format!("an unheard reply is not an error: {out}"));
    }
    if !out.contains(NOT_REACHABLE) {
        failures.push(format!("the refusal is not the not-reachable text: {out}"));
    }
    if trust_file(&probe).contains(&replier.session) {
        failures.push(format!(
            "an unheard replier was trusted: {}",
            trust_file(&probe)
        ));
    }
    if uses_left(&list, "acc").as_deref() != Some("1") {
        failures.push(format!("the unheard reply spent a use:\n{list}"));
    }
    let retired = retired_terms_in(&out);
    if !retired.is_empty() {
        failures.push(format!("retired terms {retired:?}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A heard session's reply for an invite this store never made, or one already
/// cancelled, is refused the same way; nothing is trusted.
#[test]
fn accept_for_an_unknown_or_cancelled_invite_is_refused() {
    let replier = Replier::new();
    let probe = accept_probe("accept-unknown", true);
    plant_heard(&probe, &[&replier]);
    let mut session = start(&probe, true);

    let unknown = run(
        &mut session,
        &format!(".mesh invite accept {}", replier.reply(b"nosuchtokn")),
    );
    let create = run(&mut session, ".mesh invite --label gone");
    let code = code_in(&create);
    let token = invite_token(&code);
    let cancel = run(&mut session, &format!(".mesh invite cancel {code}"));
    let cancelled = run(
        &mut session,
        &format!(".mesh invite accept {}", replier.reply(&token)),
    );
    exit_clean(&mut session);

    eprintln!("--- unknown\n{unknown}\n--- cancel\n{cancel}\n--- cancelled\n{cancelled}");
    let mut failures = Vec::new();
    for (name, text) in [("unknown", &unknown), ("cancelled", &cancelled)] {
        if !text.starts_with("Error:") {
            failures.push(format!("{name}: not an error: {text}"));
        }
        let retired = retired_terms_in(text);
        if !retired.is_empty() {
            failures.push(format!("{name}: retired terms {retired:?}"));
        }
    }
    if unknown.trim() != cancelled.trim() {
        failures.push(format!(
            "an unknown and a cancelled invite are refused differently:\n{unknown}\nvs\n{cancelled}"
        ));
    }
    if trust_file(&probe).contains(&replier.session) {
        failures.push(format!("the replier was trusted: {}", trust_file(&probe)));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// With the mesh off a well-formed reply code is refused, naming the way on.
#[test]
fn accept_with_the_mesh_off_is_refused() {
    let replier = Replier::new();
    let probe = accept_probe("accept-off", false);
    let mut session = start(&probe, false);
    let out = run(
        &mut session,
        &format!(".mesh invite accept {}", replier.reply(b"sometoken0")),
    );
    exit_clean(&mut session);
    eprintln!("--- accept\n{out}");
    assert!(out.starts_with("Error:"), "{out}");
    assert!(
        out.contains(".mesh on"),
        "the refusal names the way on: {out}"
    );
    assert!(retired_terms_in(&out).is_empty(), "{out}");
}

/// A heard session's reply for an open invite trusts that one session and spends one
/// use of the invite.
#[test]
fn accept_from_a_heard_session_trusts_it_and_spends_one_use() {
    let replier = Replier::new();
    let probe = accept_probe("accept-heard", true);
    plant_heard(&probe, &[&replier]);
    let mut session = start(&probe, true);

    let create = run(&mut session, ".mesh invite --uses 2 --label acc");
    let token = invite_token(&code_in(&create));
    let out = run(
        &mut session,
        &format!(".mesh invite accept {}", replier.reply(&token)),
    );
    let list = run(&mut session, ".mesh invite list");
    exit_clean(&mut session);

    eprintln!(
        "--- accept\n{out}\n--- list\n{list}\n--- trust\n{}",
        trust_file(&probe)
    );
    let mut failures = Vec::new();
    if out.contains("Error:") {
        failures.push(format!("accepting a heard reply failed: {out}"));
    }
    if !trust_file(&probe).contains(&replier.session) {
        failures.push(format!(
            "the replier was not trusted: {}",
            trust_file(&probe)
        ));
    }
    if uses_left(&list, "acc").as_deref() != Some("1") {
        failures.push(format!("the accept did not spend exactly one use:\n{list}"));
    }
    let retired = retired_terms_in(&out);
    if !retired.is_empty() {
        failures.push(format!("retired terms {retired:?}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
