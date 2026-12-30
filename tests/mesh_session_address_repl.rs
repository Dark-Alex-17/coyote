//! A named session's mesh address across a restart, through the real `coyote` binary in a
//! pty:
//!
//! - A named session whose mesh comes on writes its session file at once, with the
//!   session's `mesh_instance_id` in it, so after `.exit` and a restart under the same
//!   name it has the same address and the invite it made before still lists as open.
//!   The exit asks nothing and prints no "saved to" line.
//! - Under `save_session: false` no session file is written.
//! - An invite made before the restart is still redeemable after it: its code names the
//!   address the restarted session has, and a reply code for it from a seen session is
//!   accepted, trusting that session and spending one use.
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
use std::time::SystemTime;

use expectrl::{Any, Eof, Expect, Regex};
use sha2::{Digest, Sha256};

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

// Invite and reply codes, from the code layout in `src/mesh/invite.rs` (version, 16-byte
// session address, 10-byte token, base32 in groups of four, two GF(32) check symbols,
// the reply offset folded into the check), as `mesh_invite_repl.rs` builds them.

const NAME_HASH: &str = "ea4f596696414cef9e38";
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

/// The payload an invite code carries, when it checks out as an invite code.
fn invite_payload(code: &str) -> [u8; PAYLOAD_LEN] {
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
    payload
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

/// The `mesh-...` code a create printed.
fn code_in(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == '`' || c == '"' || c == '\'')
        .find(|t| t.starts_with("mesh-") && t.len() > 40)
        .unwrap_or_else(|| panic!("no code in the create output:\n{text}"))
        .to_string()
}

/// A peer session as another user's process would carry it: a user ID and the session
/// address derived from it.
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
}

/// Plants a peer-table row for `replier`, seen just now, before the session starts.
fn plant_heard(probe: &Probe, replier: &Replier) {
    use std::os::unix::fs::PermissionsExt;
    let mesh = probe.dirs().cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for dir in [probe.dirs().cache, mesh.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let row = format!(
        r#"{{"destination_hash":"{}","identity_hash":"{}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{now},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{now},"nanos_since_epoch":0}}}}"#,
        replier.session, replier.user
    );
    let path = mesh.join("peers.json");
    fs::write(&path, format!(r#"{{"version":2,"peers":[{row}]}}"#)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn trust_file(probe: &Probe) -> String {
    fs::read_to_string(probe.config_dir.join("mesh").join("trust.yaml")).unwrap_or_default()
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

/// An invite made, then `.exit` with no model turn, then a restart under the same name:
/// the code still names this session's address, and another session's reply for it is
/// accepted after the restart.
#[test]
fn an_invite_made_before_a_restart_is_redeemable_after_it() {
    let replier = Replier::new();
    let probe = probe_with("redeem", "");
    plant_heard(&probe, &replier);
    let mut session = start(&probe);
    let before = address(&mut session);
    let create = run(&mut session, ".mesh invite --uses 2 --label redeem");
    let code = code_in(&create);
    exit(&mut session);

    let payload = invite_payload(&code);
    let named = hex(&payload[1..17]);
    let token = payload[17..].to_vec();

    let mut session = start(&probe);
    let after = address(&mut session);
    let reply = encode(true, &hex_bytes(&replier.session), &token);
    let accepted = run(&mut session, &format!(".mesh invite accept {reply}"));
    let list = run(&mut session, ".mesh invite list");
    exit(&mut session);

    eprintln!("--- create\n{create}\n--- accept\n{accepted}\n--- list\n{list}");
    assert_eq!(after, before);
    assert!(
        after.to_ascii_lowercase().contains(&named),
        "the invite code names {named}, the restarted session is {after}"
    );
    assert!(!accepted.contains("Error"), "the accept failed: {accepted}");
    assert!(
        trust_file(&probe).contains(&replier.session),
        "the replier was not trusted: {}",
        trust_file(&probe)
    );
    let row = list
        .lines()
        .find(|l| l.contains("redeem"))
        .unwrap_or_else(|| panic!("the invite is gone:\n{list}"));
    assert_eq!(
        row.split('\u{2506}').nth(2).map(str::trim),
        Some("1"),
        "the accept did not spend exactly one use:\n{list}"
    );
}
