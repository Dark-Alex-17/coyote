//! `.mesh connect <code> [--user|--session]` through the real `coyote` binary in a pty:
//!
//! - `.mesh connect` is listed by `.mesh help`, and `.mesh connect --help` shows the
//!   usage `.mesh connect <code> [--user|--session]` and does not name `.mesh invite accept`.
//! - A code that does not decode as an invite code (cut off, typo, a reply code) is
//!   refused: nothing is trusted and no reply code is printed.
//! - A code naming this session is refused, before any scope question.
//! - A code naming a session you blocked is refused before any lookup or scope
//!   question, under either scope.
//! - An inviter whose user you blocked gets the trust path's refusal; nothing is
//!   trusted, no reply code.
//! - `--session` trusts the one inviting session, `--user` every session of its user;
//!   either then prints `Your reply code: mesh-...` (a reply code carrying this
//!   session's address) and a line naming `.mesh invite accept <reply-code>` and saying
//!   it is waiting for them to accept. There is no card fetch after the trust, so the
//!   prompt comes back at once on a silent relay.
//! - With no flag at a terminal the scope is asked with a menu; Esc changes nothing.
//! - An inviter not seen yet is looked for first; a silent one is refused before the
//!   scope is asked.
//! - Both flags at once, or an unknown flag, are refused.
//! - With the mesh off the command is refused and prints no reply code.
//! - A menu pick with no flag trusts and prints the reply code; connecting twice with
//!   the same code is harmless (no error, no duplicate trust rows).
//! - Connect records an owner-only waiting row (no reply code, no token) and prints a
//!   line saying how to see a lost reply code again.
//! - The inviter is then tagged "waiting for them to accept your reply code" in the
//!   people list, its session detail and `.mesh doctor <who>`; doctor only reads.
//! - Connecting again with the same code reprints the same reply code and keeps one
//!   row.
//! - Revoking or blocking the inviting session, or blocking its user, clears the tag
//!   and the row.
//! - A trusted inviter not seen on a later start is still listed with the tag.
//!
//! The invite codes are built here from the invite code layout in `src/mesh/invite.rs`
//! (version, 16-byte session address, 10-byte token, base32 in groups of four, two
//! GF(32) check symbols). The inviting session is seen by planting a peer-table row
//! before a cold start, and the node joins through a loopback listener this test owns,
//! held silent. Every wait is bounded.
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
use std::time::{Duration, Instant, SystemTime};

use expectrl::{Eof, Expect};
use sha2::{Digest, Sha256};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    Probe, Target, spawn_repl, strip_escapes, wait_for, wait_for_match, wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const JOINED_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\)";
/// The name hash every coyote session address is derived under.
const NAME_HASH: &str = "ea4f596696414cef9e38";
const MENU_READY: &str = r"type to filter";
const REPLY_LINE: &str = "Your reply code: mesh-";

// --- the code layout ---------------------------------------------------------------

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PAYLOAD_LEN: usize = 1 + 16 + 10;
const DATA_SYMBOLS: usize = (PAYLOAD_LEN * 8).div_ceil(5);
const REPLY_OFFSET: [u8; 2] = [1, 0b1_0010];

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

fn encode(reply: bool, address: &[u8], token: &[u8; 10]) -> String {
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

fn invite_code(address_hex: &str) -> String {
    encode(false, &hex_bytes(address_hex), b"probetoken")
}

/// The session address a printed reply code carries, when it checks out as a reply code.
fn reply_address(code: &str) -> Option<String> {
    let values: Vec<u8> = code["mesh-".len()..]
        .chars()
        .filter(|&c| c != '-')
        .map(|c| {
            ALPHABET
                .iter()
                .position(|&s| char::from(s) == c)
                .map(|v| v as u8)
        })
        .collect::<Option<_>>()?;
    if values.len() != DATA_SYMBOLS + 2 {
        return None;
    }
    let (data, sent) = values.split_at(DATA_SYMBOLS);
    if checksum(true, data) != [sent[0], sent[1]] {
        return None;
    }
    let mut payload = [0u8; PAYLOAD_LEN];
    for i in 0..PAYLOAD_LEN * 8 {
        let bit = (data[i / 5] >> (4 - i % 5)) & 1;
        payload[i / 8] |= bit << (7 - i % 8);
    }
    (payload[0] == 1).then(|| hex(&payload[1..17]))
}

// --- fixtures ------------------------------------------------------------------------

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

fn session_of(user: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(hex_bytes(NAME_HASH));
    hasher.update(hex_bytes(user));
    hex(&hasher.finalize()[..16])
}

/// A user ID and the session address derived from it, as a peer would announce them.
struct Inviter {
    user: String,
    session: String,
}

impl Inviter {
    fn new() -> Self {
        let user = uuid::Uuid::new_v4().simple().to_string();
        let session = session_of(&user);
        Self { user, session }
    }

    fn code(&self) -> String {
        invite_code(&self.session)
    }
}

fn identity_log(probe: &Probe) -> PathBuf {
    probe.config_dir.join("mesh-own-identity.log")
}

fn new_probe(label: &str, mesh_on: bool) -> Probe {
    let probe = Probe::fresh("coyote-mesh-connect", label);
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

/// Plants a peer-table row for each inviter, heard just now, before the session starts.
fn plant_heard(probe: &Probe, inviters: &[&Inviter]) {
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rows: Vec<String> = inviters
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

fn start_off(probe: &Probe) -> Target {
    let mut session = spawn_repl(command(probe));
    wait_for(&mut session, SESSION_PROMPT);
    session
}

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    let _ = session.get_process().wait();
}

/// Every way a `.mesh connect` ends: a refusal, the usage, or the reply code and the
/// line after it.
const OUTCOME: &str =
    r"(Error: [^\r\n]*|Usage: [^\r\n]*|Your reply code: [^\r\n]*\r\n[^\r\n]*\r\n)";

/// Runs `line`, waits for `expected`, and returns the text through the next prompt,
/// escapes stripped (the prompt is redrawn while the line is typed, so it cannot mark
/// the start of the output).
fn run_until(session: &mut Target, line: &str, expected: &str) -> String {
    session.send(format!("{line}\r")).unwrap();
    let (before, matched) = wait_for_match(session, expected);
    let (rest, _) = wait_for_match(session, SESSION_PROMPT);
    strip_escapes(&[before, matched, rest].concat())
}

/// `run_until` the end of a `.mesh connect`.
fn run(session: &mut Target, line: &str) -> String {
    run_until(session, line, OUTCOME)
}

fn trust_file(probe: &Probe) -> String {
    fs::read_to_string(probe.config_dir.join("mesh").join("trust.yaml")).unwrap_or_default()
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

fn assert_refused_quietly(out: &str, probe: &Probe, inviter: Option<&Inviter>) {
    assert!(
        !out.contains(REPLY_LINE),
        "a refusal printed a reply code: {out}"
    );
    assert!(
        !out.to_lowercase().contains("waiting for them"),
        "a refusal said it is waiting: {out}"
    );
    if let Some(p) = inviter {
        let trust = trust_file(probe);
        assert!(
            all_sessions_grant(&trust, &p.user) != Some(true) && !granted(&trust, &p.session),
            "a refusal trusted the inviter: {trust}"
        );
    }
}

/// The `all_destinations` flag of `user`'s row under `identities:`, if it has one.
fn all_sessions_grant(trust: &str, user: &str) -> Option<bool> {
    let section = trust.split("\nidentities:").nth(1)?;
    let section = section.split("\ndestinations:").next()?;
    let row = section.split(&format!("  {user}:")).nth(1)?;
    let line = row.lines().find(|l| l.contains("all_destinations:"))?;
    Some(line.trim().ends_with("true"))
}

/// Whether `session` has a row under `destinations:` (a trusted session).
fn granted(trust: &str, session: &str) -> bool {
    trust
        .split("\ndestinations:")
        .nth(1)
        .and_then(|rest| rest.split("\ndenied_destinations:").next())
        .is_some_and(|section| section.contains(session))
}

// --- tests ---------------------------------------------------------------------------

/// The verb is listed and its help shows the usage without naming the undispatched
/// accept verb.
#[test]
fn connect_is_listed_and_its_help_shows_the_usage() {
    let probe = new_probe("help", true);
    let mut session = start(&probe);

    let help = run_until(
        &mut session,
        ".mesh help",
        "Use an invite code someone sent you",
    );
    assert!(help.contains(".mesh connect"), "{help}");

    let out = run(&mut session, ".mesh connect --help");
    assert!(
        out.contains(".mesh connect <code> [--user|--session]"),
        "{out}"
    );
    assert!(out.contains("reply code"), "{out}");
    assert!(!out.contains("invite accept"), "{out}");
    assert!(!out.to_lowercase().contains("knock"), "{out}");

    exit_clean(&mut session);
}

/// Codes that do not decode as an invite code are refused with the code's own error,
/// with nothing trusted and no reply code; a missing code is refused too.
#[test]
fn malformed_codes_are_refused_without_a_reply_code() {
    let probe = new_probe("malformed", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);

    let out = run(&mut session, ".mesh connect");
    assert_refused_quietly(&out, &probe, None);
    assert!(
        out.contains(".mesh connect"),
        "a bare connect names its usage: {out}"
    );

    let good = inviter.code();
    let cut = &good[..good.len() - 6];
    let out = run(&mut session, &format!(".mesh connect {cut} --session"));
    assert!(out.contains("This code is cut off."), "{out}");
    assert_refused_quietly(&out, &probe, Some(&inviter));

    // One symbol changed in the data: a typo.
    let mut typo: Vec<char> = good.chars().collect();
    let at = "mesh-".len() + 6;
    typo[at] = if typo[at] == 'Z' { 'Y' } else { 'Z' };
    let typo: String = typo.into_iter().collect();
    let out = run(&mut session, &format!(".mesh connect {typo} --session"));
    assert!(out.contains("This code has a typo."), "{out}");
    assert_refused_quietly(&out, &probe, Some(&inviter));

    let reply = encode(true, &hex_bytes(&inviter.session), b"probetoken");
    let out = run(&mut session, &format!(".mesh connect {reply} --session"));
    assert!(
        out.contains("This is a reply code, not an invite code."),
        "{out}"
    );
    assert_refused_quietly(&out, &probe, Some(&inviter));

    let out = run(&mut session, ".mesh connect mesh-!!!! --session");
    assert!(out.contains("This code cannot contain"), "{out}");
    assert_refused_quietly(&out, &probe, Some(&inviter));

    assert!(
        !trust_file(&probe).contains(&inviter.session),
        "{}",
        trust_file(&probe)
    );
    exit_clean(&mut session);
}

// --- the pending reply code ----------------------------------------------------------

const LOST_CODE: &str =
    "Lost the reply code? Run `.mesh connect` with the same invite code again to see it.";
const WAITING_TAG: &str = "waiting for them to accept your reply code";
const DOCTOR_CLEARS: &str = "it clears once you message or check on them";
const DOCTOR_FIX: &str = "Send them the reply code again";

/// Runs a command that prints a report and returns the escape-stripped text from the
/// end of the typed line through the next prompt.
fn report(session: &mut Target, line: &str) -> String {
    session.send(format!("{line}\r")).unwrap();
    let (_, typed) = wait_for_match(session, r"\r\n");
    let (rest, _) = wait_for_match(session, SESSION_PROMPT);
    strip_escapes(&[typed, rest].concat())
}

fn connects_file(probe: &Probe) -> PathBuf {
    probe.dirs().cache.join("mesh").join("connects.jsonl")
}

/// The table records of `text` that name `session` by its short id: each record is
/// the row's first line plus its wrapped continuation lines, up to the next rule.
fn rows_naming(text: &str, session: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    // A rule is drawn in box characters alone (no space, no letter or digit); the
    // pty text helpers may not decode those as UTF-8, so the rule is told by shape.
    let rule = |l: &str| {
        let t = l.trim();
        !t.is_empty() && !t.contains(' ') && !t.chars().any(|c| c.is_ascii_alphanumeric())
    };
    let mut records = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.contains(&session[..8]) {
            let record: Vec<&str> = lines[i..]
                .iter()
                .take_while(|l| !rule(l))
                .copied()
                .collect();
            records.push(record.join("\n"));
        }
    }
    records
}

fn reply_code_of(out: &str) -> String {
    let line = out
        .lines()
        .find(|l| l.contains(REPLY_LINE))
        .unwrap_or_else(|| panic!("no reply code line: {out}"));
    line[line.find("mesh-").unwrap()..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// Connect prints the recovery line for a lost reply code, records an owner-only row
/// that holds no code, and the inviter then carries the waiting tag in the people list,
/// its session detail and `.mesh doctor <who>`, which also names the fix. Another
/// trusted session that was never connected to carries no tag.
#[test]
fn connect_tags_the_inviter_as_waiting_everywhere_it_is_shown() {
    let probe = new_probe("pending-tag", true);
    let inviter = Inviter::new();
    let other = Inviter::new();
    plant_heard(&probe, &[&inviter, &other]);
    let mut session = start(&probe);

    report(
        &mut session,
        &format!(".mesh access trust session {} --yes", other.session),
    );
    let before = report(&mut session, ".mesh people list");
    assert!(
        !before.contains(WAITING_TAG),
        "tag before any connect: {before}"
    );

    let out = run(
        &mut session,
        &format!(".mesh connect {} --session", inviter.code()),
    );
    let code = reply_code_of(&out);
    assert!(out.contains(LOST_CODE), "no lost-code line: {out}");

    let path = connects_file(&probe);
    let stored = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no connects.jsonl at {}: {e}", path.display()));
    assert!(stored.contains(&inviter.session), "{stored}");
    assert!(
        !stored.contains(&code),
        "the row holds the reply code: {stored}"
    );
    assert!(
        !stored.contains("probetoken"),
        "the row holds the token: {stored}"
    );
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "connects.jsonl is {mode:o}");

    let list = report(&mut session, ".mesh people list");
    let rows = rows_naming(&list, &inviter.session);
    assert!(
        rows.iter().any(|r| r.contains(WAITING_TAG)),
        "the inviter's list row has no tag: {list}"
    );
    assert!(
        rows_naming(&list, &other.session)
            .iter()
            .all(|r| !r.contains(WAITING_TAG)),
        "a session never connected to is tagged: {list}"
    );
    assert_eq!(list.matches(WAITING_TAG).count(), 1, "{list}");

    let detail = report(
        &mut session,
        &format!(".mesh people info {}", &inviter.session[..8]),
    );
    assert!(detail.contains(WAITING_TAG), "session detail: {detail}");
    let other_detail = report(
        &mut session,
        &format!(".mesh people info {}", &other.session[..8]),
    );
    assert!(!other_detail.contains(WAITING_TAG), "{other_detail}");

    let doctor = report(
        &mut session,
        &format!(".mesh doctor {}", &inviter.session[..8]),
    );
    assert!(doctor.contains(WAITING_TAG), "doctor <who>: {doctor}");
    assert!(doctor.contains(DOCTOR_CLEARS), "doctor <who>: {doctor}");
    assert!(doctor.contains(DOCTOR_FIX), "doctor <who>: {doctor}");
    let other_doctor = report(
        &mut session,
        &format!(".mesh doctor {}", &other.session[..8]),
    );
    assert!(!other_doctor.contains("reply code"), "{other_doctor}");

    // Doctor only reads: the row is still there and still tagged.
    let again = report(&mut session, ".mesh people list");
    assert!(
        again.contains(WAITING_TAG),
        "doctor cleared the tag: {again}"
    );
    exit_clean(&mut session);
}

/// A second connect with the same code prints the same reply code and replaces the row.
#[test]
fn reconnecting_reprints_the_same_reply_code_and_keeps_one_row() {
    let probe = new_probe("pending-again", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);
    let line = format!(".mesh connect {} --session", inviter.code());
    let first = reply_code_of(&run(&mut session, &line));
    let second_out = run(&mut session, &line);
    assert_eq!(reply_code_of(&second_out), first, "{second_out}");
    assert!(second_out.contains(LOST_CODE), "{second_out}");
    let stored = fs::read_to_string(connects_file(&probe)).unwrap();
    assert_eq!(
        stored.matches(&inviter.session).count(),
        1,
        "the reconnect added a row: {stored}"
    );
    let list = report(&mut session, ".mesh people list");
    assert_eq!(list.matches(WAITING_TAG).count(), 1, "{list}");
    exit_clean(&mut session);
}

fn assert_cleared(session: &mut Target, probe: &Probe, inviter: &Inviter, how: &str) {
    let list = report(session, ".mesh people list");
    assert!(!list.contains(WAITING_TAG), "{how} left the tag: {list}");
    let doctor = report(session, &format!(".mesh doctor {}", &inviter.session[..8]));
    assert!(
        !doctor.contains(WAITING_TAG),
        "{how}: doctor <who>: {doctor}"
    );
    let stored = fs::read_to_string(connects_file(probe)).unwrap_or_default();
    assert!(
        !stored.contains(&inviter.session),
        "{how} left the row: {stored}"
    );
}

/// Revoking (untrusting) the inviting session clears the waiting tag and the row.
#[test]
fn revoking_the_inviter_clears_the_tag() {
    let probe = new_probe("pending-revoke", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);
    run(
        &mut session,
        &format!(".mesh connect {} --session", inviter.code()),
    );
    assert!(report(&mut session, ".mesh people list").contains(WAITING_TAG));
    let out = report(
        &mut session,
        &format!(".mesh access revoke session {} --yes", inviter.session),
    );
    assert!(!out.contains("Error"), "{out}");
    assert_cleared(&mut session, &probe, &inviter, "revoke session");
    exit_clean(&mut session);
}

/// Blocking the inviting session, or the inviter's user, clears the waiting tag.
#[test]
fn blocking_the_inviter_clears_the_tag() {
    for (label, scope, target) in [
        ("pending-block-s", "--session", "session"),
        ("pending-block-u", "--user", "user"),
    ] {
        let probe = new_probe(label, true);
        let inviter = Inviter::new();
        plant_heard(&probe, &[&inviter]);
        let mut session = start(&probe);
        run(
            &mut session,
            &format!(".mesh connect {} {scope}", inviter.code()),
        );
        assert!(report(&mut session, ".mesh people list").contains(WAITING_TAG));
        let user_detail = report(
            &mut session,
            &format!(".mesh people info {}", &inviter.user[..8]),
        );
        assert!(
            user_detail.contains(WAITING_TAG),
            "{scope}: user detail: {user_detail}"
        );
        run_until(
            &mut session,
            &format!(".mesh access block {target} {} --yes", inviter.session),
            r"Blocked [^\r\n]*lifts it\.",
        );
        assert_cleared(&mut session, &probe, &inviter, &format!("block {target}"));
        exit_clean(&mut session);
    }
}

/// A trusted inviter not heard (the peer table gone on a later start) still shows in
/// the people list with the tag, and the row survives a restart.
#[test]
fn an_unheard_trusted_inviter_is_listed_with_the_tag() {
    let probe = new_probe("pending-unheard", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);
    run(
        &mut session,
        &format!(".mesh connect {} --session", inviter.code()),
    );
    exit_clean(&mut session);

    let peers = probe.dirs().cache.join("mesh").join("peers.json");
    let _ = fs::remove_file(&peers);
    let mut session = start(&probe);
    let list = report(&mut session, ".mesh people list");
    let rows = rows_naming(&list, &inviter.session);
    assert!(
        !rows.is_empty(),
        "the trusted inviter is not listed: {list}"
    );
    assert!(
        rows.iter().any(|r| r.contains(WAITING_TAG)),
        "the unheard inviter's row has no tag: {list}"
    );
    exit_clean(&mut session);
}

/// A code naming this session is refused, with a flag or without one (the refusal
/// comes before any scope question).
#[test]
fn a_code_naming_this_session_is_refused() {
    let probe = new_probe("own", true);
    let mut session = start(&probe);
    let own = own_session(&probe);
    let code = invite_code(&own);

    for line in [
        format!(".mesh connect {code} --session"),
        format!(".mesh connect {code} --user"),
        format!(".mesh connect {code}"),
    ] {
        let out = run(&mut session, &line);
        assert!(
            !out.contains("type to filter"),
            "asked the scope first: {out}"
        );
        assert!(
            out.contains("This is your own invite code: the person you are inviting runs `.mesh connect` with it."),
            "{line}: {out}"
        );
        assert_refused_quietly(&out, &probe, None);
    }
    assert!(!trust_file(&probe).contains(&own), "{}", trust_file(&probe));
    exit_clean(&mut session);
}

/// Both scope flags at once, or a flag the verb does not take, are refused.
#[test]
fn conflicting_or_unknown_flags_are_refused() {
    let probe = new_probe("flags", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);
    let code = inviter.code();

    for flags in ["--user --session", "--everyone"] {
        let out = run(&mut session, &format!(".mesh connect {code} {flags}"));
        assert_refused_quietly(&out, &probe, Some(&inviter));
    }
    assert!(
        !trust_file(&probe).contains(&inviter.session),
        "{}",
        trust_file(&probe)
    );
    exit_clean(&mut session);
}

/// `--session` trusts the one session, prints the reply code and the waiting line, and
/// returns at once (no card fetch on a silent relay). `--user` trusts the user.
#[test]
fn a_heard_inviter_is_trusted_by_scope_and_a_reply_code_is_printed() {
    let probe = new_probe("happy", true);
    let (one, all) = (Inviter::new(), Inviter::new());
    plant_heard(&probe, &[&one, &all]);
    let mut session = start(&probe);
    let own = own_session(&probe);

    let started = Instant::now();
    let out = run(
        &mut session,
        &format!(".mesh connect {} --session", one.code()),
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "connect waited {:?}: {out}",
        started.elapsed()
    );
    let line = out
        .lines()
        .find(|l| l.contains(REPLY_LINE))
        .unwrap_or_else(|| panic!("no reply code line: {out}"));
    let code = line[line.find("mesh-").unwrap()..]
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(
        reply_address(code).as_deref(),
        Some(own.as_str()),
        "the reply code must be a reply code carrying this session: {code}"
    );
    assert!(
        out.to_lowercase().contains("waiting for them to accept"),
        "{out}"
    );
    assert!(
        out.contains("for them to enter with `.mesh invite accept <reply-code>`."),
        "{out}"
    );
    let trust = trust_file(&probe);
    assert!(trust.contains(&one.session), "{trust}");
    assert_eq!(
        all_sessions_grant(&trust, &one.user),
        Some(false),
        "--session trusts the one session, not every session of the user: {trust}"
    );

    let out = run(
        &mut session,
        &format!(".mesh connect {} --user", all.code()),
    );
    assert!(out.contains(REPLY_LINE), "{out}");
    assert!(
        out.to_lowercase().contains("waiting for them to accept"),
        "{out}"
    );
    let trust = trust_file(&probe);
    assert_eq!(
        all_sessions_grant(&trust, &all.user),
        Some(true),
        "--user trusts every session of the user: {trust}"
    );

    exit_clean(&mut session);
}

/// With no flag at a terminal the scope is asked; Esc changes nothing.
#[test]
fn no_flag_asks_the_scope_and_esc_changes_nothing() {
    let probe = new_probe("ask", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);

    session
        .send(format!(".mesh connect {}\r", inviter.code()))
        .unwrap();
    let menu = wait_for_text(&mut session, MENU_READY);
    assert!(!menu.contains(REPLY_LINE), "{menu}");
    session.send("\x1b").unwrap();
    let out = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert_refused_quietly(&out, &probe, Some(&inviter));
    assert!(
        !trust_file(&probe).contains(&inviter.session),
        "{}",
        trust_file(&probe)
    );
    exit_clean(&mut session);
}

/// A Blocked inviter (its user blocked) gets the trust path's own refusal, word for
/// word, under either scope; nothing changes and no reply code is printed.
#[test]
fn a_blocked_inviter_is_refused() {
    let probe = new_probe("blocked", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);

    run_until(
        &mut session,
        &format!(".mesh access block user {} --yes", inviter.session),
        r"Blocked [^\r\n]*lifts it\.",
    );
    let before = trust_file(&probe);
    let trust_path = run(
        &mut session,
        &format!(".mesh access trust session {} --yes", inviter.session),
    );
    let refusal = trust_path
        .lines()
        .find(|l| l.starts_with("Error: "))
        .unwrap_or_else(|| panic!("the trust path did not refuse: {trust_path}"))
        .to_string();

    for scope in ["--session", "--user"] {
        let out = run(
            &mut session,
            &format!(".mesh connect {} {scope}", inviter.code()),
        );
        assert_refused_quietly(&out, &probe, Some(&inviter));
        assert!(out.contains(&refusal), "{scope}: want {refusal:?}: {out}");
    }
    assert_eq!(
        trust_file(&probe),
        before,
        "a refusal changed the trust list"
    );
    exit_clean(&mut session);
}

/// A code naming a session you blocked is refused under either scope, before the scope
/// is asked; nothing changes and no reply code is printed.
#[test]
fn a_session_you_blocked_is_refused_before_the_scope_question() {
    let probe = new_probe("session-blocked", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);

    let blocked = run_until(
        &mut session,
        &format!(".mesh access block session {} --yes", inviter.session),
        r"Blocked [^\r\n]*lifts it\.",
    );
    let who = blocked
        .split("Blocked ")
        .nth(1)
        .and_then(|rest| rest.split(": it is refused").next())
        .unwrap_or_else(|| panic!("no block line: {blocked}"))
        .to_string();
    let refusal = format!(
        "Error: You blocked this session ({who}). Unblock it with `.mesh access unblock session {}` first if you want to connect.",
        &inviter.session[..8]
    );
    let before = trust_file(&probe);

    for scope in ["--session", "--user", ""] {
        let out = run_until(
            &mut session,
            &format!(".mesh connect {} {scope}", inviter.code()),
            &format!("({MENU_READY}|{OUTCOME})"),
        );
        assert!(!out.contains(MENU_READY), "{scope}: asked the scope: {out}");
        assert!(out.contains(&refusal), "{scope}: want {refusal:?}: {out}");
        assert_refused_quietly(&out, &probe, Some(&inviter));
    }
    assert_eq!(
        trust_file(&probe),
        before,
        "a refusal changed the trust list"
    );
    exit_clean(&mut session);
}

/// An inviter never heard is looked for first; when it does not answer, the command is
/// refused before any scope question, nothing is trusted and no reply code is printed.
#[test]
fn an_unheard_inviter_is_looked_for_first_and_refused_when_silent() {
    let probe = new_probe("unheard", true);
    let inviter = Inviter::new();
    let mut session = start(&probe);
    let looking = format!("Looking for {}", &inviter.session[..8]);
    let silent = format!("Session {} did not answer", &inviter.session[..8]);
    for line in [
        format!(".mesh connect {} --session", inviter.code()),
        format!(".mesh connect {}", inviter.code()),
    ] {
        session.send(format!("{line}\r")).unwrap();
        let (before, matched) = wait_for_match(&mut session, &format!("({MENU_READY}|{OUTCOME})"));
        let out = strip_escapes(&[before, matched].concat());
        if out.contains(MENU_READY) {
            session.send("\x1b").unwrap();
            wait_for(&mut session, SESSION_PROMPT);
            exit_clean(&mut session);
            panic!("the scope was asked before the inviter was refused: {out}");
        }
        wait_for(&mut session, SESSION_PROMPT);
        let looked = out
            .find(&looking)
            .unwrap_or_else(|| panic!("{line}: never looked for the inviter: {out}"));
        let refused = out
            .find(&format!("Error: {silent}"))
            .unwrap_or_else(|| panic!("{line}: not refused as silent: {out}"));
        assert!(looked < refused, "{line}: {out}");
        assert_refused_quietly(&out, &probe, Some(&inviter));
    }
    assert!(
        !trust_file(&probe).contains(&inviter.session),
        "{}",
        trust_file(&probe)
    );
    exit_clean(&mut session);
}

/// With the mesh off, connect is refused and prints no reply code.
#[test]
fn with_the_mesh_off_connect_is_refused() {
    let probe = new_probe("off", false);
    let inviter = Inviter::new();
    let mut session = start_off(&probe);
    let out = run(
        &mut session,
        &format!(".mesh connect {} --session", inviter.code()),
    );
    assert_refused_quietly(&out, &probe, Some(&inviter));
    assert!(
        out.contains(".mesh on"),
        "the refusal names the way on: {out}"
    );
    exit_clean(&mut session);
}

/// A session you blocked that was never heard is refused without a lookup and without
/// a scope question, under either scope or none: the block check needs no answer from
/// the inviter, so nothing waits on the relay.
#[test]
fn an_unheard_session_you_blocked_is_refused_without_a_lookup() {
    let probe = new_probe("probe-unheard-blocked", true);
    let inviter = Inviter::new();
    let mut session = start(&probe);
    run_until(
        &mut session,
        &format!(".mesh access block session {} --yes", inviter.session),
        r"Blocked [^\r\n]*lifts it\.",
    );
    let before = trust_file(&probe);
    let looking = format!("Looking for {}", &inviter.session[..8]);

    for scope in ["--session", "--user", ""] {
        let started = Instant::now();
        let out = run_until(
            &mut session,
            &format!(".mesh connect {} {scope}", inviter.code()),
            &format!("({MENU_READY}|{OUTCOME})"),
        );
        assert!(!out.contains(MENU_READY), "{scope}: asked the scope: {out}");
        assert!(
            !out.contains(&looking),
            "{scope}: looked up a blocked session: {out}"
        );
        assert!(out.contains("You blocked this session"), "{scope}: {out}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{scope}: the refusal waited {:?}: {out}",
            started.elapsed()
        );
        assert_refused_quietly(&out, &probe, Some(&inviter));
    }
    assert_eq!(
        trust_file(&probe),
        before,
        "a refusal changed the trust list"
    );
    exit_clean(&mut session);
}

/// With no flag, a heard inviter gets the scope menu (no lookup line), and picking an
/// option trusts by that scope, then prints the reply code and the waiting line.
#[test]
fn no_flag_menu_pick_trusts_and_prints_the_reply_code() {
    let probe = new_probe("probe-pick", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);
    let own = own_session(&probe);

    session
        .send(format!(".mesh connect {}\r", inviter.code()))
        .unwrap();
    let menu = wait_for_text(&mut session, MENU_READY);
    assert!(
        !menu.contains(&format!("Looking for {}", &inviter.session[..8])),
        "a heard inviter was looked up again: {menu}"
    );
    assert!(!menu.contains(REPLY_LINE), "{menu}");
    session.send("\r").unwrap();
    let (before, matched) = wait_for_match(&mut session, OUTCOME);
    let (rest, _) = wait_for_match(&mut session, SESSION_PROMPT);
    let out = strip_escapes(&[before, matched, rest].concat());

    let line = out
        .lines()
        .find(|l| l.contains(REPLY_LINE))
        .unwrap_or_else(|| panic!("no reply code after the pick: {menu}\n---\n{out}"));
    let code = line[line.find("mesh-").unwrap()..]
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(reply_address(code).as_deref(), Some(own.as_str()), "{code}");
    assert!(
        out.to_lowercase().contains("waiting for them to accept"),
        "{out}"
    );
    let trust = trust_file(&probe);
    assert!(
        granted(&trust, &inviter.session)
            || all_sessions_grant(&trust, &inviter.user) == Some(true),
        "the pick trusted nothing: {trust}"
    );
    exit_clean(&mut session);
}

/// Entering the same code twice is not an error: the second run prints a reply code
/// again and the trust list keeps one row for the session.
#[test]
fn connecting_twice_is_harmless() {
    let probe = new_probe("probe-twice", true);
    let inviter = Inviter::new();
    plant_heard(&probe, &[&inviter]);
    let mut session = start(&probe);

    let line = format!(".mesh connect {} --session", inviter.code());
    let first = run(&mut session, &line);
    assert!(first.contains(REPLY_LINE), "{first}");
    let after_first = trust_file(&probe);
    let second = run(&mut session, &line);
    assert!(second.contains(REPLY_LINE), "{second}");
    assert!(!second.contains("Error: "), "{second}");
    let trust = trust_file(&probe);
    assert_eq!(
        trust.matches(&inviter.session).count(),
        after_first.matches(&inviter.session).count(),
        "the second connect added rows: {trust}"
    );
    exit_clean(&mut session);
}
