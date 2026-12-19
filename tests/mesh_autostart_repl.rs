//! Black-box coverage of the mesh autostart through the interactive REPL:
//! `mesh.enabled: true` joins the mesh when the REPL starts, before the first
//! prompt, without asking, and again when a session is entered with `.session`
//! or `.agent <name> <session>` unless `.mesh off` was typed in this run;
//! `.exit session` and `.exit agent` with a session held leave the mesh; a
//! failed `.mesh on` precondition prints that refusal and leaves the mesh off
//! with a usable prompt; `mesh.enabled: false` never
//! mentions joining; an interface that connects after the first prompt prints
//! its idle line and leaves the prompt intact. The one-shot side (`--macro`
//! never autostarts) lives in `macro_bracketing.rs`.
//!
//! Drives the real `coyote` binary through a pty like `envoy_repl.rs`, against
//! a private-relay interface pointing at a loopback listener this test owns
//! (accepted and held silent), so nothing leaves the machine and no fixed
//! port is taken. Every wait is an `expect` bounded by `EXPECT_TIMEOUT`.
//!
//! **Unix only.** expectrl has a Windows backend (ConPTY), but this harness
//! drives a raw pty: it sizes the window through ptyprocess via
//! `get_process_mut()`, answers the cursor position handshake itself, and
//! asserts on the raw VT byte stream reedline paints. ConPTY re-renders that
//! stream through its own emulator, so those assertions would not transfer.
//! The dev-dependency is declared under `[target.'cfg(unix)'.dev-dependencies]`
//! and this file is compiled out on Windows.

#![cfg(unix)]

use std::env;
use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use expectrl::process::unix::WaitStatus;
use expectrl::session::{OsProcess, OsStream};
use expectrl::{Any, Eof, Expect, Regex, Session};
use tokio::net::TcpSocket;

/// The binary is a cold debug build that opens a vault, resolves a model and,
/// here, starts a Reticulum transport before its first prompt.
const EXPECT_TIMEOUT: Duration = Duration::from_secs(60);

const TERMINAL_COLUMNS: u16 = 160;
const TERMINAL_ROWS: u16 = 50;

const CURSOR_POSITION_QUERY: &str = r"\x1b\[6n";
/// Reply to a query that no column move preceded; see
/// [`cursor_position_reply`] for the queries that follow one.
const CURSOR_POSITION_REPLY: &str = "\x1b[2;1R";

/// Prompt tails, as regexes: reedline colours the pieces separately. With a
/// session the left prompt reads `dry-model)probe)`, without one `dry-model)>`.
const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*probe(\x1b\[[0-9;]*m)*\)";
const BARE_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*>";

/// `SESSION_PROMPT` for a session entered with `.session <name>`.
fn session_prompt(name: &str) -> String {
    format!(r"dry-model\)(\x1b\[[0-9;]*m)*{name}(\x1b\[[0-9;]*m)*\)")
}

/// The left prompt inside agent `agent` with session `name` held: `dry-model)plain>a)`.
fn agent_session_prompt(agent: &str, name: &str) -> String {
    format!(r"dry-model\)(\x1b\[[0-9;]*m)*{agent}>(\x1b\[[0-9;]*m)*{name}(\x1b\[[0-9;]*m)*\)")
}

/// The left prompt inside agent `agent` with no session held: `dry-model)plain>>`.
fn agent_prompt(agent: &str) -> String {
    format!(r"dry-model\)(\x1b\[[0-9;]*m)*{agent}>(\x1b\[[0-9;]*m)*>")
}

/// The one line every join prints once the node is up.
const MESH_ON_SUMMARY: &str = "Joined the mesh as ";
/// The first line of the preview a typed `.mesh on` prints; autostart prints none.
const ON_PREVIEW: &str = "Joining the mesh for session";
/// The clause a typed `.mesh off` adds under `mesh.enabled: true`.
const STAYS_OFF: &str = "it stays off for the rest of this run";
const STAYS_OFF_PATTERN: &str = r"it stays off for the rest of this run";
/// What `.exit session` prints while the node runs.
const LEAVING: &str = "Leaving the mesh: the session it runs for is being exited.";
const LEAVING_PATTERN: &str = r"Leaving the mesh: the session it runs for is being exited\.";
const NEEDS_SESSION: &str = "Mesh needs a session";
const MESH_OFF: &str = "Mesh is off. Run `.mesh on` first.";
/// `MESH_OFF` as a regex, for waiting on it.
const MESH_OFF_PATTERN: &str = r"Mesh is off\. Run `\.mesh on` first\.";
/// What `.mesh people list` says on a node that is on but has heard nobody.
const NO_PEERS_PATTERN: &str = r"No users or sessions heard yet\.";

type Target = Session<OsProcess, OsStream>;

/// Whether `line` is the one line a join prints for your session `session`:
/// `Joined the mesh as you / <session> (<dest8>); .mesh help shows the commands
/// and what they mean.`
fn is_joined_line(line: &str, session: &str) -> bool {
    line.strip_prefix(&format!("{MESH_ON_SUMMARY}you / {session} ("))
        .and_then(|rest| rest.split_at_checked(8))
        .is_some_and(|(dest8, tail)| {
            dest8
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                && tail == "); .mesh help shows the commands and what they mean."
        })
}

/// The joined line for the session `probe`, as a pattern to wait on.
const JOINED_PROBE_PATTERN: &str = r"Joined the mesh as you / probe \([0-9a-f]{8}\); \.mesh help shows the commands and what they mean\.";

fn fresh_dir(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("coyote-mesh-autostart-{label}-{unique}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A loopback TCP listener that accepts every connection and holds it open,
/// silently, so a `private` interface has something to connect to.
struct SilentRelay {
    port: u16,
}

impl SilentRelay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        hold_connections(listener);
        Self { port }
    }
}

/// Accepts every connection on `listener` and holds it open, silently.
fn hold_connections(listener: TcpListener) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut sink = [0u8; 1024];
                while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
            });
        }
    });
}

/// A loopback port that is bound but not listening, so every connection
/// attempt is refused at once and the node keeps retrying it; `open` turns it
/// into the same silent sink as `SilentRelay`.
struct HeldPort {
    port: u16,
    socket: Option<TcpSocket>,
}

impl HeldPort {
    fn hold() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        Self {
            port,
            socket: Some(socket),
        }
    }

    /// `TcpSocket::listen` registers the listener with a reactor, so it runs
    /// on a throwaway runtime; the std listener it hands back needs none.
    fn open(&mut self) {
        let socket = self.socket.take().expect("a held port opens once");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime
            .block_on(async { socket.listen(16).unwrap().into_std() })
            .unwrap();
        listener.set_nonblocking(false).unwrap();
        hold_connections(listener);
    }
}

struct Probe {
    config_dir: PathBuf,
    home_dir: PathBuf,
    temp_root: PathBuf,
}

impl Probe {
    fn new(label: &str, mesh_enabled: bool, relay_ports: &[u16]) -> Self {
        let config_dir = fresh_dir(&format!("{label}-cfg"));
        let home_dir = fresh_dir(&format!("{label}-home"));
        let temp_root = fresh_dir(&format!("{label}-tmp"));
        let vault_pass = config_dir.join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        // The identity is written before the marker, so it is on disk once the marker is.
        let started = format!(
            r#"echo "$COYOTE_MESH_IDENTITY" > "{}"; {}"#,
            own_identity_log(&config_dir).display(),
            marker_command("MESH_STARTED", &config_dir)
        );
        let stopped = marker_command("MESH_STOPPED", &config_dir);
        let interfaces: String = relay_ports
            .iter()
            .map(|port| format!("    - {{type: private, host: 127.0.0.1, port: {port}}}\n"))
            .collect();
        fs::write(
            config_dir.join("config.yaml"),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{vault_pass}'\n\
                 function_calling_support: true\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: unused\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n\
                 save_session: false\n\
                 hooks:\n\
                 \x20 mesh.started:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{started}'\n\
                 \x20 mesh.stopped:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{stopped}'\n\
                 mesh:\n\
                 \x20 enabled: {mesh_enabled}\n\
                 \x20 announce: false\n\
                 \x20 interfaces:\n\
                 {interfaces}",
                vault_pass = vault_pass.display(),
            ),
        )
        .unwrap();
        Self {
            config_dir,
            home_dir,
            temp_root,
        }
    }

    /// A plain user agent under `<config_dir>/agents/<name>/`, loadable offline: a
    /// name and instructions, no tools, no sessions default.
    fn with_agent(self, name: &str) -> Self {
        let dir = self.config_dir.join("agents").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.yaml"),
            format!("name: {name}\ninstructions: {name}-agent-instructions\n"),
        )
        .unwrap();
        self
    }

    /// Appends main's `command_prefix` key to the config the mesh block
    /// already lives in, the way an operator would set both.
    fn with_command_prefix(self, prefix: &str) -> Self {
        let path = self.config_dir.join("config.yaml");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&format!("command_prefix: {prefix}\n"));
        fs::write(&path, text).unwrap();
        self
    }

    /// Flips the fixture's `announce: false` to `announce: true`, so the node sends its
    /// start announce into the relay and runs the heartbeat ticker.
    fn with_announce(self) -> Self {
        let path = self.config_dir.join("config.yaml");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("  announce: false\n"), "{text}");
        fs::write(
            &path,
            text.replace("  announce: false\n", "  announce: true\n"),
        )
        .unwrap();
        self
    }

    /// Puts one `local` entry at the head of the fixture's `interfaces:` list, spelled
    /// with both overrides the way an operator who wrote the whole entry would: `port`
    /// is the loopback TCP endpoint where rnsd has no abstract socket, `instance` the
    /// socket's name where it has one.
    fn with_local_interface(self, port: u16, instance: &str) -> Self {
        let path = self.config_dir.join("config.yaml");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("  interfaces:\n"), "{text}");
        let entry =
            format!("  interfaces:\n    - {{type: local, port: {port}, instance: {instance}}}\n");
        fs::write(&path, text.replacen("  interfaces:\n", &entry, 1)).unwrap();
        self
    }

    /// The rnsd config dir a probe's binary reads in place of the developer's.
    fn rnsd_config_dir(&self) -> PathBuf {
        self.temp_root.join("rnsd-config")
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_coyote"));
        // These suites drive the line-editor REPL, not the full-screen UI a
        // terminal gets by default.
        cmd.arg("--repl");
        cmd.env("COYOTE_CONFIG_DIR", &self.config_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .env("TMPDIR", &self.temp_root)
            .env("TMP", &self.temp_root)
            .env("TEMP", &self.temp_root)
            .env("XDG_CACHE_HOME", &self.temp_root)
            .env("TERM", "xterm-256color")
            .env_remove("IS_SANDBOX")
            .env_remove("NO_COLOR")
            .env_remove("COYOTE_PROVIDER")
            .env_remove("COYOTE_PLATFORM")
            .env_remove("COYOTE_ENV_FILE")
            .env("COYOTE_CACHE_DIR", self.temp_root.join("coyote"))
            // The rnsd stats reader looks in /etc/reticulum before HOME; this points a
            // debug build at a dir of the test's own, so no test reads the developer's
            // rnsd.
            .env("COYOTE_TEST_RNSD_CONFIG_DIR", self.rnsd_config_dir())
            .env_remove("COYOTE_LEFT_PROMPT")
            .env_remove("COYOTE_RIGHT_PROMPT")
            .env_remove("COYOTE_SESSIONS_DIR")
            .current_dir(&self.home_dir);
        cmd
    }

    fn marker_count(&self, marker: &str) -> usize {
        fs::read_to_string(marker_log(&self.config_dir, marker))
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == marker)
            .count()
    }

    /// This node's identity hash as the last `mesh.started` hook saw it.
    fn own_identity(&self) -> String {
        let text = fs::read_to_string(own_identity_log(&self.config_dir))
            .expect("the mesh.started hook wrote the node identity");
        let identity = text.trim().to_string();
        assert_eq!(identity.len(), 32, "{text:?}");
        identity
    }

    /// Hooks are spawned, not awaited, by the binary; bounded poll for the marker.
    fn wait_for_marker(&self, marker: &str) {
        self.wait_for_marker_count(marker, 1);
    }

    /// Bounded poll until `marker` has fired at least `count` times.
    fn wait_for_marker_count(&self, marker: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.marker_count(marker) < count {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the {marker} hook marker to reach {count} (at {})",
                self.marker_count(marker)
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Removed on drop, so a failed run does not leave fixture dirs behind.
impl Drop for Probe {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.config_dir);
        let _ = fs::remove_dir_all(&self.home_dir);
        let _ = fs::remove_dir_all(&self.temp_root);
    }
}

fn marker_log(dir: &Path, marker: &str) -> PathBuf {
    dir.join(format!("mesh-events-{marker}.log"))
}

fn own_identity_log(dir: &Path) -> PathBuf {
    dir.join("mesh-own-identity.log")
}

fn marker_command(marker: &str, dir: &Path) -> String {
    let log = marker_log(dir, marker);
    format!(r#"echo {marker} >> "{}""#, log.display())
}

fn spawn_repl(command: Command) -> Target {
    let mut session = Session::spawn(command).expect("spawn coyote in a pty");
    session
        .get_process_mut()
        .set_window_size(TERMINAL_COLUMNS, TERMINAL_ROWS)
        .expect("set pty window size");
    session.set_expect_timeout(Some(EXPECT_TIMEOUT));
    session
}

/// Waits for the regex `pattern`, answering every cursor position query that
/// arrives first, and returns the bytes that came before the match.
fn wait_for(session: &mut Target, pattern: &str) -> Vec<u8> {
    wait_for_match(session, pattern).0
}

/// Like `wait_for`, but returns the escape-stripped text of the row the match
/// landed on, through the end of the match.
fn wait_for_row(session: &mut Target, pattern: &str) -> String {
    let (before, matched) = wait_for_match(session, pattern);
    row_of(&before, &matched)
}

/// Waits for the regex `pattern`, answering every cursor position query that
/// arrives first, and returns the bytes before the first match and the bytes
/// from that match through the last one the read held. expectrl consumes the
/// stream through the right-most match of the needle that fired, so when one
/// read holds the needle twice (a table whose rows repeat a note, a prompt
/// repainted twice) the bytes between the matches are gone from the stream
/// after this call; keeping them in the matched half is what lets a caller
/// rebuild the whole transcript. Which rows land in one read depends on the
/// platform's pty, so a transcript built from the first match alone is whole
/// on one machine and missing rows on another.
fn wait_for_match(session: &mut Target, pattern: &str) -> (Vec<u8>, Vec<u8>) {
    let mut before = Vec::new();
    loop {
        let captures = session
            .expect(Any([Regex(pattern), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| {
                // What came instead, so a timeout says what the REPL printed: at most
                // 3 s of further reads, the last 2000 characters of them.
                session.set_expect_timeout(Some(Duration::from_secs(1)));
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut pending = String::new();
                while Instant::now() < deadline {
                    match session.expect(Regex(r"(?s).+")) {
                        Ok(rest) => pending.push_str(&strip_escapes(rest.as_bytes())),
                        Err(_) => break,
                    }
                }
                let skip = pending.chars().count().saturating_sub(2000);
                let pending: String = pending.chars().skip(skip).collect();
                panic!(
                    "waiting for {pattern:?}: {err}; read before it: {:?}; pending: {pending:?}",
                    strip_escapes(&before)
                )
            });
        let involved = captures.as_bytes();
        let split = captures.before().len();
        let query = b"\x1b[6n";
        // One reply per query the read held, wherever it sits, each judged by the bytes
        // that led up to it: a query left unanswered would cost the REPL its query
        // timeout and leave every later reply one behind.
        let mut from = 0;
        while let Some(at) = involved[from..]
            .windows(query.len())
            .position(|window| window == query)
        {
            let at = from + at;
            session
                .send(cursor_position_reply(&involved[..at]))
                .expect("reply to the cursor position query");
            from = at + query.len();
        }
        if captures.get(0).unwrap_or_default() == query {
            // The queries themselves are escape sequences the text helpers strip, so
            // the whole read goes into `before`.
            before.extend_from_slice(involved);
            continue;
        }
        before.extend_from_slice(&involved[..split]);
        return (before, involved[split..].to_vec());
    }
}

/// The escape-stripped text of the row `matched` landed on: everything after
/// the last line break before it, with a trailing `\r` trimmed.
fn row_of(before: &[u8], matched: &[u8]) -> String {
    let text = strip_escapes(before) + &strip_escapes(matched);
    text.rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r')
        .to_string()
}

/// The reply to a cursor position query that arrived after `before`. Before
/// every prompt the REPL moves the cursor to a sentinel column (`ESC[<n>G`),
/// queries, and trusts the answer only when the column matches, so a query
/// preceded by a column move is answered with that column verbatim (the
/// terminal reports the same 1-based number the move named). A query with no
/// move before it gets the fixed reply.
fn cursor_position_reply(before: &[u8]) -> String {
    match last_column_move(before) {
        Some(column) => format!("\x1b[2;{column}R"),
        None => CURSOR_POSITION_REPLY.to_string(),
    }
}

/// The parameter of the last `ESC[<n>G` in `bytes`, verbatim.
fn last_column_move(bytes: &[u8]) -> Option<&str> {
    let mut found = None;
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start && bytes.get(end) == Some(&b'G') {
                found = std::str::from_utf8(&bytes[start..end]).ok();
            }
        }
        i += 1;
    }
    found
}

/// Drops CSI and OSC sequences and two-byte ESC pairs; every other byte is kept as the
/// Latin-1 character of its value, which is what the prompt and ASCII-only assertions
/// read. A table's box-drawing characters need `utf8_text` instead.
fn strip_escapes(bytes: &[u8]) -> String {
    strip_escape_bytes(bytes)
        .into_iter()
        .map(char::from)
        .collect()
}

/// The bytes of `bytes` with CSI and OSC sequences and two-byte ESC pairs dropped.
fn strip_escape_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                Some(b'[') => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                Some(b']') => {
                    i += 2;
                    while i < bytes.len() && bytes[i] != 0x07 {
                        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                Some(_) => {
                    i += 2;
                    continue;
                }
                None => break,
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// `strip_escapes` decoding the remaining bytes as UTF-8, so the box-drawing characters
/// a `.mesh` table is drawn with come through as the characters the user sees.
fn utf8_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&strip_escape_bytes(bytes)).into_owned()
}

/// Sends `line` and waits for `expected` (a regex) and then the next prompt;
/// waiting on the output first keeps the prompt repaint reedline paints while
/// echoing the typed line from being mistaken for the command's end.
fn command_prints(session: &mut Target, line: &str, expected: &str, prompt: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    let mut text = strip_escapes(&wait_for(session, expected));
    text.push_str(&strip_escapes(&wait_for(session, prompt)));
    text
}

fn exit_clean(session: &mut Target) -> WaitStatus {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    session
        .get_process()
        .wait()
        .expect("collect the REPL exit status")
}

/// The harness answers the REPL's sentinel query with the column it moved to,
/// the last move winning, and falls back to the fixed reply when nothing
/// moved the cursor (reedline anchoring its prompt, or plain painting).
#[test]
fn cursor_queries_are_answered_with_the_last_column_moved_to() {
    assert_eq!(cursor_position_reply(b"prompt text"), "\x1b[2;1R");
    assert_eq!(cursor_position_reply(b"\x1b[0m\x1b[2J\x1b[H"), "\x1b[2;1R");
    assert_eq!(cursor_position_reply(b"\x1b7\x1b[6G"), "\x1b[2;6R");
    assert_eq!(
        cursor_position_reply(b"\x1b[3G text \x1b[12G"),
        "\x1b[2;12R"
    );
    assert_eq!(cursor_position_reply(b"\x1b[G"), "\x1b[2;1R");
}

/// One write that holds the needle on two rows reaches expectrl as one read, which
/// consumes the stream through the second row. The harness keeps every row of that read
/// so a transcript built from `before` and the matched half is whole; a table whose rows
/// repeat a note is the shape that otherwise lost its middle rows on Linux, where the
/// pty hands a whole table over in one read.
#[test]
fn a_read_holding_the_needle_on_two_rows_keeps_the_rows_between_the_matches() {
    let mut command = Command::new("sh");
    command.args([
        "-c",
        "printf 'heading\\n| allow | docs | note |\\n| allow | vendor | note |\\n| deny | secret | |\\nfooter\\n'",
    ]);
    let mut session = spawn_repl(command);

    let (before, matched) = wait_for_match(&mut session, "note");
    let mut text = utf8_text(&before);
    text.push_str(&utf8_text(&matched));
    text.push_str(&utf8_text(&wait_for(&mut session, "footer")));
    let rows: Vec<&str> = transcript_lines(&text)
        .into_iter()
        .filter(|line| line.starts_with('|'))
        .collect();
    assert_eq!(
        rows,
        [
            "| allow | docs | note |",
            "| allow | vendor | note |",
            "| deny | secret | |",
        ],
        "{text}"
    );
}

/// Positive: with a session held, `mesh.enabled: true` joins before the
/// first prompt with the one joined line and no preview, asks nothing, fires
/// `mesh.started`, and a node verb works at the first prompt. `.exit` stops the
/// node (`mesh.stopped`) and exits clean.
#[test]
fn repl_with_mesh_enabled_joins_before_the_first_prompt_without_asking() {
    let relay = SilentRelay::start();
    let probe = Probe::new("joins", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);

    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    let joined: Vec<&str> = startup
        .lines()
        .map(str::trim_end)
        .filter(|line| line.contains(MESH_ON_SUMMARY))
        .collect();
    assert!(
        joined.len() == 1 && is_joined_line(joined[0], "probe"),
        "autostart prints the one joined line before the first prompt: {startup:?}"
    );
    assert!(
        !startup.contains(ON_PREVIEW) && !startup.contains("What leaves this machine"),
        "autostart prints no preview: {startup:?}"
    );
    assert!(
        !startup.contains("Join the mesh on")
            && !startup.contains("Join anyway?")
            && !startup.contains("(y/N)"),
        "autostart must not ask: {startup:?}"
    );
    assert!(
        !startup.contains(NEEDS_SESSION) && !startup.contains(MESH_OFF),
        "{startup:?}"
    );
    probe.wait_for_marker("MESH_STARTED");

    // A node verb works at the first prompt: the node is on and has heard nobody
    // (announce is off and the relay is silent). Waiting on that text is the
    // assertion; a `MESH_OFF` answer would time out here instead.
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        SESSION_PROMPT,
    );
    assert!(!peers.contains(MESH_OFF), "{peers:?}");

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    let started = probe.marker_count("MESH_STARTED");
    let stopped = probe.marker_count("MESH_STOPPED");

    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(started, 1, "exactly one join at startup");
    assert_eq!(stopped, 1, "exactly one stop at exit");
}

/// Sends `line`, waits for the regex `expected`, and returns the escape-stripped
/// row the match landed on together with the whole transcript through the next
/// prompt (the row first), so a test can pin one printed line exactly and still
/// sweep everything the command printed.
fn command_row_and_transcript(
    session: &mut Target,
    line: &str,
    expected: &str,
    prompt: &str,
) -> (String, String) {
    session.send(format!("{line}\r")).expect("type the command");
    let (before, matched) = wait_for_match(session, expected);
    let row = row_of(&before, &matched);
    let mut transcript = strip_escapes(&before) + &strip_escapes(&matched);
    transcript.push_str(&strip_escapes(&wait_for(session, prompt)));
    (row, transcript)
}

/// The line `.mesh envoy answer` prints when its prompt is left blank or cancelled.
fn nothing_sent(id: &str) -> String {
    format!(
        "Nothing was sent: the answer was left blank or cancelled. Answer later with .mesh envoy answer {id} \"<text>\"."
    )
}

/// A regex that matches `text` literally.
fn literally(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if r"\.+*?()[]{}|^$".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// How `.mesh envoy questions` opens its section when one peer question waits.
const WAITING_FOR_YOU_ONE: &str = "Waiting for YOU (1)";

/// That section's whole header with the other two lists empty: the commands start
/// two columns past the longest counted title, `Asked by your sessions (0)`.
fn waiting_for_you_header() -> String {
    format!(
        "{WAITING_FOR_YOU_ONE}         answer: .mesh envoy answer <id> \"<text>\" . dismiss: .mesh envoy dismiss <id>"
    )
}

/// Each open list's command and the title its section starts with.
const OPEN_LISTS: [(&str, &str); 3] = [
    (".mesh envoy questions", "Waiting for YOU"),
    (".mesh files requests", "Access requests"),
    (".mesh messaging sent", "Asked by your sessions"),
];

/// Types the three list commands in turn and returns their sections one after another,
/// each from its title through the indented entry rows under it, together with the
/// whole transcript, which also holds whatever the sweep announced at the prompt.
fn open_lists(session: &mut Target, prompt: &str) -> (String, String) {
    let mut sections = Vec::new();
    let mut transcript = String::new();
    for (line, title) in OPEN_LISTS {
        let (_, text) = command_row_and_transcript(
            session,
            line,
            &format!(r"{title}(: none| \(\d+\))"),
            prompt,
        );
        let lines = transcript_lines(&text);
        let at = lines
            .iter()
            .position(|row| row.starts_with(title))
            .unwrap_or_else(|| panic!("`{line}` prints its {title} section: {text:?}"));
        sections.push(lines[at].to_string());
        sections.extend(
            lines[at + 1..]
                .iter()
                .take_while(|row| row.starts_with("  "))
                .map(|row| row.to_string()),
        );
        transcript.push_str(&text);
    }
    (sections.join("\n"), transcript)
}

/// Cold start, mesh off, no session: the verbs renamed before the release answer
/// at the first prompt with the words the docs quote, and the old spellings are
/// refused outright rather than aliased. `.mesh reply` is an unknown verb whose
/// error points at `.mesh help` and nothing is previewed or sent; `.mesh envoy brief
/// note` sets and clears the note with the documented confirmations while `brief
/// set` and `brief clear` are refused with the new spelling named; the `.mesh`
/// help list carries the `messaging send` row and no `reply` row. No node starts.
#[test]
fn renamed_verbs_answer_at_a_cold_prompt_and_the_retired_spellings_are_refused() {
    const REPLY_REFUSED: &str = "Unknown .mesh command 'reply'. Type `.mesh help` for the list.";
    const SEND_USAGE: &str =
        ".mesh messaging send <session> [--yes] \"text\" [--attach <path> [--force]]";
    const NOTE_SET: &str = "Note set; your envoy includes it the next time it answers another session (with the card and, in auto mode, the digest). Run `.mesh envoy brief` to see what your envoy answers from.";
    const NOTE_CLEARED: &str = "Note cleared; your envoy answers other sessions without it from now on. `.mesh envoy brief note \"text\"` sets a new one.";
    fn retired(word: &str) -> String {
        format!(
            ".mesh envoy brief has no '{word}' argument. Set the note with `.mesh envoy brief note \"text\"` and remove it with `.mesh envoy brief note clear`."
        )
    }

    let relay = SilentRelay::start();
    let probe = Probe::new("renamed-verbs", false, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!startup.contains("joining the mesh"), "{startup:?}");

    // The old verb is unknown on a cold node, refused before any send path runs.
    let hash = "ab".repeat(16);
    let (row, transcript) = command_row_and_transcript(
        &mut session,
        &format!(".mesh reply {hash} --yes hello"),
        &literally(REPLY_REFUSED),
        BARE_PROMPT,
    );
    // A refusal is a command error, so the REPL paints it under its `Error:` prefix;
    // the sentence is the whole of what the user reads on that row.
    assert_eq!(row.trim(), format!("Error: {REPLY_REFUSED}"));
    for sent in [
        "This sends your text",
        "Send it?",
        "Sent ",
        "Nothing was sent",
    ] {
        assert!(
            !transcript.contains(sent),
            "`.mesh reply` must not reach the send path: found {sent:?} in {transcript:?}"
        );
    }

    // The note is set and cleared with the documented confirmations, on or off.
    let (row, _) = command_row_and_transcript(
        &mut session,
        ".mesh envoy brief note \"we ship on Friday\"",
        &literally(NOTE_SET),
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), NOTE_SET);
    for (line, word) in [
        (".mesh envoy brief set \"other\"", "set"),
        (".mesh envoy brief clear", "clear"),
    ] {
        let expected = retired(word);
        let (row, transcript) =
            command_row_and_transcript(&mut session, line, &literally(&expected), BARE_PROMPT);
        assert_eq!(row.trim(), format!("Error: {expected}"));
        assert!(
            !transcript.contains("Note set") && !transcript.contains("Note cleared"),
            "{line} is refused, never an alias: {transcript:?}"
        );
    }
    let (row, _) = command_row_and_transcript(
        &mut session,
        ".mesh envoy brief note clear",
        &literally(NOTE_CLEARED),
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), NOTE_CLEARED);

    // The messaging listing names `messaging send`, its `--help` the usage line, and no
    // listing has a `reply` row.
    let (_, help) = command_row_and_transcript(
        &mut session,
        ".mesh messaging",
        r"\.mesh messaging send\s+┆ Send your own text to one session, bypassing the model",
        BARE_PROMPT,
    );
    let (_, send) = command_row_and_transcript(
        &mut session,
        ".mesh messaging send --help",
        &literally(&format!("Usage: {SEND_USAGE}")),
        BARE_PROMPT,
    );
    assert!(send.contains(&format!("Usage: {SEND_USAGE}")), "{send}");
    let (_, brief) = command_row_and_transcript(
        &mut session,
        ".mesh envoy brief --help",
        &literally("Usage: .mesh envoy brief [note \"text\"|note clear|auto|manual|off]"),
        BARE_PROMPT,
    );
    assert!(
        brief.contains("Usage: .mesh envoy brief [note \"text\"|note clear|auto|manual|off]"),
        "{brief}"
    );
    assert!(
        !help.contains("messaging reply") && !help.contains(".mesh reply"),
        "the help list must not carry a reply row:\n{help}"
    );
    assert!(
        !help.contains("brief set") && !help.contains("brief clear"),
        "{help}"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(probe.marker_count("MESH_STARTED"), 0, "no node was started");
}

/// Cold start, mesh off, no session: the inbox reads and clears through the real
/// binary with the words the docs quote. An empty inbox reads `Inbox is empty.`,
/// `clear` on it asks nothing, `--yes` alone is refused naming what it goes with,
/// the inbox help says reading takes nothing from the model, the send help says
/// where a reply lands, and neither help says "this node". No node starts.
#[test]
fn the_inbox_reads_and_clears_at_a_cold_prompt_and_the_help_says_where_replies_land() {
    const YES_ALONE: &str = "`--yes` goes with `clear` or `--purge-files`, and `--dry-run` with `--purge-files`; pass one or drop them.";
    const INBOX_USAGE: &str =
        "Usage: .mesh messaging inbox [clear [--yes] | --purge-files [--yes|--dry-run]]";

    let relay = SilentRelay::start();
    let probe = Probe::new("inbox-cold", false, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    wait_for(&mut session, BARE_PROMPT);

    let (row, transcript) = command_row_and_transcript(
        &mut session,
        ".mesh messaging inbox",
        r"Inbox is empty\.",
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), "Inbox is empty.", "{transcript}");
    let (row, _) = command_row_and_transcript(
        &mut session,
        ".mesh messaging inbox clear",
        r"Inbox is empty; nothing to clear\.",
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), "Inbox is empty; nothing to clear.");
    let (row, _) = command_row_and_transcript(
        &mut session,
        ".mesh messaging inbox --yes",
        &literally(YES_ALONE),
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), format!("Error: {YES_ALONE}"));

    let help = command_prints(
        &mut session,
        ".mesh messaging inbox --help",
        r"lasts for this session only\.",
        BARE_PROMPT,
    );
    assert!(help.contains(INBOX_USAGE), "{help}");
    assert!(
        help.contains("Show the messages other sessions sent this one, the new ones marked"),
        "{help}"
    );
    assert!(help.contains("mesh__check_inbox"), "{help}");
    assert!(!help.to_ascii_lowercase().contains("this node"), "{help}");

    let help = command_prints(
        &mut session,
        ".mesh messaging send --help",
        r"Usage: \.mesh messaging send",
        BARE_PROMPT,
    );
    assert!(
        help.contains("envoy"),
        "the send help says the envoy may reply: {help}"
    );
    assert!(
        help.contains(".mesh messaging inbox"),
        "the send help says the reply lands in the inbox: {help}"
    );
    assert!(!help.to_ascii_lowercase().contains("this node"), "{help}");

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(probe.marker_count("MESH_STARTED"), 0, "no node was started");
}

/// Failed precondition: `mesh.enabled: true` with no session prints the very
/// `.mesh on` refusal and no preview, then goes on to a usable prompt with the
/// mesh off; no node is started (no `mesh.started`).
#[test]
fn repl_with_mesh_enabled_but_no_session_prints_the_mesh_on_refusal_and_stays_off() {
    let relay = SilentRelay::start();
    let probe = Probe::new("no-session", true, &[relay.port]);
    let mut session = spawn_repl(probe.command());

    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(
        startup.contains(NEEDS_SESSION),
        "the `.mesh on` refusal must be printed: {startup:?}"
    );
    assert!(!startup.contains(ON_PREVIEW), "{startup:?}");
    assert!(
        startup.contains("Run `.session <name>` first."),
        "the refusal teaches the fix: {startup:?}"
    );
    assert!(!startup.contains(MESH_ON_SUMMARY), "{startup:?}");

    // The mesh stays off: the node verb answers with the off refusal.
    command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        BARE_PROMPT,
    );

    let status = exit_clean(&mut session);
    let started = probe.marker_count("MESH_STARTED");

    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        "a refused autostart must not break the REPL: {status:?}"
    );
    assert_eq!(started, 0, "no node was started");
}

/// Unchanged: `mesh.enabled: false` with a session held never mentions
/// joining and the mesh is off at the first prompt.
#[test]
fn repl_with_mesh_disabled_never_mentions_joining() {
    let relay = SilentRelay::start();
    let probe = Probe::new("disabled", false, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);

    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(
        !startup.contains("joining the mesh") && !startup.contains(MESH_ON_SUMMARY),
        "{startup:?}"
    );

    command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        SESSION_PROMPT,
    );

    let status = exit_clean(&mut session);
    let started = probe.marker_count("MESH_STARTED");

    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(started, 0);
}

/// Under `command_prefix: slash` the mesh verbs answer to `/mesh` like every
/// other built-in and the dot form is ordinary chat: `/mesh people list` is refused
/// because the mesh is off, `.mesh people list` comes back from the dry-run model
/// instead of the verb, and a `/mesh people list` after that chat turn is refused
/// again. `/help` lists the mesh row under the configured sigil and never
/// under the other, and `/exit` ends the run cleanly.
#[test]
fn repl_under_slash_dispatches_slash_mesh_and_sends_dot_mesh_to_chat() {
    /// `command_prints` drops the matched bytes; this keeps them, so the
    /// transcript can be counted for the matched text.
    fn command_transcript(
        session: &mut Target,
        line: &str,
        expected: &str,
        prompt: &str,
    ) -> String {
        session.send(format!("{line}\r")).expect("type the command");
        let (before, matched) = wait_for_match(session, expected);
        let mut text = strip_escapes(&before) + &strip_escapes(&matched);
        text.push_str(&strip_escapes(&wait_for(session, prompt)));
        text
    }
    let relay = SilentRelay::start();
    let probe = Probe::new("slash-prefix", false, &[relay.port]).with_command_prefix("slash");
    let mut session = spawn_repl(probe.command());

    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(
        !startup.contains("joining the mesh") && !startup.contains(MESH_ON_SUMMARY),
        "{startup:?}"
    );

    // The verb under the configured sigil answers like every built-in.
    let text = command_transcript(
        &mut session,
        "/mesh people list",
        r"Mesh is off\.",
        BARE_PROMPT,
    );
    assert_eq!(text.matches("Mesh is off").count(), 1, "{text:?}");

    // The dot form is chat under slash: the dry-run model echoes the line back
    // on a row of its own, which the typed-line repaint never does (that one
    // follows the prompt on the same row). Waiting for that row and the prompt
    // after it also keeps the next command from being typed into the running
    // turn, where the REPL reads keys only to spot Ctrl-C.
    session
        .send(".mesh people list\r")
        .expect("type the dot form, which is chat under slash");
    let (before, matched) = wait_for_match(
        &mut session,
        r"\n(\x1b\[[0-9;?]*[A-Za-z])*\.mesh people list|Mesh is off\.",
    );
    let mut chat = strip_escapes(&before) + &strip_escapes(&matched);
    assert!(
        !chat.contains("Mesh is off"),
        "`.mesh people list` reached the verb under slash instead of the model:\n{chat}"
    );
    chat.push_str(&strip_escapes(&wait_for(&mut session, BARE_PROMPT)));
    assert!(
        !chat.contains("Unknown command"),
        "a dot line is chat under slash, not an unknown command:\n{chat}"
    );

    // The verb still answers after the chat turn.
    let text = command_transcript(
        &mut session,
        "/mesh people list",
        r"Mesh is off\.",
        BARE_PROMPT,
    );
    assert_eq!(text.matches("Mesh is off").count(), 1, "{text:?}");

    // Help lists the mesh row under the configured sigil only. A refusal left
    // over from the previous window would land here, so none may.
    let help = command_transcript(&mut session, "/help", r"/mesh ", BARE_PROMPT);
    assert!(
        !help.contains("Mesh is off"),
        "`.mesh people list` reached the verb under slash; its refusal spilled into the help window:\n{help}"
    );
    assert!(
        help.lines().any(|l| l.trim_start().starts_with("/mesh ")),
        "{help}"
    );
    assert!(
        !help.lines().any(|l| l.trim_start().starts_with(".mesh ")),
        "help must not list the dot row under slash:\n{help}"
    );

    session.send("/exit\r").expect("leave the REPL under slash");
    session
        .expect(Eof)
        .expect("the REPL exits after /exit under slash");
    let status = session
        .get_process()
        .wait()
        .expect("collect the REPL exit status");
    let started = probe.marker_count("MESH_STARTED");

    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(started, 0, "no node was started");
}

/// Entering a session is the other moment `mesh.enabled: true` joins: started without
/// `--session` the REPL prints the refusal, then `.session a` joins with the same notice
/// and no `.mesh on`. A typed `.mesh off` holds for the rest of the run (`.session b`
/// stays off) until `.mesh on`; `.exit session` while on leaves the mesh without that
/// decision, so `.session c` joins again. Every node start and stop fires its hook.
#[test]
fn entering_a_session_joins_and_mesh_off_holds_until_mesh_on_while_exit_session_leaves() {
    let relay = SilentRelay::start();
    let probe = Probe::new("enter-session", true, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    let prompt_a = session_prompt("a");
    let prompt_b = session_prompt("b");
    let prompt_c = session_prompt("c");

    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(
        startup.contains(NEEDS_SESSION) && !startup.contains(ON_PREVIEW),
        "{startup:?}"
    );
    assert_eq!(probe.marker_count("MESH_STARTED"), 0);

    // `.session a` joins by itself: the notice, the summary, no question.
    let entered = command_prints(&mut session, ".session a", MESH_ON_SUMMARY, &prompt_a);
    assert!(!entered.contains(ON_PREVIEW), "{entered:?}");
    assert!(
        !entered.contains("Join the mesh on")
            && !entered.contains("Join anyway?")
            && !entered.contains("(y/N)")
            && !entered.contains(NEEDS_SESSION),
        "entering a session must join without asking: {entered:?}"
    );
    probe.wait_for_marker_count("MESH_STARTED", 1);
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        &prompt_a,
    );
    assert!(!peers.contains(MESH_OFF), "{peers:?}");

    // A typed `.mesh off` says it holds for the run; waiting on that clause is the
    // assertion (`command_prints` hands back the bytes around the match, not the match).
    let off = command_prints(
        &mut session,
        ".mesh off --yes",
        STAYS_OFF_PATTERN,
        &prompt_a,
    );
    assert!(off.contains("Mesh is off for this session"), "{off:?}");
    probe.wait_for_marker_count("MESH_STOPPED", 1);

    // Leaving a session with the mesh already off says nothing about leaving it.
    session.send(".exit session\r").expect("leave session a");
    let exited = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!exited.contains(LEAVING), "{exited:?}");

    // `.session b` stays off: no notice, no summary, and the node verb answers with the
    // off refusal at the next prompt.
    session.send(".session b\r").expect("enter session b");
    let entered_b = strip_escapes(&wait_for(&mut session, &prompt_b));
    assert!(
        !entered_b.contains(ON_PREVIEW) && !entered_b.contains(MESH_ON_SUMMARY),
        "a typed `.mesh off` keeps the next session off: {entered_b:?}"
    );
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        &prompt_b,
    );
    assert!(
        !peers.contains(ON_PREVIEW) && !peers.contains(MESH_ON_SUMMARY),
        "{peers:?}"
    );
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        1,
        "no join for session b"
    );

    // `.mesh on` lifts the decision ...
    let on = command_prints(&mut session, ".mesh on --yes", MESH_ON_SUMMARY, &prompt_b);
    assert!(
        on.contains(ON_PREVIEW),
        "a typed `.mesh on` prints the preview autostart leaves out: {on:?}"
    );
    probe.wait_for_marker_count("MESH_STARTED", 2);

    // ... and `.exit session` while on leaves the mesh without taking it again.
    let left = command_prints(&mut session, ".exit session", LEAVING_PATTERN, BARE_PROMPT);
    assert!(
        !left.contains(STAYS_OFF) && !left.contains("Mesh is off for this session"),
        "leaving on `.exit session` is not a typed `.mesh off`: {left:?}"
    );
    probe.wait_for_marker_count("MESH_STOPPED", 2);
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        BARE_PROMPT,
    );
    assert!(!peers.contains(LEAVING), "{peers:?}");

    // `.session c` joins again.
    let entered_c = command_prints(&mut session, ".session c", MESH_ON_SUMMARY, &prompt_c);
    assert!(!entered_c.contains(ON_PREVIEW), "{entered_c:?}");
    probe.wait_for_marker_count("MESH_STARTED", 3);
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        &prompt_c,
    );
    assert!(!peers.contains(MESH_OFF), "{peers:?}");

    let status = exit_clean(&mut session);
    probe.wait_for_marker_count("MESH_STOPPED", 3);
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        3,
        "a, the `.mesh on` in b, and c"
    );
    assert_eq!(
        probe.marker_count("MESH_STOPPED"),
        3,
        "the `.mesh off` in a, the `.exit session` from b, and `.exit`"
    );
}

/// `mesh.enabled: false` with a session entered later never joins and `.exit session`
/// says nothing about the mesh: nothing changes for a config with the mesh off.
#[test]
fn entering_a_session_with_mesh_disabled_never_joins() {
    let relay = SilentRelay::start();
    let probe = Probe::new("enter-disabled", false, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    let prompt_a = session_prompt("a");

    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!startup.contains("joining the mesh"), "{startup:?}");

    session.send(".session a\r").expect("enter session a");
    let entered = strip_escapes(&wait_for(&mut session, &prompt_a));
    assert!(
        !entered.contains("joining the mesh") && !entered.contains(MESH_ON_SUMMARY),
        "{entered:?}"
    );
    command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        &prompt_a,
    );
    session.send(".exit session\r").expect("leave session a");
    let exited = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!exited.contains(LEAVING), "{exited:?}");

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(probe.marker_count("MESH_STARTED"), 0);
}

/// A session is a session in any context: `.agent plain a` joins with the same notice
/// `.session` prints, `.exit agent` with that session held leaves the mesh, a typed
/// `.mesh off` holds across `.exit session` and the next `.agent plain c` until
/// `.mesh on`, and `.exit session` inside the agent leaves the mesh while the agent
/// stays. Every node start and stop fires its hook.
#[test]
fn entering_an_agent_session_joins_and_leaving_it_by_any_path_leaves_the_mesh() {
    let relay = SilentRelay::start();
    let probe = Probe::new("agent-session", true, &[relay.port]).with_agent("plain");
    let mut session = spawn_repl(probe.command());
    let prompt_plain_a = agent_session_prompt("plain", "a");
    let prompt_b = session_prompt("b");
    let prompt_plain_c = agent_session_prompt("plain", "c");
    let prompt_plain = agent_prompt("plain");

    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(
        startup.contains(NEEDS_SESSION) && !startup.contains(ON_PREVIEW),
        "{startup:?}"
    );
    assert_eq!(probe.marker_count("MESH_STARTED"), 0);

    // `.agent plain a` enters a session and joins by itself: notice, summary, no question.
    let entered = command_prints(
        &mut session,
        ".agent plain a",
        MESH_ON_SUMMARY,
        &prompt_plain_a,
    );
    assert!(!entered.contains(ON_PREVIEW), "{entered:?}");
    assert!(
        !entered.contains("Join the mesh on")
            && !entered.contains("Join anyway?")
            && !entered.contains("(y/N)")
            && !entered.contains(NEEDS_SESSION),
        "entering an agent session must join without asking: {entered:?}"
    );
    probe.wait_for_marker_count("MESH_STARTED", 1);
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        &prompt_plain_a,
    );
    assert!(!peers.contains(MESH_OFF), "{peers:?}");

    // `.exit agent` takes the session with it, so the mesh is left first.
    let left = command_prints(&mut session, ".exit agent", LEAVING_PATTERN, BARE_PROMPT);
    assert!(
        !left.contains(STAYS_OFF) && !left.contains("Mesh is off for this session"),
        "leaving on `.exit agent` is not a typed `.mesh off`: {left:?}"
    );
    probe.wait_for_marker_count("MESH_STOPPED", 1);

    // `.session b` joins again: the leave took no decision for the run.
    let entered_b = command_prints(&mut session, ".session b", MESH_ON_SUMMARY, &prompt_b);
    assert!(!entered_b.contains(ON_PREVIEW), "{entered_b:?}");
    probe.wait_for_marker_count("MESH_STARTED", 2);

    // A typed `.mesh off` holds for the run ...
    let off = command_prints(
        &mut session,
        ".mesh off --yes",
        STAYS_OFF_PATTERN,
        &prompt_b,
    );
    assert!(off.contains("Mesh is off for this session"), "{off:?}");
    probe.wait_for_marker_count("MESH_STOPPED", 2);
    session.send(".exit session\r").expect("leave session b");
    let exited = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!exited.contains(LEAVING), "{exited:?}");

    // ... across `.agent plain c`, which stays off: no notice, no summary, off refusal.
    session
        .send(".agent plain c\r")
        .expect("enter agent session c");
    let entered_c = strip_escapes(&wait_for(&mut session, &prompt_plain_c));
    assert!(
        !entered_c.contains(ON_PREVIEW) && !entered_c.contains(MESH_ON_SUMMARY),
        "a typed `.mesh off` keeps the next agent session off: {entered_c:?}"
    );
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        &prompt_plain_c,
    );
    assert!(!peers.contains(MESH_ON_SUMMARY), "{peers:?}");
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        2,
        "no join for agent session c"
    );

    // `.mesh on` lifts the decision ...
    let on = command_prints(
        &mut session,
        ".mesh on --yes",
        MESH_ON_SUMMARY,
        &prompt_plain_c,
    );
    assert!(
        on.contains(ON_PREVIEW),
        "a typed `.mesh on` prints the preview autostart leaves out: {on:?}"
    );
    probe.wait_for_marker_count("MESH_STARTED", 3);

    // ... and `.exit session` inside the agent leaves the mesh while the agent stays.
    let left = command_prints(
        &mut session,
        ".exit session",
        LEAVING_PATTERN,
        &prompt_plain,
    );
    assert!(!left.contains(STAYS_OFF), "{left:?}");
    probe.wait_for_marker_count("MESH_STOPPED", 3);
    let peers = command_prints(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        &prompt_plain,
    );
    assert!(!peers.contains(LEAVING), "{peers:?}");

    // `.exit agent` with no session held says nothing about the mesh.
    session.send(".exit agent\r").expect("leave the agent");
    let exited = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!exited.contains(LEAVING), "{exited:?}");

    let status = exit_clean(&mut session);
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        3,
        "plain a, b, and the `.mesh on` in plain c"
    );
    assert_eq!(
        probe.marker_count("MESH_STOPPED"),
        3,
        "the `.exit agent` from plain a, the `.mesh off` in b, and the `.exit session` from plain c"
    );
}

/// A loopback TCP listener that accepts every connection, stays silent, and keeps every
/// byte the node sends, so a test can read the announces that went out on the wire.
struct CapturingRelay {
    port: u16,
    received: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl CapturingRelay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&received);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let sink = std::sync::Arc::clone(&sink);
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        sink.lock().unwrap().extend_from_slice(&buf[..n]);
                    }
                });
            }
        });
        Self { port, received }
    }

    fn len(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    fn contains_since(&self, from: usize, needle: &[u8]) -> bool {
        self.received.lock().unwrap()[from..]
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// Bounded poll until the bytes received after `from` hold `needle`.
    fn wait_for_since(&self, from: usize, needle: &str) {
        let deadline = Instant::now() + EXPECT_TIMEOUT;
        while !self.contains_since(from, needle.as_bytes()) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} on the wire"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Writes `mesh.display_name` into the fixture's mesh block.
fn with_display_name(probe: Probe, name: &str) -> Probe {
    let path = probe.config_dir.join("config.yaml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("  announce: true\n"), "{text}");
    fs::write(
        &path,
        text.replace(
            "  announce: true\n",
            &format!("  announce: true\n  display_name: {name}\n"),
        ),
    )
    .unwrap();
    probe
}

/// Black-box on the wire: an agent session's start announce carries
/// `<display_name> . <agent>`, a plain session's carries the name alone, and a switch to
/// another agent (leave, then join afresh) announces the new agent's label.
#[test]
fn an_agent_session_announces_the_name_with_the_agent_label_on_the_wire() {
    let relay = CapturingRelay::start();
    let probe = with_display_name(
        Probe::new("agent-label", true, &[relay.port])
            .with_announce()
            .with_agent("pr-reviewer")
            .with_agent("triage"),
        "alice",
    );
    let mut session = spawn_repl(probe.command());
    wait_for(&mut session, BARE_PROMPT);

    let mark = relay.len();
    command_prints(
        &mut session,
        ".agent pr-reviewer a",
        MESH_ON_SUMMARY,
        &agent_session_prompt("pr-reviewer", "a"),
    );
    probe.wait_for_marker_count("MESH_STARTED", 1);
    relay.wait_for_since(mark, "alice . pr-reviewer");

    command_prints(&mut session, ".exit agent", LEAVING_PATTERN, BARE_PROMPT);
    probe.wait_for_marker_count("MESH_STOPPED", 1);

    let mark = relay.len();
    command_prints(
        &mut session,
        ".session b",
        MESH_ON_SUMMARY,
        &session_prompt("b"),
    );
    probe.wait_for_marker_count("MESH_STARTED", 2);
    relay.wait_for_since(mark, "alice");
    // Give the start announce time to land whole before reading the absence.
    thread::sleep(Duration::from_secs(2));
    assert!(
        !relay.contains_since(mark, b"alice . "),
        "a plain session announces the name alone"
    );

    command_prints(&mut session, ".exit session", LEAVING_PATTERN, BARE_PROMPT);
    probe.wait_for_marker_count("MESH_STOPPED", 2);

    let mark = relay.len();
    command_prints(
        &mut session,
        ".agent triage c",
        MESH_ON_SUMMARY,
        &agent_session_prompt("triage", "c"),
    );
    probe.wait_for_marker_count("MESH_STARTED", 3);
    relay.wait_for_since(mark, "alice . triage");
    assert!(
        !relay.contains_since(mark, b"alice . pr-reviewer"),
        "the new agent's join carries the new label only"
    );

    command_prints(&mut session, ".exit agent", LEAVING_PATTERN, BARE_PROMPT);
    let status = exit_clean(&mut session);
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
}

/// Connect-later: the node comes up with its first interface connected and its
/// second refused (bound, not listening), warns about the second on startup,
/// and once that port starts listening the idle line it pushes reaches the
/// prompt printer, which repaints the prompt identically under it.
#[test]
fn an_interface_that_connects_later_prints_its_idle_line_and_leaves_the_prompt_intact() {
    let sink = SilentRelay::start();
    let mut held = HeldPort::hold();
    let probe = Probe::new("connect-later", true, &[sink.port, held.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);

    let (before, matched) = wait_for_match(&mut session, SESSION_PROMPT);
    let startup = strip_escapes(&before);
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    let warning = format!("WARNING: private 127.0.0.1:{} is unreachable (", held.port);
    assert!(
        startup.contains(&warning),
        "the pending interface is warned about at startup: {startup:?}"
    );
    probe.wait_for_marker("MESH_STARTED");
    let first_prompt = row_of(&before, &matched);
    assert!(
        first_prompt.contains("dry-model)probe)"),
        "{first_prompt:?}"
    );

    held.open();

    wait_for(
        &mut session,
        &format!(
            r"\[mesh\](\x1b\[[0-9;]*m)+ private 127\.0\.0\.1:{} connected",
            held.port
        ),
    );
    let second_prompt = wait_for_row(&mut session, SESSION_PROMPT);
    assert!(!second_prompt.contains("[mesh]"), "{second_prompt:?}");
    assert_eq!(
        second_prompt, first_prompt,
        "the prompt repainted under the idle line must be byte-identical once escapes are stripped"
    );

    let peers = command_prints(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        SESSION_PROMPT,
    );
    assert!(!peers.contains(MESH_OFF), "{peers:?}");

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    let started = probe.marker_count("MESH_STARTED");
    let stopped = probe.marker_count("MESH_STOPPED");

    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(started, 1, "exactly one join at startup");
    assert_eq!(stopped, 1, "exactly one stop at exit");
}

/// The connect-later idle line at a real cold start, read raw: on a colour terminal
/// the `[mesh]` prefix arrives wrapped in the tool-call name style resolved from the
/// theme (bold plus a truecolor foreground, not the hard-coded fallback palette index),
/// the reset lands right after the closing bracket and the body is plain; under
/// `NO_COLOR` the same row reaches the editor as today's bare bytes.
#[test]
fn the_idle_line_prefix_is_theme_painted_at_a_tty_and_bare_under_no_color() {
    let sink = SilentRelay::start();
    let mut held = HeldPort::hold();
    let probe = Probe::new("connect-later-paint", true, &[sink.port, held.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");
    held.open();

    let (before, matched) = wait_for_match(
        &mut session,
        &format!(
            r"(\x1b\[[0-9;]*m)*\[mesh\](\x1b\[[0-9;]*m)* private 127\.0\.0\.1:{} connected",
            held.port
        ),
    );
    let raw = String::from_utf8_lossy(&matched).into_owned();
    let row = raw.lines().next().unwrap_or_default().to_string();
    let (opening, rest) = row
        .split_once("[mesh]")
        .unwrap_or_else(|| panic!("no prefix on the row: {row:?}"));
    assert!(
        opening.starts_with("\x1b[1;38;2;") && opening.ends_with('m'),
        "the prefix opens with bold plus the theme's truecolor foreground: {row:?}"
    );
    assert!(
        !opening.contains("38;5;73"),
        "the fallback palette colour means the theme was not consulted: {row:?}"
    );
    assert!(
        !opening.contains("\x1b[2") && !opening.contains(";2m"),
        "the prefix is not dimmed: {row:?}"
    );
    let body = rest
        .strip_prefix("\x1b[0m")
        .unwrap_or_else(|| panic!("the reset follows the closing bracket: {row:?}"));
    assert_eq!(
        body.trim_end_matches('\r'),
        format!(" private 127.0.0.1:{} connected", held.port),
        "the body after the prefix is plain text"
    );
    let tail = String::from_utf8_lossy(&before[before.len().saturating_sub(64)..]).into_owned();
    assert!(
        !tail.contains("[mesh]"),
        "the painted prefix is the first copy of the row: {tail:?}"
    );
    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    drop(held);

    let sink = SilentRelay::start();
    let mut held = HeldPort::hold();
    let probe = Probe::new("connect-later-plain", true, &[sink.port, held.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]).env("NO_COLOR", "1");
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");
    held.open();

    let (before, matched) = wait_for_match(
        &mut session,
        &format!(r"\[mesh\] private 127\.0\.0\.1:{} connected", held.port),
    );
    assert!(
        !matched.contains(&0x1b),
        "no escape inside the plain row: {:?}",
        String::from_utf8_lossy(&matched)
    );
    let lead = String::from_utf8_lossy(&before[before.len().saturating_sub(24)..]).into_owned();
    assert!(
        !lead.contains("38;"),
        "no colour opens the plain prefix: {lead:?}"
    );
    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
}

/// The hashes under one section of `<config_dir>/mesh/trust.yaml`, as the node wrote
/// it; a missing file is an empty list, the shape a cold node starts from.
fn trust_file_keys(config_dir: &Path, section: &str) -> Vec<String> {
    let path = config_dir.join("mesh").join("trust.yaml");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let file: serde_yaml::Value = serde_yaml::from_str(&text).expect("trust.yaml parses");
    assert_eq!(file["version"], serde_yaml::Value::from(2), "{text}");
    file[section]
        .as_mapping()
        .map(|map| {
            map.keys()
                .map(|key| key.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// `trust_file_keys`, with `own_identity` left out of `identities`, where every start
/// seeds this node's own grant. The other sections are read as they stand.
fn foreign_trust_file_keys(config_dir: &Path, section: &str, own_identity: &str) -> Vec<String> {
    trust_file_keys(config_dir, section)
        .into_iter()
        .filter(|key| section != "identities" || key != own_identity)
        .collect()
}

/// Sends `line`, waits for the regex `expected` and returns the escape-stripped
/// transcript through the next prompt; `expected` is the one line the step pins.
fn trust_verb(session: &mut Target, line: &str, expected: &str) -> String {
    let (_, transcript) =
        command_row_and_transcript(session, line, &literally(expected), SESSION_PROMPT);
    transcript
}

/// Cold start with a node on and nobody heard: the access verbs, typed against a session
/// and a user the node has never seen, write exactly the entry each one names into
/// `trust.yaml` and say so in the documented words. `forget` acts on a user only: its
/// session form is refused before anything is read or written, as is an address with no
/// `user` or `session` word. `block session` works on a never-heard hash and `.mesh people
/// list` lists it as `blocked (session)`, `revoke session` on that deny-only hash names
/// `unblock`, a second `block` changes nothing, `unblock` lifts the deny and trusts
/// nothing (the `trust` it names is refused until the hash is heard), `block user` writes
/// the block, `revoke user` on the blocked user names `unblock` and writes nothing,
/// `forget user` is a dry run until its own token comes back (never `--yes`) and then
/// erases the block, after which the user is a stranger the verb refuses. `revoke user`
/// of an unknown user writes nothing.
#[test]
fn trust_verbs_at_a_cold_prompt_write_only_what_they_name_and_forget_is_no_alias() {
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-verbs", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    let dir = probe.config_dir.clone();
    let own = probe.own_identity();
    let dest = "cd".repeat(16);
    let id = "ef".repeat(16);
    let no_entries = |label: &str| {
        for section in [
            "identities",
            "destinations",
            "denied_destinations",
            "blocked_identities",
        ] {
            assert!(
                foreign_trust_file_keys(&dir, section, &own).is_empty(),
                "{label}: {section} must be empty"
            );
        }
    };

    // `forget` acts on a user only; the session form teaches the two verbs that act on
    // one and reaches neither the revoke path nor the file.
    let expected = format!(
        ".mesh access forget acts on a user: `.mesh access forget user {dest}` erases everything you know about the user of that session, while `.mesh access revoke session {dest}` takes back the trust in the session and `.mesh access block session {dest}` refuses it."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert!(
        !out.contains("Revok") && !out.contains("Forgetting ") && !out.contains("Forgot "),
        "`.mesh access forget session <who>` must not act as revoke: {out:?}"
    );
    no_entries("after forget session");
    // With no `user` or `session` word the address is refused, naming the word.
    let expected = format!(
        "Say `user` before the address: `.mesh access forget user {dest}` erases everything you know about that user."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    let expected = format!(
        "Say whom this acts on: `.mesh access block user {dest}` covers every session of that user, now and later; `.mesh access block session {dest}` that one session."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access block {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    no_entries("after an address with no reach word");

    // `revoke` of a hash the list holds nothing of names both verbs that act on it.
    let expected = format!(
        "unnamed / cdcdcdcd is not trusted, so there is nothing to revoke; .mesh access block session {dest} blocks it, .mesh access trust session {dest} trusts it."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    no_entries("after revoke of an unknown session");

    // `block session` works on a never-heard hash: the deny alone is written and the
    // result names `unblock`; with no user to name, the clause is left out.
    let expected = format!(
        "Blocked unnamed / cdcdcdcd: it is refused and its requests to be trusted are ignored. .mesh access unblock session {dest} lifts it."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access block session {dest} --yes"),
        &expected,
    );
    assert!(
        out.contains("This blocks unnamed / cdcdcdcd: it is refused and its requests to be trusted are ignored, and any trust you gave it goes."),
        "{out:?}"
    );
    assert!(!out.contains("The trust you gave it is gone."), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "denied_destinations"),
        vec![dest.clone()]
    );
    assert!(trust_file_keys(&dir, "destinations").is_empty());
    assert!(foreign_trust_file_keys(&dir, "identities", &own).is_empty());
    assert!(trust_file_keys(&dir, "blocked_identities").is_empty());

    // The deny-only row shows in `.mesh people list` as a blocked instance, never heard.
    let peers = trust_verb(&mut session, ".mesh people list", "cdcdcdcd");
    let row = peers
        .lines()
        .find(|line| line.contains("cdcdcdcd"))
        .unwrap_or_else(|| panic!("no peers row for the denied destination: {peers:?}"));
    assert!(row.contains("blocked (session)"), "{row:?}");
    assert!(row.contains("never"), "{row:?}");
    assert!(
        !peers.contains("No users or sessions heard yet"),
        "{peers:?}"
    );

    // `revoke` on the deny-only hash names the block and the verb that lifts it.
    let expected = format!(
        "unnamed / cdcdcdcd is blocked and not trusted, so there is nothing to revoke; .mesh access unblock session {dest} lifts the block."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "denied_destinations"),
        vec![dest.clone()]
    );

    // A second `block` of the same hash changes nothing and says so.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access block session {dest} --yes"),
        "unnamed / cdcdcdcd is already blocked.",
    );
    assert!(out.contains("Nothing was changed."), "{out:?}");
    assert!(!out.contains("Blocked unnamed / cdcdcdcd:"), "{out:?}");

    // `unblock session` lifts the deny and trusts nothing; with no record and no peer
    // row for the hash, nothing binds it to a user, so what trusts it is known only
    // once it is heard or asks to be trusted.
    let standing = format!(
        "its user is not known yet; once it is heard or asks to be trusted, trusting every session of that user covers it, otherwise .mesh access trust session {dest} does."
    );
    let expected = format!("Unblocked unnamed / cdcdcdcd; {standing}");
    let out = trust_verb(
        &mut session,
        &format!(".mesh access unblock session {dest} --yes"),
        &expected,
    );
    assert!(
        out.contains(&format!(
            "This lifts the block on unnamed / cdcdcdcd; afterwards {standing}"
        )),
        "{out:?}"
    );
    no_entries("after unblock session");

    // The verb that line names asks the mesh for the unheard hash first; nothing on the
    // relay answers for it, so it is refused and writes nothing.
    let expected = format!(
        "Session {} did not answer within 5 s: it may not be running, it may be on a network you have not joined, or it may not have announced itself yet (after a relay restart nothing can reach it until it does). Check the hash, or wait until it shows in `.mesh people list`.",
        &dest[..8]
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access trust session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    no_entries("after trust of a never-heard session");

    // Lifting a deny that is not there is refused, naming both next verbs, and nothing
    // is written.
    let expected = format!(
        "unnamed / cdcdcdcd is not blocked, so there is nothing to unblock; .mesh access block session {dest} blocks it, .mesh access trust session {dest} trusts it."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access unblock session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    no_entries("after a second unblock");

    // `revoke user` of a user the list has never held writes nothing.
    let expected = format!(
        "efefefef is not trusted, so there is nothing to revoke; .mesh access trust user {id} trusts every session of theirs, .mesh access block user {id} blocks them."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke user {id}"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    no_entries("after revoke user of an unknown user");

    // `block user` works on a user the list has never seen.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access block user {id} --yes"),
        &format!(
            "Blocked efefefef: every session of theirs is refused. .mesh access unblock user {id} lifts it."
        ),
    );
    assert!(
        out.contains("This blocks efefefef: every session of theirs, now and later, is refused, their requests to be trusted are dropped without a word, and any trust you gave them or their sessions goes."),
        "{out:?}"
    );
    assert_eq!(
        trust_file_keys(&dir, "blocked_identities"),
        vec![id.clone()]
    );
    assert!(foreign_trust_file_keys(&dir, "identities", &own).is_empty());
    assert!(trust_file_keys(&dir, "denied_destinations").is_empty());

    // `revoke user` of the blocked user names the unblock, the one verb that applies
    // while the block stands, and writes nothing.
    let expected = format!(
        "efefefef is blocked and not trusted, so there is nothing to revoke; .mesh access unblock user {id} lifts the block."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke user {id}"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "blocked_identities"),
        vec![id.clone()]
    );

    // `forget user` is a dry run first: it lists the block and prints its own token;
    // `--yes` is refused; nothing is written by either.
    let token_line = format!(
        "This was a dry run; nothing changed. To erase everything you know of efefefef, run: .mesh access forget user {id} --confirm forget-efefefef"
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id}"),
        &token_line,
    );
    assert!(out.contains("Forgetting efefefef erases:"), "{out:?}");
    assert!(out.contains("  the block on efefefef"), "{out:?}");
    assert!(!out.contains("Forgot efefefef"), "{out:?}");
    let expected = "`.mesh access forget user` takes `--confirm forget-<user-short>` from a dry run, not `--yes`.";
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id} --yes"),
        expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "blocked_identities"),
        vec![id.clone()]
    );

    // A wrong token is refused and names the right one; the right one erases the block.
    let expected = format!(
        "'forget-00000000' is not the token for efefefef; run .mesh access forget user {id} --confirm forget-efefefef"
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id} --confirm forget-00000000"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "blocked_identities"),
        vec![id.clone()]
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id} --confirm forget-efefefef"),
        "Forgot efefefef: trust, blocks, requests to be trusted, names, remembered attachments and envoy memory erased; they are a stranger again.",
    );
    assert!(out.contains("  the block on efefefef"), "{out:?}");
    no_entries("after forget user");

    // A stranger has nothing to forget.
    let expected = format!(
        "efefefef is a stranger already: no trust, block, request to be trusted, name, remembered attachment or envoy memory is recorded for them, so there is nothing to forget. .mesh envoy memory forget {id} --dry-run lists what the envoy memory on disk holds of them."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id}"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");

    // The usages carry the split: `access forget` takes a user only, `access block`
    // and `access unblock` take a user or a session.
    let mut help = String::new();
    for (line, usage) in [
        (
            ".mesh access forget --help",
            "Usage: .mesh access forget user <who> [--dry-run|--confirm forget-<user-short>]",
        ),
        (
            ".mesh access block --help",
            "Usage: .mesh access block user <who> [--yes] [--note \"text\"] | session <who> [--yes] [--note \"text\"]",
        ),
        (
            ".mesh access unblock --help",
            "Usage: .mesh access unblock user <who> [--yes] | session <who> [--yes]",
        ),
    ] {
        let (_, out) =
            command_row_and_transcript(&mut session, line, &literally(usage), SESSION_PROMPT);
        assert!(out.contains(usage), "{out}");
        help.push_str(&out);
    }
    assert!(!help.contains("alias of"), "{help}");

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// A row past `PENDING_TTL` that no heartbeat has swept yet, met at a cold prompt by the
/// verbs that decide a row, through the real binary and a pty. The rows are planted in
/// the instance's inbound store after the node started, so nothing has swept them.
/// `.mesh envoy dismiss <expired question>` is refused with the `No open question` line naming
/// `.mesh envoy questions`, prints no block or notice, and the question's one `[mesh:message]`
/// expiry line reaches the prompt while the store loses the row and keeps the fresh one.
/// `.mesh files refuse <expired access request>` is refused with the `No open access request`
/// line, sends nothing, and its one access expiry line follows. The three open lists then
/// hold the fresh question alone and announce nothing more.
#[test]
fn dismiss_and_refuse_of_an_expired_unswept_row_announce_it_once_then_refuse_at_a_cold_prompt() {
    let relay = SilentRelay::start();
    let probe = Probe::new("dismiss-expired-cold", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");

    let (mesh_dir, instance_id) = mesh_cache_dir_and_instance_id(&probe.temp_root);
    let asker = "5a6b7c8d".repeat(4);
    let dest8 = &asker[..8];
    let who = format!("9f8e7d6c / {dest8}");
    let q1 = "1122aabb".repeat(4);
    let old_q = "33cc44dd".repeat(4);
    let old_a = "55ee66ff".repeat(4);
    let stamp = |ago: Duration| {
        chrono::DateTime::<chrono::Utc>::from(SystemTime::now() - ago)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let record = |id: &str, kind: &str, question: &str, received_at: String, paths: Vec<&str>| {
        serde_json::json!({
            "version": 2,
            "id": id,
            "peer_destination": asker,
            "peer_identity": "9f8e7d6c".repeat(4),
            "thread": id,
            "question": question,
            "envoy_question": "",
            "received_at": received_at,
            "kind": kind,
            "paths": paths,
            "reason": "",
        })
    };
    let eight_days = Duration::from_secs(8 * 86_400);
    let store = mesh_dir.join(format!("inbound-{instance_id}.jsonl"));
    fs::write(
        &store,
        format!(
            "{}\n{}\n",
            record(
                &old_q,
                "question",
                "Still there?",
                stamp(eight_days),
                vec![]
            ),
            record(
                &q1,
                "question",
                "Can I archive the old branch?",
                stamp(Duration::from_secs(0)),
                vec![]
            ),
        ),
    )
    .unwrap();

    // `.mesh envoy dismiss` of the expired question: refused before any block, and the sweep
    // it ran first announces the expiry once at the prompt.
    let (_, refused) = command_row_and_transcript(
        &mut session,
        &format!(".mesh envoy dismiss {old_q}"),
        &literally(&format!(
            "No open question has id {old_q}. `.mesh envoy questions` and `.mesh messaging sent` list the ones you know about."
        )),
        SESSION_PROMPT,
    );
    assert!(
        !refused.contains("Telling ")
            && !refused.contains("Dismissed ")
            && !refused.contains("awaiting your answer")
            && !refused.contains("Still there?"),
        "an expired id prints no block and no notice: {refused:?}"
    );
    let question_line = format!(
        "[mesh:message] question {} from {who} expired unanswered",
        &old_q[..8]
    );
    let mut idle = refused.clone();
    if !idle.contains(&question_line) {
        let (before, matched) = wait_for_match(
            &mut session,
            &format!(
                r"\[mesh:message\](\x1b\[[0-9;]*m)* question {} from {who} expired unanswered",
                &old_q[..8]
            ),
        );
        idle.push_str(&strip_escapes(&before));
        idle.push_str(&strip_escapes(&matched));
    }
    assert!(idle.contains(&question_line), "{idle:?}");
    assert_eq!(
        idle.matches("expired").count(),
        1,
        "the one expired row is announced once: {idle:?}"
    );
    let filed = fs::read_to_string(&store).unwrap();
    assert!(
        !filed.contains(&old_q) && filed.contains(&q1),
        "the sweep rewrote the store without the expired row: {filed:?}"
    );

    // `.mesh files refuse` of an expired access request planted since: refused, nothing sent,
    // one access expiry line.
    fs::write(
        &store,
        format!(
            "{filed}{}\n",
            record(&old_a, "access", "", stamp(eight_days), vec!["src/x.rs"])
        ),
    )
    .unwrap();
    let (_, refused) = command_row_and_transcript(
        &mut session,
        &format!(".mesh files refuse {old_a}"),
        &literally(&format!(
            "No open access request has id {old_a}. `.mesh files requests` lists the ones you know about."
        )),
        SESSION_PROMPT,
    );
    assert!(
        !refused.contains("Sending ")
            && !refused.contains("Refused ")
            && !refused.contains("access request . "),
        "an expired access id prints no block and no notice: {refused:?}"
    );
    let access_line = format!(
        "[mesh:message] access request {} from {who} expired",
        &old_a[..8]
    );
    let mut idle = refused.clone();
    if !idle.contains(&access_line) {
        let (before, matched) = wait_for_match(
            &mut session,
            &format!(
                r"\[mesh:message\](\x1b\[[0-9;]*m)* access request {} from {who} expired",
                &old_a[..8]
            ),
        );
        idle.push_str(&strip_escapes(&before));
        idle.push_str(&strip_escapes(&matched));
    }
    assert!(idle.contains(&access_line), "{idle:?}");
    assert_eq!(idle.matches("expired").count(), 1, "{idle:?}");
    let filed = fs::read_to_string(&store).unwrap();
    assert!(!filed.contains(&old_a) && filed.contains(&q1), "{filed:?}");

    // The listing afterwards: the fresh question alone, nothing more announced.
    let (pending, transcript) = open_lists(&mut session, SESSION_PROMPT);
    assert!(
        pending.contains(&format!(" . expires in 6d . id {}", &q1[..8]))
            && pending.contains("Access requests: none")
            && pending.contains("Asked by your sessions: none")
            && !transcript.contains("expired")
            && !transcript.contains(&old_q[..8])
            && !transcript.contains(&old_a[..8]),
        "{transcript:?}"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// The `<cache>/mesh` directory the node under `temp_root` (its `XDG_CACHE_HOME`) writes
/// to, with the instance id of the one lock file it holds.
fn mesh_cache_dir_and_instance_id(temp_root: &Path) -> (PathBuf, String) {
    let mut found = Vec::new();
    for entry in fs::read_dir(temp_root).unwrap() {
        let mesh = entry.unwrap().path().join("mesh");
        let Ok(entries) = fs::read_dir(&mesh) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "lock")
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                && stem.len() == 32
                && stem.chars().all(|c| c.is_ascii_hexdigit())
            {
                found.push((mesh.clone(), stem.to_string()));
            }
        }
    }
    assert_eq!(
        found.len(),
        1,
        "one instance lock under {}: {found:?}",
        temp_root.display()
    );
    found.pop().unwrap()
}

/// Cold start with a node on and nobody heard, through the real binary and a pty. With
/// nothing filed the three open lists print their sections as `<title>: none` and no
/// commands, and `.mesh envoy answer` with an unknown id and no text is refused naming
/// the lists that hold questions without opening a prompt. A question planted in the instance's
/// inbound store (read on every verb) is then listed under a `Waiting for YOU (1)`
/// header painted in the tool-call name colour that names the commands, as one numbered
/// entry ending `id <id8>`, the quoted body and `envoy asks:` on its own row.
/// `.mesh envoy answer <id>` with no text prints the question block with its `answer:`
/// footer carrying the full id and opens the `Your answer:` prompt: Esc cancels it to
/// the `Nothing was sent:` line naming the one-line form, with nothing sent and the
/// question still filed; a typed answer goes out as `Sending your answer to <user> /
/// <session> (<dest8>)` and comes back refused, the peer being untrusted, with the
/// question filed again.
#[test]
fn answer_at_a_cold_prompt_prints_the_question_block_and_prompts_for_the_text() {
    let relay = SilentRelay::start();
    let probe = Probe::new("answer-prompt", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");

    let (empty, _) = open_lists(&mut session, SESSION_PROMPT);
    let lines = transcript_lines(&empty);
    assert_eq!(
        lines,
        [
            "Waiting for YOU: none",
            "Access requests: none",
            "Asked by your sessions: none",
        ],
        "{empty:?}"
    );
    assert!(!empty.contains(".mesh envoy answer <id>"), "{empty:?}");

    let (_, refused) = command_row_and_transcript(
        &mut session,
        ".mesh envoy answer nope",
        &literally(
            "No open question has id nope. `.mesh envoy questions` and `.mesh messaging sent` list the ones you know about.",
        ),
        SESSION_PROMPT,
    );
    assert!(!refused.contains("Your answer:"), "{refused:?}");

    let (mesh_dir, instance_id) = mesh_cache_dir_and_instance_id(&probe.temp_root);
    let id = "7c9d2e1f8a7b6c5d7c9d2e1f8a7b6c5d";
    let asker = "1a2b3c4d".repeat(4);
    let dest8 = &asker[..8];
    let who = format!("5e6f7a8b / {dest8}");
    let received_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let record = serde_json::json!({
        "version": 2,
        "id": id,
        "peer_destination": asker,
        "peer_identity": "5e6f7a8b".repeat(4),
        "thread": id,
        "question": "Please delete docs/notes.md.",
        "envoy_question": "Share the plan?",
        "received_at": received_at,
        "kind": "question",
        "paths": [],
        "reason": "",
    });
    fs::write(
        mesh_dir.join(format!("inbound-{instance_id}.jsonl")),
        format!("{record}\n"),
    )
    .unwrap();

    let header_head = format!("awaiting your answer . {who} . asked ");
    let footer = format!("  answer: .mesh envoy answer {id} \"<text>\"");
    let block_tail = [
        "  Please delete docs/notes.md.",
        "  envoy asks: Share the plan?",
        footer.as_str(),
    ];
    let entry_head = format!("  1. {who} asked ");
    let entry_tail = [
        "     \"Please delete docs/notes.md.\"",
        "     envoy asks: Share the plan?",
    ];
    session.send(".mesh envoy questions\r").unwrap();
    let (before, matched) = wait_for_match(&mut session, &literally(WAITING_FOR_YOU_ONE));
    let opening = String::from_utf8_lossy(&before);
    let opening = opening.rsplit('\n').next().unwrap_or_default();
    assert!(
        opening.contains("\x1b[1;38;2;") && opening.ends_with('m'),
        "the header opens with bold plus the theme's truecolor foreground: {opening:?}"
    );
    let mut listed = strip_escapes(&before) + &strip_escapes(&matched);
    listed.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    let lines = transcript_lines(&listed);
    let at = lines
        .iter()
        .position(|line| line.starts_with(WAITING_FOR_YOU_ONE))
        .unwrap_or_else(|| panic!("{listed:?}"));
    assert_eq!(lines[at], waiting_for_you_header(), "{listed:?}");
    assert!(lines[at + 1].starts_with(&entry_head), "{listed:?}");
    assert!(
        lines[at + 1].ends_with(&format!("s ago . expires in 6d . id {}", &id[..8])),
        "{listed:?}"
    );
    assert_eq!(&lines[at + 2..at + 4], entry_tail, "{listed:?}");
    assert!(
        lines.get(at + 4).is_none_or(|line| !line.starts_with("  ")),
        "the entry is the section's last: {listed:?}"
    );
    command_prints(
        &mut session,
        ".mesh files requests",
        "Access requests: none",
        SESSION_PROMPT,
    );

    // No text: the block, then the prompt; Esc cancels it and sends nothing.
    session.send(format!(".mesh envoy answer {id}\r")).unwrap();
    let (before, matched) = wait_for_match(&mut session, "Your answer:");
    let shown = strip_escapes(&before) + &strip_escapes(&matched);
    let lines = transcript_lines(&shown);
    let at = lines
        .iter()
        .position(|line| line.starts_with(&header_head))
        .unwrap_or_else(|| panic!("the block precedes the prompt: {shown:?}"));
    assert_eq!(&lines[at + 1..at + 4], block_tail, "{shown:?}");
    session.send("\x1b").unwrap();
    let mut cancelled = strip_escapes(&wait_for(&mut session, &literally(&nothing_sent(id))));
    cancelled.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    assert!(
        !cancelled.contains("Sending your answer") && !cancelled.contains("Answered"),
        "{cancelled:?}"
    );

    // Typed text goes out after the Sending notice; the untrusted peer refuses it and
    // the question is filed again.
    session.send(format!(".mesh envoy answer {id}\r")).unwrap();
    wait_for(&mut session, "Your answer:");
    session.send("no\r").unwrap();
    let (before, matched) =
        wait_for_match(&mut session, &literally(&format!("{who} over the mesh...")));
    let mut sent = strip_escapes(&before) + &strip_escapes(&matched);
    assert!(
        sent.contains(&format!("Sending your answer to {who} over the mesh...")),
        "the notice names the session as user / session before its hash: {sent:?}"
    );
    sent.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    assert!(
        sent.contains(&format!(
            "Session {asker} is not trusted for messaging. Trust it first with `.mesh access trust session {asker}`"
        )),
        "{sent:?}"
    );
    assert!(!sent.contains("Answered"), "{sent:?}");
    let again = command_prints(
        &mut session,
        ".mesh envoy questions",
        &literally(&entry_head),
        SESSION_PROMPT,
    );
    assert!(again.contains(entry_tail[0]), "{again:?}");
    assert!(!again.contains(&footer), "{again:?}");

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// The same question blocks under `NO_COLOR=1`, through the real binary and a pty: the
/// `.mesh envoy questions` header and the `.mesh envoy answer` block header arrive as
/// bare bytes, no escape before or inside them. At the `Your answer:` prompt an empty Enter and a
/// Ctrl-C each print the `Nothing was sent:` line, keep the REPL alive at its prompt,
/// send nothing, and leave the question filed for the next `.mesh envoy questions`.
#[test]
fn question_blocks_are_bare_under_no_color_and_enter_or_ctrl_c_sends_nothing() {
    let relay = SilentRelay::start();
    let probe = Probe::new("answer-prompt-plain", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]).env("NO_COLOR", "1");
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");

    let (mesh_dir, instance_id) = mesh_cache_dir_and_instance_id(&probe.temp_root);
    let id = "4b3c2d1e0f9a8b7c4b3c2d1e0f9a8b7c";
    let asker = "9f8e7d6c".repeat(4);
    let dest8 = &asker[..8];
    let who = format!("2b3c4d5e / {dest8}");
    let received_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let record = serde_json::json!({
        "version": 2,
        "id": id,
        "peer_destination": asker,
        "peer_identity": "2b3c4d5e".repeat(4),
        "thread": id,
        "question": "May I rename the branch?",
        "envoy_question": "Rename it now?",
        "received_at": received_at,
        "kind": "question",
        "paths": [],
        "reason": "",
    });
    fs::write(
        mesh_dir.join(format!("inbound-{instance_id}.jsonl")),
        format!("{record}\n"),
    )
    .unwrap();

    let header_head = format!("awaiting your answer . {who} . asked ");
    let footer = format!("  answer: .mesh envoy answer {id} \"<text>\"");
    let block_tail = [
        "  May I rename the branch?",
        "  envoy asks: Rename it now?",
        footer.as_str(),
    ];
    let entry_head = format!("  1. {who} asked ");
    let entry_tail = [
        "     \"May I rename the branch?\"",
        "     envoy asks: Rename it now?",
    ];

    // `.mesh envoy questions`: the header row is plain bytes, nothing opens a colour before it.
    session.send(".mesh envoy questions\r").unwrap();
    let (before, matched) = wait_for_match(&mut session, &literally(WAITING_FOR_YOU_ONE));
    assert!(
        !matched.contains(&0x1b),
        "no escape inside the plain header: {:?}",
        String::from_utf8_lossy(&matched)
    );
    let lead = String::from_utf8_lossy(&before[before.len().saturating_sub(24)..]).into_owned();
    assert!(
        !lead.contains("38;") && !lead.contains("[1m") && !lead.contains("[1;"),
        "no colour or bold opens the plain header: {lead:?}"
    );
    let mut listed = strip_escapes(&before) + &strip_escapes(&matched);
    listed.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    let lines = transcript_lines(&listed);
    let at = lines
        .iter()
        .position(|line| line.starts_with(WAITING_FOR_YOU_ONE))
        .unwrap_or_else(|| panic!("{listed:?}"));
    assert_eq!(lines[at], waiting_for_you_header(), "{listed:?}");
    assert!(lines[at + 1].starts_with(&entry_head), "{listed:?}");
    assert!(
        lines[at + 1].ends_with(&format!(" ago . expires in 6d . id {}", &id[..8])),
        "{listed:?}"
    );
    assert_eq!(&lines[at + 2..at + 4], entry_tail, "{listed:?}");

    // `.mesh envoy answer <id>`: the plain block, then the prompt; an empty Enter sends nothing.
    session.send(format!(".mesh envoy answer {id}\r")).unwrap();
    let (before, matched) = wait_for_match(&mut session, "Your answer:");
    let raw = String::from_utf8_lossy(&before).into_owned();
    let header_row = raw
        .lines()
        .find(|line| line.contains(&header_head))
        .unwrap_or_else(|| panic!("the block precedes the prompt: {raw:?}"));
    // The editor's bracketed-paste-off (`ESC[?2004l`) lands on this raw row as the
    // prompt returns; only a colour or bold sequence would be the renderer's.
    assert!(
        !header_row.contains("38;")
            && !header_row.contains("[1;")
            && !header_row.contains("[1m")
            && !header_row.contains("[0m"),
        "the answer block header is plain under NO_COLOR: {header_row:?}"
    );
    let shown = strip_escapes(&before) + &strip_escapes(&matched);
    let lines = transcript_lines(&shown);
    let at = lines
        .iter()
        .position(|line| line.starts_with(&header_head))
        .unwrap();
    assert_eq!(&lines[at + 1..at + 4], block_tail, "{shown:?}");
    session.send("\r").unwrap();
    let mut empty = strip_escapes(&wait_for(&mut session, &literally(&nothing_sent(id))));
    empty.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    assert!(
        !empty.contains("Sending your answer") && !empty.contains("Answered"),
        "{empty:?}"
    );

    // Ctrl-C at the prompt cancels it the same way and the REPL stays up.
    session.send(format!(".mesh envoy answer {id}\r")).unwrap();
    wait_for(&mut session, "Your answer:");
    session.send("\x03").unwrap();
    let mut cancelled = strip_escapes(&wait_for(&mut session, &literally(&nothing_sent(id))));
    cancelled.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    assert!(
        !cancelled.contains("Sending your answer") && !cancelled.contains("Answered"),
        "{cancelled:?}"
    );
    assert!(
        !cancelled.contains("Aborted") && !cancelled.contains("interrupted"),
        "Ctrl-C at the prompt is a cancel, not a turn interrupt: {cancelled:?}"
    );

    let again = command_prints(
        &mut session,
        ".mesh envoy questions",
        &literally(&entry_head),
        SESSION_PROMPT,
    );
    assert!(
        again.contains(entry_tail[0]),
        "the question is still filed: {again:?}"
    );

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Cold start with a node on, through the real binary and a pty. Two questions are
/// planted in the instance's inbound store, one with the envoy's framing and one without;
/// `.mesh envoy questions` lists them as two numbered entries under one `Waiting for YOU (2)`
/// header, and the entry without framing has no `envoy asks:` row. Answering one with
/// the text ON THE LINE prints its question block, opens no `Your answer:` prompt, then
/// `Sending your answer to <user> / <session> (<dest8>) over the mesh...`, one empty
/// line, and the result (refused: the peer is untrusted). After a typed `.mesh off --yes`
/// the bare
/// `.mesh envoy answer <id>` and the one-line form are both refused by the `.mesh on` teaching
/// line before any block or prompt, nothing is sent, and the store file is
/// byte-identical afterwards.
#[test]
fn answer_with_text_on_the_line_shows_the_block_then_sends_and_the_mesh_off_gate_precedes_the_prompt()
 {
    let relay = SilentRelay::start();
    let probe = Probe::new("answer-on-line", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");

    let (mesh_dir, instance_id) = mesh_cache_dir_and_instance_id(&probe.temp_root);
    let framed_id = "6a5b4c3d2e1f0a9b6a5b4c3d2e1f0a9b";
    let bare_id = "0f1e2d3c4b5a69780f1e2d3c4b5a6978";
    let asker = "3c4d5e6f".repeat(4);
    let dest8 = &asker[..8];
    let who = format!("7d8e9fa0 / {dest8}");
    let received_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let record = |id: &str, question: &str, envoy_question: &str| {
        serde_json::json!({
            "version": 2,
            "id": id,
            "peer_destination": asker,
            "peer_identity": "7d8e9fa0".repeat(4),
            "thread": id,
            "question": question,
            "envoy_question": envoy_question,
            "received_at": received_at,
            "kind": "question",
            "paths": [],
            "reason": "",
        })
    };
    let store = mesh_dir.join(format!("inbound-{instance_id}.jsonl"));
    fs::write(
        &store,
        format!(
            "{}\n{}\n",
            record(framed_id, "Can I archive the old branch?", "Archive it?"),
            record(bare_id, "Is the release note final?", ""),
        ),
    )
    .unwrap();

    let header_head = format!("awaiting your answer . {who} . asked ");
    let framed_footer = format!("  answer: .mesh envoy answer {framed_id} \"<text>\"");
    let bare_footer = format!("  answer: .mesh envoy answer {bare_id} \"<text>\"");

    // Two numbered entries under one header, no `envoy asks:` row where the envoy added
    // no framing.
    let (pending, _) = open_lists(&mut session, SESSION_PROMPT);
    assert!(
        pending.ends_with("Asked by your sessions: none"),
        "{pending:?}"
    );
    let lines = transcript_lines(&pending);
    let at = lines
        .iter()
        .position(|line| line.starts_with("Waiting for YOU (2)"))
        .unwrap_or_else(|| panic!("{pending:?}"));
    let entry_head = format!("{who} asked ");
    let entries: Vec<usize> = (at + 1..lines.len())
        .take_while(|&index| !lines[index].starts_with("Access requests"))
        .filter(|&index| lines[index].contains(&entry_head))
        .collect();
    assert_eq!(entries.len(), 2, "two numbered entries: {pending:?}");
    assert!(
        lines[entries[0]].starts_with("  1. ") && lines[entries[1]].starts_with("  2. "),
        "{pending:?}"
    );
    let bare_at = lines
        .iter()
        .position(|line| *line == "     \"Is the release note final?\"")
        .unwrap_or_else(|| panic!("{pending:?}"));
    assert!(
        lines[bare_at - 1].ends_with(&format!(" ago . expires in 6d . id {}", &bare_id[..8])),
        "{pending:?}"
    );
    assert!(
        !lines[bare_at + 1].contains("envoy asks:"),
        "the unframed entry has no envoy row: {pending:?}"
    );
    let framed_at = lines
        .iter()
        .position(|line| *line == "     \"Can I archive the old branch?\"")
        .unwrap_or_else(|| panic!("{pending:?}"));
    assert!(
        lines[framed_at - 1].ends_with(&format!(" . id {}", &framed_id[..8])),
        "{pending:?}"
    );
    assert_eq!(
        lines[framed_at + 1],
        "     envoy asks: Archive it?",
        "{pending:?}"
    );
    assert!(
        !pending.contains(&framed_footer) && !pending.contains(&bare_footer),
        "{pending:?}"
    );

    // Text on the line: the block, no prompt, the Sending notice, an empty line, the result.
    session
        .send(format!(".mesh envoy answer {bare_id} \"Yes, ship it.\"\r"))
        .unwrap();
    let (before, matched) =
        wait_for_match(&mut session, &literally(&format!("{who} over the mesh...")));
    let mut sent = strip_escapes(&before) + &strip_escapes(&matched);
    sent.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    assert!(
        !sent.contains("Your answer:"),
        "text on the line opens no prompt: {sent:?}"
    );
    let lines = transcript_lines(&sent);
    let header_at = lines
        .iter()
        .position(|line| line.starts_with(&header_head))
        .unwrap_or_else(|| panic!("the block precedes the notice: {sent:?}"));
    assert!(
        lines[header_at].ends_with(&format!(" ago . id {} . expires in 6d", &bare_id[..8])),
        "{sent:?}"
    );
    assert_eq!(
        &lines[header_at + 1..header_at + 3],
        ["  Is the release note final?", bare_footer.as_str()],
        "{sent:?}"
    );
    let notice_at = lines
        .iter()
        .position(|line| line.starts_with("Sending your answer to "))
        .unwrap();
    assert!(notice_at > header_at + 2, "the block comes first: {sent:?}");
    assert_eq!(
        lines[notice_at],
        format!("Sending your answer to {who} over the mesh..."),
        "the notice names the session as user / session before its hash: {sent:?}"
    );
    assert_eq!(
        lines[notice_at + 1],
        "",
        "an empty line follows the progress line: {sent:?}"
    );
    assert!(
        lines[notice_at + 2..]
            .iter()
            .any(|line| line.contains("not trusted for messaging")),
        "the result follows the empty line: {sent:?}"
    );
    assert!(!sent.contains("Answered"), "{sent:?}");

    // With the node off for the run, both forms are refused by the teaching line
    // before any block or prompt, and nothing changes on disk (the refused send above
    // re-filed its question, so the store is read after it).
    let filed = fs::read(&store).unwrap();
    let off = command_prints(
        &mut session,
        ".mesh off --yes",
        STAYS_OFF_PATTERN,
        SESSION_PROMPT,
    );
    assert!(off.contains("Mesh is off for this session"), "{off:?}");
    probe.wait_for_marker("MESH_STOPPED");
    for line in [
        format!(".mesh envoy answer {framed_id}"),
        format!(".mesh envoy answer {framed_id} \"later\""),
        ".mesh envoy questions".to_string(),
        ".mesh files requests".to_string(),
        ".mesh messaging sent".to_string(),
    ] {
        let refused = command_prints(&mut session, &line, MESH_OFF_PATTERN, SESSION_PROMPT);
        assert!(
            !refused.contains("Your answer:")
                && !refused.contains("Sending your answer")
                && !refused.contains(&header_head)
                && !refused.contains("Unknown .mesh command")
                && !refused.contains("Usage:"),
            "{line}: {refused:?}"
        );
    }
    assert_eq!(
        fs::read(&store).unwrap(),
        filed,
        "nothing touched the store while the mesh was off"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// The one box-drawn table `text` carries, read the way a user reads it.
struct BoxedTable {
    /// Every line of the table, in characters; the renderer draws them all one width.
    width: usize,
    /// The header, then the body rows, as trimmed cells. A wrapped or multi-line cell
    /// renders as continuation lines whose first cell is empty; those are folded into the
    /// row above, the cell's pieces joined with one space, so a row reads as one record.
    rows: Vec<Vec<String>>,
    /// How many continuation lines were folded: zero when every cell fit its column.
    continuation_lines: usize,
}

impl BoxedTable {
    fn header(&self) -> &[String] {
        &self.rows[0]
    }

    fn body(&self) -> &[Vec<String>] {
        &self.rows[1..]
    }

    /// The first cell of every body row, in order.
    fn keys(&self) -> Vec<&str> {
        self.body().iter().map(|row| row[0].as_str()).collect()
    }

    /// The second cell of the one body row whose first cell is `key`.
    fn value(&self, key: &str) -> &str {
        let hits: Vec<&Vec<String>> = self.body().iter().filter(|row| row[0] == key).collect();
        assert_eq!(hits.len(), 1, "one `{key}` row expected: {:?}", self.rows);
        &hits[0][1]
    }
}

/// The cells of one table line: the outer border is a solid vertical bar (U+2502), the
/// seams between cells a dashed one (U+250A), and the corners and rules of the UTF8_FULL
/// preset mark the top, the header rule, the row rules and the bottom.
fn table_cells(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = line
        .split(['│', '┆'])
        .map(|cell| cell.trim().to_string())
        .collect();
    cells.remove(0);
    cells.pop();
    cells
}

/// Parses the table in `text` (a stripped transcript, `\r\n` line ends): exactly one
/// table, every line one width, every row the header's cell count.
fn boxed_table(label: &str, text: &str) -> BoxedTable {
    let lines: Vec<&str> = text.lines().map(|line| line.trim_matches('\r')).collect();
    let tops = lines.iter().filter(|line| line.starts_with('┌')).count();
    let bottoms = lines.iter().filter(|line| line.starts_with('└')).count();
    assert_eq!(
        (tops, bottoms),
        (1, 1),
        "{label}: one table expected, got {tops} top and {bottoms} bottom border(s):\n{text}"
    );
    let table: Vec<&str> = lines
        .iter()
        .copied()
        .skip_while(|line| !line.starts_with('┌'))
        .take_while(|line| !line.starts_with('└'))
        .collect();
    let width = table[0].chars().count();
    for line in &table {
        assert_eq!(
            line.chars().count(),
            width,
            "{label}: the table's lines are not all one width:\n{text}"
        );
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut continuation_lines = 0;
    for cells in table
        .iter()
        .filter(|line| line.starts_with('│'))
        .map(|line| table_cells(line))
    {
        if cells[0].is_empty() && !rows.is_empty() {
            continuation_lines += 1;
            let row = rows.last_mut().unwrap();
            for (cell, more) in row.iter_mut().zip(cells) {
                if !more.is_empty() {
                    if !cell.is_empty() {
                        cell.push(' ');
                    }
                    cell.push_str(&more);
                }
            }
        } else {
            rows.push(cells);
        }
    }
    assert!(
        rows.len() >= 2,
        "{label}: a header and at least one row:\n{text}"
    );
    let columns = rows[0].len();
    for row in &rows {
        assert_eq!(
            row.len(),
            columns,
            "{label}: a row has not the header's cell count: {row:?}\n{text}"
        );
    }
    BoxedTable {
        width,
        rows,
        continuation_lines,
    }
}

/// `command_prints` keeping the transcript as UTF-8 and the matched `expected` bytes in
/// place (a match inside a table row must not punch a hole in the row), for the verbs
/// that draw a table.
fn command_text(session: &mut Target, line: &str, expected: &str, prompt: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    let (before, matched) = wait_for_match(session, expected);
    let mut text = utf8_text(&before);
    text.push_str(&utf8_text(&matched));
    text.push_str(&utf8_text(&wait_for(session, prompt)));
    text
}

/// The lines of a transcript with their `\r` trimmed.
fn transcript_lines(text: &str) -> Vec<&str> {
    text.lines().map(|line| line.trim_matches('\r')).collect()
}

/// The `mesh:` section of `.info` as `(name, value)` rows: the lines after the
/// `mesh:` heading that are indented by two spaces, the name ending at the first run of
/// two spaces or more.
fn info_mesh_rows(info: &str) -> Vec<(String, String)> {
    let lines = transcript_lines(info);
    let at = lines
        .iter()
        .position(|line| *line == "mesh:")
        .unwrap_or_else(|| panic!("no `mesh:` heading in .info: {info}"));
    lines[at + 1..]
        .iter()
        .take_while(|line| line.starts_with("  "))
        .map(|line| {
            let body = &line[2..];
            let name_end = body.find("  ").unwrap_or(body.len());
            (
                body[..name_end].to_string(),
                body[name_end..].trim().to_string(),
            )
        })
        .collect()
}

/// Cold start with a node on and nobody heard: the listings `.mesh` draws as tables and
/// the lines it keeps plain, through the real binary and a pty. The bare `.mesh config show` is
/// ONE `key` / `value` table that holds every `mesh:` row `.info` prints (same names, same
/// order, minus the `interfaces[i]` settings rows a running node replaces with its own),
/// then `reach`, then the node facts from `identity` to the `propagation_nodes` rows, with
/// the one `interfaces[0]` row carrying the relay's label and `connected`; `.info` itself
/// keeps its padded `mesh:` rows. `.mesh people list` and `.mesh access requests` with
/// nothing heard are plain sentences, not empty tables. `.mesh files list` prints its
/// heading, then a `kind` / `pattern` / `layer` / `note` table; `--effective` prints its
/// heading, then a `path` / `verdict` table with the verdict `shared` for a fetchable file
/// and the three refusal words a real tree earns (`built-in deny`, `denied`,
/// `protected`). `.mesh messaging sync` prints its progress line, then an empty line,
/// then its result (here the no-node refusal). Every table is narrower than the terminal.
#[test]
fn mesh_listings_at_a_cold_prompt_are_one_bordered_table_each_and_a_progress_line_is_followed_by_an_empty_line()
 {
    let relay = SilentRelay::start();
    let probe = Probe::new("tables", true, &[relay.port]);
    let mesh_dir = probe.config_dir.join("mesh");
    fs::create_dir_all(&mesh_dir).unwrap();
    // The `.git` file is named literally and sits outside `docs/`: a glob never descends
    // into a `.git` directory, and a literal start under a glob's start is dropped as
    // reached by the outer walk, so only a literal allow with its own start puts such a
    // file in the view, where it reads `protected`.
    fs::write(
        mesh_dir.join("shares.yaml"),
        "version: 1\nallow:\n- pattern: docs/**\n- pattern: vendor/.git/HEAD\ndeny:\n- pattern: docs/secret.md\n",
    )
    .unwrap();
    let docs = probe.home_dir.join("docs");
    fs::create_dir_all(&docs).unwrap();
    fs::write(docs.join("guide.md"), "guide\n").unwrap();
    fs::write(docs.join("secret.md"), "secret\n").unwrap();
    fs::write(docs.join(".env"), "TOKEN=x\n").unwrap();
    let nested_git = probe.home_dir.join("vendor").join(".git");
    fs::create_dir_all(&nested_git).unwrap();
    fs::write(nested_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();

    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");

    // `.mesh config show`: one table, settings first, `reach`, then the node facts.
    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    let table = boxed_table(".mesh config show", &info);
    assert!(
        table.width <= usize::from(TERMINAL_COLUMNS),
        "the table is sized to the terminal ({} columns): {} wide\n{info}",
        TERMINAL_COLUMNS,
        table.width
    );
    assert_eq!(table.header(), ["key", "value"], "{info}");
    let keys = table.keys();
    assert_eq!(keys[0], "enabled", "{info}");
    assert_eq!(table.value("enabled"), "true", "{info}");
    let reach = keys
        .iter()
        .position(|key| *key == "reach")
        .unwrap_or_else(|| panic!("{info}"));
    let identity = keys
        .iter()
        .position(|key| *key == "user hash")
        .unwrap_or_else(|| panic!("{info}"));
    assert!(
        reach < identity,
        "`reach` sits between the settings and the node facts: {keys:?}"
    );
    assert_eq!(
        table.value("reach"),
        format!(
            "via rnsd at 127.0.0.1:{} - rnstatus shows what it reaches",
            relay.port
        ),
        "{info}"
    );
    assert!(
        !keys.contains(&"node") && !keys.contains(&"selection"),
        "no schema rows while the node is on: {keys:?}"
    );
    assert_eq!(
        table.value("interfaces[0]"),
        format!("private 127.0.0.1:{}  connected", relay.port),
        "the running node's interface row replaces the settings row: {info}"
    );
    assert!(table.value("joined").ends_with(" ago"), "{info}");
    assert_eq!(
        table.value("last announce"),
        "never (announce is off)",
        "the probe's config has announce: false: {info}"
    );
    assert_eq!(table.value("propagation_nodes"), "none heard yet", "{info}");
    assert_eq!(
        table.value("envoy memory"),
        "0 conversations, 0 users",
        "the memory is on by default and the fresh store is empty: {info}"
    );
    assert!(
        keys[keys.len() - 1].starts_with("propagation_nodes"),
        "{info}"
    );
    let mut unique = keys.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), keys.len(), "every key once: {keys:?}");
    assert!(
        !transcript_lines(&info)
            .iter()
            .any(|line| line.starts_with("  enabled") || line.starts_with("node:")),
        "the padded rows are gone and nothing says the node is off: {info}"
    );

    // `.info` keeps its padded `mesh:` rows, and `.mesh config show` carries the same rows in
    // the same order ahead of `reach`.
    let dot_info = command_text(
        &mut session,
        ".info",
        "envoy_memory.ttl_hours",
        SESSION_PROMPT,
    );
    assert!(!dot_info.contains('┌'), ".info draws no table: {dot_info}");
    let padded = info_mesh_rows(&dot_info);
    assert!(padded.len() > 10, "{dot_info}");
    assert_eq!(
        padded[0],
        ("enabled".to_string(), "true".to_string()),
        "{dot_info}"
    );
    assert!(
        padded.iter().any(|(name, _)| name == "interfaces[0]"),
        ".info lists the configured interfaces whatever the node does: {dot_info}"
    );
    let padded_names: Vec<&str> = padded
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !name.starts_with("interfaces["))
        .collect();
    let settings_keys: Vec<&str> = keys[..reach]
        .iter()
        .copied()
        .filter(|key| !key.starts_with("interfaces["))
        .collect();
    assert_eq!(
        settings_keys, padded_names,
        "`.mesh config show` holds every `mesh:` row of `.info`, in its order\n{info}\n{dot_info}"
    );
    for (name, value) in &padded {
        if name.starts_with("interfaces[") {
            continue;
        }
        assert_eq!(
            table.value(name),
            value,
            "the `{name}` row reads the same on both surfaces"
        );
    }

    // Nothing heard: plain sentences, no table.
    let peers = command_text(
        &mut session,
        ".mesh people list",
        NO_PEERS_PATTERN,
        SESSION_PROMPT,
    );
    assert!(!peers.contains('┌'), "{peers}");
    let knocks = command_text(
        &mut session,
        ".mesh access requests",
        r"No requests to be trusted\.",
        SESSION_PROMPT,
    );
    assert!(!knocks.contains('┌'), "{knocks}");

    // `.mesh files list`: heading, then the rules table.
    let shares = command_text(
        &mut session,
        ".mesh files list",
        "every trusted session",
        SESSION_PROMPT,
    );
    let table = boxed_table(".mesh files list", &shares);
    assert!(table.width <= usize::from(TERMINAL_COLUMNS), "{shares}");
    assert_eq!(
        table.header(),
        ["kind", "pattern", "layer", "note"],
        "{shares}"
    );
    assert_eq!(
        table.body(),
        [
            ["allow", "docs/**", "global", "every trusted session"],
            [
                "allow",
                "vendor/.git/HEAD",
                "global",
                "every trusted session",
            ],
            ["deny", "docs/secret.md", "global", ""],
        ],
        "{shares}"
    );
    let lines = transcript_lines(&shares);
    let top = lines.iter().position(|line| line.starts_with('┌')).unwrap();
    assert!(
        lines[top - 1].starts_with("Share rules (global ")
            && lines[top - 1].ends_with("(absent)):"),
        "the heading sits right above the table: {:?}",
        lines[top - 1]
    );

    // `.mesh files list --effective`: heading, then the path / verdict table.
    let effective = command_text(
        &mut session,
        ".mesh files list --effective",
        "denied",
        SESSION_PROMPT,
    );
    let table = boxed_table(".mesh files list --effective", &effective);
    assert_eq!(table.header(), ["path", "verdict"], "{effective}");
    // Path order; one verdict word per row, blank for none: the built-in deny on the
    // dotfile, the fetchable guide, the user deny, and the `.git` segment protected.
    assert_eq!(
        table.body(),
        [
            ["docs/.env", "built-in deny"],
            ["docs/guide.md", "shared"],
            ["docs/secret.md", "denied"],
            ["vendor/.git/HEAD", "protected"],
        ],
        "{effective}"
    );
    let lines = transcript_lines(&effective);
    let top = lines.iter().position(|line| line.starts_with('┌')).unwrap();
    assert!(
        lines[top - 1].starts_with("Files every trusted session can fetch from "),
        "{:?}",
        lines[top - 1]
    );

    // `.mesh messaging sync`: progress line, empty line, result.
    let sync = command_text(
        &mut session,
        ".mesh messaging sync",
        "No LXMF propagation node has announced itself",
        SESSION_PROMPT,
    );
    let lines = transcript_lines(&sync);
    let asking = lines
        .iter()
        .position(|line| {
            *line == "Asking the nearest propagation node for held messages; Ctrl-C cancels..."
        })
        .unwrap_or_else(|| panic!("no sync progress line: {sync}"));
    assert_eq!(
        lines[asking + 1],
        "",
        "an empty line parts the progress line from the result: {lines:?}"
    );
    assert!(
        lines[asking + 2].contains("No LXMF propagation node has announced itself"),
        "the result follows the empty line at once: {lines:?}"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// `spawn_repl` with the pty `columns` wide instead of the default.
fn spawn_repl_with_columns(command: Command, columns: u16) -> Target {
    let mut session = Session::spawn(command).expect("spawn coyote in a pty");
    session
        .get_process_mut()
        .set_window_size(columns, TERMINAL_ROWS)
        .expect("set pty window size");
    session.set_expect_timeout(Some(EXPECT_TIMEOUT));
    session
}

/// Cold start with the node off in a 60-column terminal: the bare `.mesh config show` table is
/// sized to the terminal, as the Commands page says, so a long value (a configured inbox
/// path under the temp dir) wraps within its row instead of running past the window; the
/// wrapped row still reads as one record; and with the node off the line that says so
/// and names `.mesh on` precedes the table, which keeps the configured `interfaces[0]`
/// settings row and has no `node` row.
#[test]
fn a_narrow_terminal_wraps_the_mesh_info_table_within_its_width_while_the_node_is_off() {
    const NARROW: u16 = 60;
    let relay = SilentRelay::start();
    let probe = Probe::new("narrow", false, &[relay.port]);
    let inbox = probe
        .temp_root
        .join("an-inbox-directory-whose-name-cannot-fit-one-row-of-a-sixty-column-table");
    let config = probe.config_dir.join("config.yaml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!("  fetch:\n    inbox_dir: '{}'\n", inbox.display()));
    fs::write(&config, text).unwrap();
    let mut session = spawn_repl_with_columns(probe.command(), NARROW);
    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!startup.contains(MESH_ON_SUMMARY), "{startup:?}");

    let info = command_text(&mut session, ".mesh config show", "└", BARE_PROMPT);
    let table = boxed_table(".mesh config show (60 columns)", &info);
    assert!(
        table.width <= usize::from(NARROW),
        "the table is {} wide in a {NARROW}-column terminal:\n{info}",
        table.width
    );
    assert!(
        table.continuation_lines > 0,
        "the inbox path cannot fit a {NARROW}-column table, so some cell wraps:\n{info}"
    );
    assert_eq!(table.header(), ["key", "value"], "{info}");
    let keys = table.keys();
    assert_eq!(keys[0], "enabled", "{info}");
    assert_eq!(table.value("enabled"), "false", "{info}");
    let lines = transcript_lines(&info);
    let off_line = lines
        .iter()
        .position(|line| *line == "mesh: off - .mesh on joins")
        .unwrap_or_else(|| panic!("no node-off line: {info}"));
    let top = lines.iter().position(|line| line.starts_with('┌')).unwrap();
    assert!(
        off_line < top,
        "the node-off line precedes the table: {info}"
    );
    assert!(!keys.contains(&"node"), "{keys:?}");
    assert_eq!(
        table.value("interfaces[0]"),
        format!("private 127.0.0.1:{}", relay.port),
        "with the node off the settings row stands: {info}"
    );
    let shown_inbox = table.value("fetch.inbox_dir");
    let expected_inbox = inbox.display().to_string();
    assert_eq!(
        shown_inbox.replace(' ', ""),
        expected_inbox.replace(' ', ""),
        "a wrapped value folds back to the path it was: {info}"
    );
    assert!(
        expected_inbox.len() > usize::from(NARROW) / 2,
        "the inbox path is the value that had to wrap: {expected_inbox:?}"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Cold start over a `trust.yaml` an earlier run left: an identity trusted for all
/// destinations with one instance record bound to it. `untrust <destination>` is
/// refused in the documented sentence and the file is byte-identical afterwards,
/// dry run or not; `block <destination>` is the verb that stops serving that one
/// instance, and it leaves the identity grant standing while the deny is written and
/// the record removed; `unblock` then lifts the deny alone, the grant still standing.
#[test]
fn untrust_of_an_instance_under_an_identity_grant_refuses_at_a_cold_prompt_and_block_is_the_remedy()
{
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-grant", true, &[relay.port]);
    let dest = "ab".repeat(16);
    let id = "12".repeat(16);
    let mesh_dir = probe.config_dir.join("mesh");
    fs::create_dir_all(&mesh_dir).unwrap();
    let trust_path = mesh_dir.join("trust.yaml");
    fs::write(
        &trust_path,
        format!(
            "version: 2\n\
             identities:\n\
             \x20 {id}:\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: Ida\n\
             \x20   note: null\n\
             \x20   all_destinations: true\n\
             destinations:\n\
             \x20 {dest}:\n\
             \x20   identity: {id}\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: null\n\
             \x20   note: null\n\
             denied_destinations: {{}}\n\
             blocked_identities: {{}}\n"
        ),
    )
    .unwrap();
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    // The start seeds this node's own grant; the refusals are checked against that file.
    let at_start = fs::read(&trust_path).unwrap();
    let dir = probe.config_dir.clone();
    let own = probe.own_identity();

    let refusal = format!(
        "Ida / abababab belongs to Ida, whom you trust for every session, so revoking this session alone would change nothing. To refuse just this session, run .mesh access block session {dest}. To take back the trust in the user and every session of theirs, run .mesh access revoke user {id}."
    );
    for line in [
        format!(".mesh access revoke session {dest}"),
        format!(".mesh access revoke session {dest} --dry-run"),
        format!(".mesh access revoke session {dest} --yes"),
    ] {
        let out = trust_verb(&mut session, &line, &refusal);
        assert!(
            out.contains(&format!("Error: {refusal}")),
            "{line}: {out:?}"
        );
        assert!(
            !out.contains("This revokes") && !out.contains("Revoke Ida"),
            "{line}: refused before any preview or prompt: {out:?}"
        );
        assert_eq!(
            fs::read(&trust_path).unwrap(),
            at_start,
            "{line}: the refusal writes nothing"
        );
    }

    // `block session` is the named remedy: the deny is written, the record goes, the
    // grant for every session stands, and the line names the user it leaves unchanged.
    let expected = format!(
        "Blocked Ida / abababab: it is refused and its requests to be trusted are ignored (Ida otherwise unchanged). .mesh access unblock session {dest} lifts it."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access block session {dest} --yes"),
        &expected,
    );
    assert!(
        out.contains("This blocks Ida / abababab: it is refused and its requests to be trusted are ignored, and any trust you gave it goes; Ida is otherwise unchanged."),
        "{out:?}"
    );
    assert!(out.contains("The trust you gave it is gone."), "{out:?}");
    assert_eq!(
        trust_file_keys(&dir, "denied_destinations"),
        vec![dest.clone()]
    );
    assert!(trust_file_keys(&dir, "destinations").is_empty());
    assert_eq!(
        foreign_trust_file_keys(&dir, "identities", &own),
        vec![id.clone()]
    );
    assert!(trust_file_keys(&dir, "blocked_identities").is_empty());

    // `unblock session` lifts the deny only: the grant still stands, no record returns,
    // and with the record gone and the peer unheard nothing binds the hash to the user,
    // so the line says the grant covers it once it is heard or asks to be trusted.
    let expected = format!(
        "Unblocked unnamed / abababab; its user is not known yet; once it is heard or asks to be trusted, trusting every session of that user covers it, otherwise .mesh access trust session {dest} does."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access unblock session {dest} --yes"),
        &expected,
    );
    assert!(!out.contains("Error:"), "{out:?}");
    assert!(trust_file_keys(&dir, "denied_destinations").is_empty());
    assert!(trust_file_keys(&dir, "destinations").is_empty());
    assert_eq!(
        foreign_trust_file_keys(&dir, "identities", &own),
        vec![id.clone()]
    );

    // The verb that line names asks the mesh for the unheard hash first; nothing answers,
    // so the grant stands and no record is written.
    let expected = format!(
        "Session {} did not answer within 5 s: it may not be running, it may be on a network you have not joined, or it may not have announced itself yet (after a relay restart nothing can reach it until it does). Check the hash, or wait until it shows in `.mesh people list`.",
        &dest[..8]
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access trust session {dest} --yes"),
        &expected,
    );
    assert!(out.contains(&format!("Error: {expected}")), "{out:?}");
    assert!(trust_file_keys(&dir, "destinations").is_empty());
    assert_eq!(
        foreign_trust_file_keys(&dir, "identities", &own),
        vec![id.clone()]
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Whether `trust.yaml` grants identity `id` every destination (`None` when the
/// identity is not on file).
fn identity_grants_all(config_dir: &Path, id: &str) -> Option<bool> {
    let text = fs::read_to_string(config_dir.join("mesh").join("trust.yaml")).ok()?;
    let file: serde_yaml::Value = serde_yaml::from_str(&text).expect("trust.yaml parses");
    file["identities"][id]["all_destinations"].as_bool()
}

/// Cold start over a `trust.yaml` an earlier run left: a user trusted for every session
/// with two session records bound to them, one of them blocked. `revoke user` is a dry
/// run until its own token comes back, and then takes back the grant AND the trusted
/// record, while the blocked record and its block stay and the user stays on file known
/// but not trusted (granting nothing), and the line says so. With nothing left to take
/// back a second `revoke user` is refused in the documented sentence and writes nothing;
/// `forget user` is what erases the user with the block.
#[test]
fn revoke_user_at_a_cold_prompt_takes_the_grant_and_the_bound_records_and_keeps_them_known() {
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-grant-only", true, &[relay.port]);
    let dest_a = "ab".repeat(16);
    let dest_b = "ba".repeat(16);
    let id = "12".repeat(16);
    let mesh_dir = probe.config_dir.join("mesh");
    fs::create_dir_all(&mesh_dir).unwrap();
    let trust_path = mesh_dir.join("trust.yaml");
    fs::write(
        &trust_path,
        format!(
            "version: 2\n\
             identities:\n\
             \x20 {id}:\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: Ida\n\
             \x20   note: null\n\
             \x20   all_destinations: true\n\
             destinations:\n\
             \x20 {dest_a}:\n\
             \x20   identity: {id}\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: null\n\
             \x20   note: null\n\
             \x20 {dest_b}:\n\
             \x20   identity: {id}\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: null\n\
             \x20   note: null\n\
             denied_destinations:\n\
             \x20 {dest_b}:\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   note: null\n\
             blocked_identities: {{}}\n"
        ),
    )
    .unwrap();
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    // The start seeds this node's own grant; the dry runs are checked against that file.
    let at_start = fs::read(&trust_path).unwrap();
    let dir = probe.config_dir.clone();
    let own = probe.own_identity();
    let token = "revoke-12121212";
    let bound_both = |label: &str| {
        let mut destinations = trust_file_keys(&dir, "destinations");
        destinations.sort();
        let mut expected = vec![dest_a.clone(), dest_b.clone()];
        expected.sort();
        assert_eq!(destinations, expected, "{label}: both records stay");
        assert_eq!(
            trust_file_keys(&dir, "denied_destinations"),
            vec![dest_b.clone()],
            "{label}: the deny stays"
        );
        assert!(
            trust_file_keys(&dir, "blocked_identities").is_empty(),
            "{label}"
        );
    };

    // The dry run (bare and `--dry-run`) previews the grant and the two sessions it
    // takes back, names the token, and writes nothing.
    let dry_tail = format!(
        "This was a dry run; nothing changed. To revoke, run: .mesh access revoke user {id} --confirm {token}"
    );
    for line in [
        format!(".mesh access revoke user {id}"),
        format!(".mesh access revoke user {id} --dry-run"),
    ] {
        let out = trust_verb(&mut session, &line, &dry_tail);
        assert!(out.contains("Revoking Ida takes back:"), "{line}: {out:?}");
        assert!(
            out.contains("  the trust in every session of Ida, now and later"),
            "{line}: {out:?}"
        );
        assert!(
            out.contains("  Ida / abababab  last seen ") && out.contains(&format!("  {dest_a}")),
            "{line}: {out:?}"
        );
        assert!(
            out.contains("  (1 session of theirs is blocked, and stays so)")
                && !out.contains(&format!("  {dest_b}")),
            "{line}: the blocked session is not taken back, and the line says it stays blocked: {out:?}"
        );
        assert!(
            out.contains("Ida stays known but not trusted: they cannot message you or use anything you share, and when they ask to be trusted again, .mesh access requests lists it."),
            "{line}: {out:?}"
        );
        assert!(!out.contains("Error:"), "{line}: {out:?}");
        bound_both(&line);
        assert_eq!(
            fs::read(&trust_path).unwrap(),
            at_start,
            "{line}: a dry run writes nothing"
        );
    }

    // `--yes` is not the token for a user-wide verb; the wrong token is refused too.
    for (line, expected) in [
        (
            format!(".mesh access revoke user {id} --yes"),
            "`.mesh access revoke user` takes `--confirm revoke-<user-short>` from a dry run, not `--yes`.".to_string(),
        ),
        (
            format!(".mesh access revoke user {id} --confirm revoke-nope"),
            format!(
                "'revoke-nope' is not the token for Ida; run .mesh access revoke user {id} --confirm {token}"
            ),
        ),
    ] {
        let out = trust_verb(&mut session, &line, &expected);
        assert!(out.contains("Error:"), "{line}: {out:?}");
        assert_eq!(fs::read(&trust_path).unwrap(), at_start, "{line}: a refusal writes nothing");
    }

    // The token takes back the grant and the trusted record; the blocked one stays.
    let expected = format!(
        "Revoked Ida: the trust in every session of theirs and in 1 session on its own is gone. Ida stays known but not trusted: they cannot message you or use anything you share, and when they ask to be trusted again, .mesh access requests lists it. Their name and what your envoy remembers of them stay; .mesh access forget user {id} erases those too. .mesh access trust user {id} trusts them again."
    );
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke user {id} --confirm {token}"),
        &expected,
    );
    assert!(!out.contains("Error:"), "{out:?}");
    assert_eq!(
        identity_grants_all(&dir, &id),
        Some(false),
        "the user stays on file, known but granting nothing"
    );
    assert_eq!(
        trust_file_keys(&dir, "destinations"),
        vec![dest_b.clone()],
        "the trusted record went with the grant; the blocked one stays"
    );
    assert_eq!(
        trust_file_keys(&dir, "denied_destinations"),
        vec![dest_b.clone()],
        "the block stays"
    );
    let after_untrust = fs::read(&trust_path).unwrap();
    assert_ne!(after_untrust, at_start);

    // With nothing left to take back, `revoke user` is refused in the documented
    // sentence before any prompt, and the file is byte-identical afterwards.
    let refusal = format!(
        "Ida is known but not trusted already: no grant and no trusted session is recorded for them, so there is nothing to revoke. .mesh access trust user {id} trusts them, .mesh access forget user {id} erases them."
    );
    for line in [
        format!(".mesh access revoke user {id}"),
        format!(".mesh access revoke user {id} --confirm {token}"),
    ] {
        let out = trust_verb(&mut session, &line, &refusal);
        assert!(
            out.contains(&format!("Error: {refusal}")),
            "{line}: {out:?}"
        );
        assert!(
            !out.contains("Revoking Ida"),
            "{line}: refused before any preview: {out:?}"
        );
        assert_eq!(
            fs::read(&trust_path).unwrap(),
            after_untrust,
            "{line}: the refusal writes nothing"
        );
    }

    // `forget user` is the verb that erases the user with the block; it takes its own
    // token.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id} --confirm forget-12121212"),
        "Forgot Ida",
    );
    assert!(!out.contains("Error:"), "{out:?}");
    for section in [
        "identities",
        "destinations",
        "denied_destinations",
        "blocked_identities",
    ] {
        assert!(
            foreign_trust_file_keys(&dir, section, &own).is_empty(),
            "after forget user: {section} must be empty"
        );
    }

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Cold start with a seeded list that trusts one session on its own: the user entry
/// grants nothing and exists only to bind the record. `revoke session` removes that
/// record alone and says the user stays known; the entry it leaves behind holds no grant
/// and names no session, so `revoke user` has nothing left to take back and refuses,
/// writing nothing. `forget user` erases the entry, after which `revoke user` is refused
/// as a user the list does not hold.
#[test]
fn revoke_of_the_last_session_keeps_the_user_known_and_revoke_user_has_nothing_left() {
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-binding-only", true, &[relay.port]);
    let dest = "ab".repeat(16);
    let id = "12".repeat(16);
    let mesh_dir = probe.config_dir.join("mesh");
    fs::create_dir_all(&mesh_dir).unwrap();
    let trust_path = mesh_dir.join("trust.yaml");
    fs::write(
        &trust_path,
        format!(
            "version: 2\n\
             identities:\n\
             \x20 {id}:\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: Ida\n\
             \x20   note: null\n\
             \x20   all_destinations: false\n\
             destinations:\n\
             \x20 {dest}:\n\
             \x20   identity: {id}\n\
             \x20   added_at: '2026-01-01T00:00:00Z'\n\
             \x20   last_seen_at: '2026-01-01T00:00:00Z'\n\
             \x20   label: null\n\
             \x20   note: null\n\
             denied_destinations: {{}}\n\
             blocked_identities: {{}}\n"
        ),
    )
    .unwrap();
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    // The start seeds this node's own grant; the dry run is checked against that file.
    let at_start = fs::read(&trust_path).unwrap();
    let dir = probe.config_dir.clone();
    let own = probe.own_identity();
    // The dry run of the session revoke previews the record going and writes nothing.
    let preview = "This revokes Ida / abababab: it can no longer message you, ask your envoy or fetch your files; Ida stays known, so they can ask again and you will see the request. A request from it to be trusted is listed by .mesh access requests again.";
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke session {dest} --dry-run"),
        preview,
    );
    assert!(
        out.contains("This was a dry run; nothing changed."),
        "{out:?}"
    );
    assert_eq!(
        fs::read(&trust_path).unwrap(),
        at_start,
        "a dry run writes nothing"
    );

    // `--yes` removes the record alone: the user entry stays, granting nothing.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke session {dest} --yes"),
        "Revoked Ida / abababab: Ida stays known and can ask again. A request from it to be trusted is listed by .mesh access requests again.",
    );
    assert!(!out.contains("Error:"), "{out:?}");
    assert!(
        trust_file_keys(&dir, "destinations").is_empty(),
        "the destination record is gone"
    );
    assert_eq!(
        foreign_trust_file_keys(&dir, "identities", &own),
        vec![id.clone()]
    );
    assert_eq!(identity_grants_all(&dir, &id), Some(false));
    assert!(trust_file_keys(&dir, "denied_destinations").is_empty());
    let after_untrust = fs::read(&trust_path).unwrap();

    // A second revoke of the same hash is the teaching error for a session the list
    // does not hold, naming block and trust; nothing is written.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke session {dest}"),
        &format!(
            "unnamed / abababab is not trusted, so there is nothing to revoke; .mesh access block session {dest} blocks it, .mesh access trust session {dest} trusts it."
        ),
    );
    assert!(out.contains("Error:"), "{out:?}");
    assert_eq!(fs::read(&trust_path).unwrap(), after_untrust);

    // The user is known but not trusted: `revoke user` has nothing to take back, says
    // so before any preview, and writes nothing.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke user {id}"),
        &format!(
            "Ida is known but not trusted already: no grant and no trusted session is recorded for them, so there is nothing to revoke. .mesh access trust user {id} trusts them, .mesh access forget user {id} erases them."
        ),
    );
    assert!(out.contains("Error:"), "{out:?}");
    assert!(!out.contains("Revoking Ida"), "{out:?}");
    assert_eq!(fs::read(&trust_path).unwrap(), after_untrust);

    // `forget user` erases the entry; the user is a stranger.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access forget user {id} --confirm forget-12121212"),
        "Forgot Ida: trust, blocks, requests to be trusted, names, remembered attachments and envoy memory erased; they are a stranger again.",
    );
    assert!(!out.contains("Error:"), "{out:?}");
    for section in [
        "identities",
        "destinations",
        "denied_destinations",
        "blocked_identities",
    ] {
        assert!(
            foreign_trust_file_keys(&dir, section, &own).is_empty(),
            "after forget user: {section} must be empty"
        );
    }
    let emptied = fs::read(&trust_path).unwrap();

    // `revoke user` is now refused as a user the list does not hold, and writes nothing.
    let out = trust_verb(
        &mut session,
        &format!(".mesh access revoke user {id} --confirm revoke-12121212"),
        &format!(
            "12121212 is not trusted, so there is nothing to revoke; .mesh access trust user {id} trusts every session of theirs, .mesh access block user {id} blocks them."
        ),
    );
    assert!(out.contains("Error:"), "{out:?}");
    assert_eq!(fs::read(&trust_path).unwrap(), emptied);

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Cold start, a trust verb writes `trust.yaml`, the process exits, and a second cold
/// start over the same directory reads the file back. The writer prepends a comment
/// header that explains the file to whoever opens it; the header is comment lines only,
/// says what each section holds, and the reader on the next start parses the file as if
/// the header were not there: the blocked instance is still `blocked (session)` in
/// `.mesh people list`, which ends on the line pointing at the people help that names
/// the five standings, and the next write keeps the header in place.
#[test]
fn the_trust_file_header_survives_a_cold_restart_and_the_block_is_read_back() {
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-header-restart", true, &[relay.port]);
    let dest = "cd".repeat(16);
    let trust_path = probe.config_dir.join("mesh").join("trust.yaml");
    let legend = "`.mesh people help` says what the columns, states and names mean.";

    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    trust_verb(
        &mut session,
        &format!(".mesh access block session {dest} --yes"),
        &format!(
            "Blocked unnamed / cdcdcdcd: it is refused and its requests to be trusted are ignored. .mesh access unblock session {dest} lifts it."
        ),
    );
    let written = fs::read_to_string(&trust_path).unwrap();
    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");

    // The header: comment lines first, ASCII, one per explained section, then the YAML.
    assert!(written.starts_with("# "), "{written}");
    let header: Vec<&str> = written
        .lines()
        .take_while(|line| line.starts_with('#'))
        .collect();
    assert!(header.len() >= 5, "{written}");
    assert!(header.iter().all(|line| line.is_ascii()), "{written}");
    for section in [
        "version:",
        "identities:",
        "destinations:",
        "denied_destinations:",
        "blocked_identities:",
    ] {
        assert!(
            header.iter().any(|line| line.contains(section)),
            "the header does not explain {section}: {written}"
        );
    }
    let first_yaml = written
        .lines()
        .find(|line| !line.starts_with('#'))
        .unwrap_or_default();
    assert_eq!(first_yaml, "version: 2", "{written}");
    assert!(!written.contains("\u{feff}"), "{written:?}");

    // Second cold start over the same directory: the file is read, the block stands,
    // the legend is printed, and nothing was rewritten by reading.
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    assert_eq!(
        fs::read_to_string(&trust_path).unwrap(),
        written,
        "starting the node must not rewrite the trust file"
    );
    let peers = trust_verb(&mut session, ".mesh people list", "cdcdcdcd");
    let row = peers
        .lines()
        .find(|line| line.contains("cdcdcdcd"))
        .unwrap_or_else(|| panic!("no peers row for the blocked destination: {peers:?}"));
    assert!(row.contains("blocked (session)"), "{row:?}");
    assert!(!row.contains("denied"), "{row:?}");
    assert!(peers.contains(legend), "{peers:?}");

    // The next write keeps the header: unblock rewrites the file, header first.
    trust_verb(
        &mut session,
        &format!(".mesh access unblock session {dest} --yes"),
        "Unblocked unnamed / cdcdcdcd;",
    );
    let rewritten = fs::read_to_string(&trust_path).unwrap();
    assert!(rewritten.starts_with(&header.join("\n")), "{rewritten}");
    assert!(trust_file_keys(&probe.config_dir, "denied_destinations").is_empty());

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// The upgrade path: a `trust.yaml` written by a build before the header existed is
/// the same YAML with no comment lines in front (the header added no key). Planted
/// before a cold start, it loads with the same standing (`blocked (session)` in
/// `.mesh people list`), starting the node does not rewrite it, and the first write after
/// the upgrade puts the header in front while keeping every section the old file had.
/// Along the way a cold `.mesh access requests` with nothing dropped prints no drop line.
#[test]
fn a_header_less_trust_file_from_an_older_build_loads_and_gains_the_header_on_its_first_write() {
    let relay = SilentRelay::start();
    let probe = Probe::new("trust-header-upgrade", true, &[relay.port]);
    let dest = "cd".repeat(16);
    let id = "ef".repeat(16);
    let trust_path = probe.config_dir.join("mesh").join("trust.yaml");

    // First cold start writes a current-format file (header + YAML) with one block.
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    trust_verb(
        &mut session,
        &format!(".mesh access block session {dest} --yes"),
        &format!(
            "Blocked unnamed / cdcdcdcd: it is refused and its requests to be trusted are ignored. .mesh access unblock session {dest} lifts it."
        ),
    );
    let current = fs::read_to_string(&trust_path).unwrap();
    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");

    // The older build's file: the same YAML with no comment lines in front.
    let header: Vec<&str> = current
        .lines()
        .take_while(|line| line.starts_with('#'))
        .collect();
    assert!(!header.is_empty(), "{current}");
    let mut older: String = current
        .lines()
        .skip_while(|line| line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    older.push('\n');
    assert!(older.starts_with("version: 2\n"), "{older}");
    assert!(!older.contains('#'), "{older}");
    fs::write(&trust_path, &older).unwrap();

    // Second cold start over the older file: it loads, nothing is rewritten by
    // reading, the block stands under the same label, and a cold `.mesh access requests`
    // reports no drops.
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    assert!(
        !startup.contains("trust.yaml") && !startup.contains("Error"),
        "an older trust file must load silently: {startup:?}"
    );
    probe.wait_for_marker("MESH_STARTED");
    assert_eq!(
        fs::read_to_string(&trust_path).unwrap(),
        older,
        "starting the node must not rewrite an older trust file"
    );
    let peers = trust_verb(&mut session, ".mesh people list", "cdcdcdcd");
    let row = peers
        .lines()
        .find(|line| line.contains("cdcdcdcd"))
        .unwrap_or_else(|| panic!("no peers row for the blocked destination: {peers:?}"));
    assert!(row.contains("blocked (session)"), "{row:?}");
    let knocks = trust_verb(
        &mut session,
        ".mesh access requests",
        "No requests to be trusted.",
    );
    assert!(
        !knocks.contains("dropped in the last") && !knocks.contains("rate limit"),
        "nothing was dropped, so no drop line: {knocks:?}"
    );

    // The first write after the upgrade: the header goes in front, the old section
    // survives next to the new one, and the YAML still parses as version 2.
    trust_verb(
        &mut session,
        &format!(".mesh access block user {id} --yes"),
        "Blocked efefefef: every session of theirs is refused.",
    );
    let upgraded = fs::read_to_string(&trust_path).unwrap();
    assert!(
        upgraded.starts_with(&header.join("\n")),
        "the first write after the upgrade must put the header in front: {upgraded}"
    );
    assert_eq!(
        trust_file_keys(&probe.config_dir, "denied_destinations"),
        vec![dest.clone()],
        "{upgraded}"
    );
    assert_eq!(
        trust_file_keys(&probe.config_dir, "blocked_identities"),
        vec![id.clone()],
        "{upgraded}"
    );
    assert!(
        upgraded
            .lines()
            .filter(|line| line.starts_with('#'))
            .count()
            == header.len(),
        "the header is written once, not stacked: {upgraded}"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// The seconds in an `<n>s ago` / `<n>m ago` age or a `<n>s` / `<n>m` / `<n>h` span the
/// info table prints; `None` for any other shape.
fn seconds_of(text: &str) -> Option<u64> {
    let span = text.strip_suffix(" ago").unwrap_or(text);
    let (digits, unit) = span.split_at(span.len().checked_sub(1)?);
    let n: u64 = digits.parse().ok()?;
    match unit {
        "s" => Some(n),
        "m" => Some(n * 60),
        "h" => Some(n * 3600),
        _ => None,
    }
}

/// Cold start with `announce: true` and the node on, through the real binary and a pty:
/// the bare `.mesh config show` table reads `joined` as an age and `last announce` as the start
/// announce's age with the heartbeat's first tick one period (61 minutes) away, so a fresh
/// node reads `<n>s ago (next in 1h)`; a fresh identity with nothing marked shows no
/// `earlier user hashes` and no `key changes` row, and no `node` or `selection` row either,
/// the node facts running in the fixed order from `user hash` to `propagation_nodes`. After a
/// typed `.mesh off --yes` the same command prints the `mesh: off - .mesh on joins` line
/// before a table that keeps the configured `interfaces[0]` row, ends on `reach` keyed on the
/// config (the loopback relay reads as the local rnsd), and holds no node fact.
#[test]
fn an_announcing_node_reads_its_start_announce_with_the_first_tick_a_period_away_and_off_keeps_only_the_settings()
 {
    let relay = SilentRelay::start();
    let probe = Probe::new("announcing", true, &[relay.port]).with_announce();
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");

    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    assert!(
        !transcript_lines(&info)
            .iter()
            .any(|line| line.starts_with("node:")),
        "nothing says the node is off while it is on: {info}"
    );
    let table = boxed_table(".mesh config show", &info);
    let keys = table.keys();
    let identity = keys
        .iter()
        .position(|key| *key == "user hash")
        .unwrap_or_else(|| panic!("{info}"));
    assert_eq!(
        &keys[identity..],
        [
            "user hash",
            "session hash",
            "session id",
            "interfaces[0]",
            "joined",
            "last announce",
            "envoy memory",
            "propagation_nodes",
        ],
        "the node facts in the fixed order, the two history rows hidden while empty: {info}"
    );
    assert_eq!(
        table.value("interfaces[0]"),
        format!("private 127.0.0.1:{}  connected", relay.port),
        "{info}"
    );
    let joined =
        seconds_of(table.value("joined")).unwrap_or_else(|| panic!("`joined` is an age: {info}"));
    assert!(joined < 3600, "a node that just joined: {info}");
    let last_announce = table.value("last announce");
    let (age, next) = last_announce
        .split_once(" (next in ")
        .and_then(|(age, rest)| Some((age, rest.strip_suffix(')')?)))
        .unwrap_or_else(|| panic!("`<age> (next in <span>)`: {info}"));
    let announced =
        seconds_of(age).unwrap_or_else(|| panic!("the start announce's age, not `never`: {info}"));
    assert!(
        announced < 3600 && announced >= joined,
        "the start announce is sent before the join is stamped: {info}"
    );
    let next = seconds_of(next).unwrap_or_else(|| panic!("`next in` is a span: {info}"));
    assert!(
        (3540..=3660).contains(&next),
        "the first heartbeat tick is one 61-minute period from the join: {info}"
    );

    // `.mesh off --yes`: the off line first, then the settings table ending on `reach`.
    let off = command_prints(
        &mut session,
        ".mesh off --yes",
        STAYS_OFF_PATTERN,
        SESSION_PROMPT,
    );
    assert!(off.contains("Mesh is off for this session"), "{off:?}");
    probe.wait_for_marker("MESH_STOPPED");
    let info_off = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    let lines = transcript_lines(&info_off);
    let off_line = lines
        .iter()
        .position(|line| *line == "mesh: off - .mesh on joins")
        .unwrap_or_else(|| panic!("no node-off line: {info_off}"));
    let top = lines
        .iter()
        .position(|line| line.starts_with('┌'))
        .unwrap_or_else(|| panic!("{info_off}"));
    assert!(
        off_line < top,
        "the node-off line precedes the table: {info_off}"
    );
    let table_off = boxed_table(".mesh config show (off)", &info_off);
    let keys_off = table_off.keys();
    assert_eq!(keys_off[0], "enabled", "{info_off}");
    assert_eq!(keys_off[keys_off.len() - 1], "reach", "{info_off}");
    assert_eq!(
        table_off.value("reach"),
        format!(
            "via rnsd at 127.0.0.1:{} - rnstatus shows what it reaches",
            relay.port
        ),
        "{info_off}"
    );
    assert_eq!(
        table_off.value("interfaces[0]"),
        format!("private 127.0.0.1:{}", relay.port),
        "the configured interface row, no state: {info_off}"
    );
    for fact in [
        "node",
        "user hash",
        "session hash",
        "session id",
        "joined",
        "last announce",
        "envoy memory",
        "propagation_nodes",
        "selection",
    ] {
        assert!(
            !keys_off.contains(&fact),
            "no node fact while off: {fact} in {keys_off:?}"
        );
    }

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// `.mesh envoy dismiss` at a cold prompt, through the real binary and a pty, with the asker
/// never heard and untrusted. An unknown id is refused naming the lists that hold
/// questions before any block. Two stale rows planted in the instance's inbound store
/// (eight days old, one question and one access request) are swept at the top of the
/// next `.mesh envoy questions`:
/// neither renders, the store loses them, and one `[mesh:message]` idle line each
/// reaches the prompt in the kind's shape, while the fresh rows end `expires in 6d`.
/// An access id is sent to `files grant`/`files refuse`. The default dismissal prints the block,
/// `Telling <dest8> that you declined over the mesh...`, an empty line, and since the
/// peer is untrusted the `Could not tell ... stays pending. Retry, or ... --silent.`
/// line, with the question still filed; `--silent` then removes it with nothing sent.
/// `--all --yes` lists the one left by its full id, tells its one asker, fails in place
/// and sums up `Dismissed 0 ... 1 could not be told and stay pending: <id>`; `--all
/// --dry-run` lists it and changes nothing; `--all --silent --yes` removes it and
/// leaves the access request; with the node off every form is refused by the `.mesh on`
/// teaching line before any block or list.
#[test]
fn dismiss_at_a_cold_prompt_refuses_tells_or_stays_silent_and_pending_sweeps_the_expired() {
    const DRY_RUN_LINE: &str = "This was a dry run; nothing changed.";
    let relay = SilentRelay::start();
    let probe = Probe::new("dismiss-cold", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");

    let unknown = "No open question has id nope. `.mesh envoy questions` and `.mesh messaging sent` list the ones you know about.";
    let (_, refused) = command_row_and_transcript(
        &mut session,
        ".mesh envoy dismiss nope",
        &literally(unknown),
        SESSION_PROMPT,
    );
    assert!(
        !refused.contains("Telling ")
            && !refused.contains("Dismissed ")
            && !refused.contains("awaiting your answer"),
        "an unknown id prints no block and no notice: {refused:?}"
    );

    let (mesh_dir, instance_id) = mesh_cache_dir_and_instance_id(&probe.temp_root);
    let asker = "3c4d5e6f".repeat(4);
    let dest8 = &asker[..8];
    let who = format!("7d8e9fa0 / {dest8}");
    let q1 = "aa11bb22".repeat(4);
    let q2 = "cc33dd44".repeat(4);
    let acc = "ee55ff66".repeat(4);
    let old_q = "0a1b2c3d".repeat(4);
    let old_a = "4e5f6a7b".repeat(4);
    let stamp = |ago: Duration| {
        chrono::DateTime::<chrono::Utc>::from(SystemTime::now() - ago)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let record = |id: &str, kind: &str, question: &str, received_at: String, paths: Vec<&str>| {
        serde_json::json!({
            "version": 2,
            "id": id,
            "peer_destination": asker,
            "peer_identity": "7d8e9fa0".repeat(4),
            "thread": id,
            "question": question,
            "envoy_question": "",
            "received_at": received_at,
            "kind": kind,
            "paths": paths,
            "reason": "",
        })
    };
    let fresh = stamp(Duration::from_secs(0));
    let eight_days = Duration::from_secs(8 * 86_400);
    let store = mesh_dir.join(format!("inbound-{instance_id}.jsonl"));
    fs::write(
        &store,
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            record(
                &old_a,
                "access",
                "",
                stamp(eight_days + Duration::from_secs(60)),
                vec!["src/x.rs"]
            ),
            record(
                &old_q,
                "question",
                "Still there?",
                stamp(eight_days),
                vec![]
            ),
            record(
                &q1,
                "question",
                "Can I archive the old branch?",
                fresh.clone(),
                vec![]
            ),
            record(
                &q2,
                "question",
                "Is the release note final?",
                fresh.clone(),
                vec![]
            ),
            record(&acc, "access", "", fresh, vec!["docs/plan.md"]),
        ),
    )
    .unwrap();

    // The sweep at the top of `.mesh envoy questions`: the stale pair goes, one idle line
    // each.
    let header_head = format!("awaiting your answer . {who} . asked ");
    let access_header = "Access requests (1)         grant: .mesh files grant <id> [--standing] . refuse: .mesh files refuse <id>";
    let entry_head = format!("{who} asked ");
    let (_, escalated) = command_row_and_transcript(
        &mut session,
        ".mesh envoy questions",
        &literally("Waiting for YOU (2)"),
        SESSION_PROMPT,
    );
    assert!(
        !escalated.contains(&old_q[..8]) && !escalated.contains(&old_a[..8]),
        "an expired row never renders: {escalated:?}"
    );
    let lines = transcript_lines(&escalated);
    let waiting_at = lines
        .iter()
        .position(|line| line.starts_with("Waiting for YOU (2)"))
        .unwrap_or_else(|| panic!("{escalated:?}"));
    let entries: Vec<&&str> = lines[waiting_at + 1..]
        .iter()
        .take_while(|line| line.starts_with("  "))
        .filter(|line| line.contains(&entry_head))
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "two fresh question entries: {escalated:?}"
    );
    let mut shown: Vec<String> = entries
        .iter()
        .map(|entry| {
            let (head, id8) = entry
                .rsplit_once(" . id ")
                .unwrap_or_else(|| panic!("{escalated:?}"));
            assert!(
                head.ends_with(" . expires in 6d") && id8.len() == 8,
                "each fresh row carries its time left: {entry:?}"
            );
            id8.to_string()
        })
        .collect();
    shown.sort_unstable();
    let mut fresh_ids = vec![q1[..8].to_string(), q2[..8].to_string()];
    fresh_ids.sort_unstable();
    assert_eq!(shown, fresh_ids, "{escalated:?}");
    let expiry = format!(
        r"\[mesh:message\](\x1b\[[0-9;]*m)* (question {} from {who} expired unanswered|access request {} from {who} expired)",
        &old_q[..8],
        &old_a[..8]
    );
    let (before, matched) = wait_for_match(&mut session, &expiry);
    let mut idle = strip_escapes(&before) + &strip_escapes(&matched);
    let question_line = format!(
        "[mesh:message] question {} from {who} expired unanswered",
        &old_q[..8]
    );
    let access_line = format!(
        "[mesh:message] access request {} from {who} expired",
        &old_a[..8]
    );
    if !(idle.contains(&question_line) && idle.contains(&access_line)) {
        let (before, matched) = wait_for_match(&mut session, &expiry);
        idle.push_str(&strip_escapes(&before));
        idle.push_str(&strip_escapes(&matched));
    }
    assert!(
        idle.contains(&question_line) && idle.contains(&access_line),
        "one expiry line per stale row, in the kind's shape: {idle:?}"
    );
    assert_eq!(
        idle.matches("expired").count(),
        2,
        "each expiry is announced once: {idle:?}"
    );
    let filed = fs::read_to_string(&store).unwrap();
    assert!(
        !filed.contains(&old_q) && !filed.contains(&old_a),
        "the sweep rewrote the store without the stale rows: {filed:?}"
    );
    for id in [&q1, &q2, &acc] {
        assert!(filed.contains(id), "{filed:?}");
    }
    let (_, requests) = command_row_and_transcript(
        &mut session,
        ".mesh files requests",
        &literally(access_header),
        SESSION_PROMPT,
    );
    assert!(
        !requests.contains(&old_q[..8]) && !requests.contains(&old_a[..8]),
        "an expired row never renders: {requests:?}"
    );
    let lines = transcript_lines(&requests);
    let access_at = lines
        .iter()
        .position(|line| *line == access_header)
        .unwrap_or_else(|| panic!("{requests:?}"));
    let access_entry = lines[access_at + 1];
    assert!(
        access_entry.starts_with(&format!("  1. {entry_head}"))
            && access_entry.ends_with(&format!(" ago . expires in 6d . id {}", &acc[..8])),
        "{requests:?}"
    );
    // A second listing sweeps nothing more.
    let (lists, again) = open_lists(&mut session, SESSION_PROMPT);
    assert!(
        transcript_lines(&lists).contains(&access_header),
        "{lists:?}"
    );
    assert!(!again.contains("expired"), "{again:?}");

    // An access id is refused before any block, naming the verbs that decide it.
    let (_, teach) = command_row_and_transcript(
        &mut session,
        &format!(".mesh envoy dismiss {acc}"),
        &literally(&format!(
            "`{acc}` is an access request, not a question; decide it with `.mesh files grant {acc}` or `.mesh files refuse {acc}`"
        )),
        SESSION_PROMPT,
    );
    assert!(
        !teach.contains("access request . ") && !teach.contains("Dismissed "),
        "{teach:?}"
    );

    // The default dismissal: block, notice, empty line, then the failure that keeps it
    // filed (the asker is untrusted, so the refused reply cannot go out).
    session.send(format!(".mesh envoy dismiss {q1}\r")).unwrap();
    let (before, matched) = wait_for_match(
        &mut session,
        &literally(&format!(
            "Telling {dest8} that you declined over the mesh..."
        )),
    );
    let mut told = strip_escapes(&before) + &strip_escapes(&matched);
    told.push_str(&strip_escapes(&wait_for(&mut session, SESSION_PROMPT)));
    let lines = transcript_lines(&told);
    let header_at = lines
        .iter()
        .position(|line| line.starts_with(&header_head))
        .unwrap_or_else(|| panic!("the block precedes the notice: {told:?}"));
    assert!(
        lines[header_at].ends_with(&format!(" ago . id {} . expires in 6d", &q1[..8])),
        "{told:?}"
    );
    assert_eq!(
        &lines[header_at + 1..header_at + 3],
        [
            "  Can I archive the old branch?",
            format!("  answer: .mesh envoy answer {q1} \"<text>\"").as_str()
        ],
        "{told:?}"
    );
    let notice_at = lines
        .iter()
        .position(|line| line.starts_with("Telling "))
        .unwrap();
    assert!(notice_at > header_at + 2, "the block comes first: {told:?}");
    assert_eq!(
        lines[notice_at + 1],
        "",
        "an empty line follows the progress line: {told:?}"
    );
    let kept = lines[notice_at + 2..]
        .iter()
        .find(|line| line.contains("Could not tell"))
        .unwrap_or_else(|| panic!("the failure follows the empty line: {told:?}"));
    assert!(
        kept.contains(&format!("Could not tell {who} that you declined ("))
            && kept.contains("not trusted for messaging")
            && kept.ends_with(&format!(
                "); {} stays pending. Retry, or remove it without a message with .mesh envoy dismiss {q1} --silent.",
                &q1[..8]
            )),
        "{kept:?}"
    );
    assert!(!told.contains("Dismissed "), "{told:?}");
    assert!(
        fs::read_to_string(&store).unwrap().contains(&q1),
        "a failed send leaves the question filed"
    );

    // `--silent`: the block, then the removal line, nothing on the wire.
    let (_, silent) = command_row_and_transcript(
        &mut session,
        &format!(".mesh envoy dismiss {q1} --silent"),
        &literally(&format!(
            "Dismissed {} without telling {who}. .mesh envoy questions shows what is still open.",
            &q1[..8]
        )),
        SESSION_PROMPT,
    );
    let lines = transcript_lines(&silent);
    let header_at = lines
        .iter()
        .position(|line| line.starts_with(&header_head))
        .unwrap_or_else(|| panic!("the block precedes the line: {silent:?}"));
    assert_eq!(
        lines[header_at + 1],
        "  Can I archive the old branch?",
        "{silent:?}"
    );
    assert!(
        !silent.contains("Telling ") && !silent.contains("Could not tell"),
        "{silent:?}"
    );
    let filed = fs::read_to_string(&store).unwrap();
    assert!(
        !filed.contains(&q1) && filed.contains(&q2) && filed.contains(&acc),
        "{filed:?}"
    );

    // `--all --yes` with the one untold asker: the row names the question by its full
    // id, the progress line counts one asker, the empty line follows, the failure
    // prints in place, and the summary names the question by its full id with the
    // retry; the store keeps it.
    let row_head = format!("  {q2} . {who} . asked ");
    let all_stayed = format!(
        "Dismissed 0; .mesh envoy questions shows what is still open; 1 could not be told and stay pending: {q2}. Retry, or .mesh envoy dismiss --all --silent."
    );
    let (row, told_none) = command_row_and_transcript(
        &mut session,
        ".mesh envoy dismiss --all --yes",
        &literally(&all_stayed),
        SESSION_PROMPT,
    );
    assert_eq!(row, all_stayed, "{told_none:?}");
    let lines = transcript_lines(&told_none);
    let listed_at = lines
        .iter()
        .position(|line| line.starts_with(&row_head))
        .unwrap_or_else(|| panic!("the full-id row comes first: {told_none:?}"));
    let telling_at = lines
        .iter()
        .position(|line| *line == "Telling 1 asker that you declined over the mesh...")
        .unwrap_or_else(|| panic!("the progress line counts one asker: {told_none:?}"));
    assert!(listed_at < telling_at, "{told_none:?}");
    assert_eq!(lines[telling_at + 1], "", "{told_none:?}");
    let kept = lines[telling_at + 2..]
        .iter()
        .find(|line| line.contains("Could not tell"))
        .unwrap_or_else(|| panic!("the failure follows the empty line: {told_none:?}"));
    assert!(
        kept.starts_with(&format!("Could not tell {who} that you declined ("))
            && kept.ends_with(&format!(
                "); {} stays pending. Retry, or remove it without a message with .mesh envoy dismiss {q2} --silent.",
                &q2[..8]
            )),
        "{kept:?}"
    );
    assert!(
        !told_none.contains("Dismiss 1 open question"),
        "{told_none:?}"
    );
    let filed = fs::read_to_string(&store).unwrap();
    assert!(
        filed.contains(&q2) && filed.contains(&acc) && !filed.contains(&q1),
        "a send that fails leaves the question filed: {filed:?}"
    );

    // `--all --dry-run` lists what would go and changes nothing; `--all --silent --yes`
    // removes the one question and leaves the access request to grant/refuse.
    let (row, dry) = command_row_and_transcript(
        &mut session,
        ".mesh envoy dismiss --all --dry-run",
        &literally(DRY_RUN_LINE),
        SESSION_PROMPT,
    );
    assert_eq!(row, DRY_RUN_LINE, "{dry:?}");
    let lines = transcript_lines(&dry);
    let listed: Vec<&&str> = lines
        .iter()
        .filter(|line| line.starts_with("  ") && line.contains(" . asked "))
        .collect();
    assert_eq!(
        listed.len(),
        1,
        "one open question listed, never the access request: {dry:?}"
    );
    assert!(listed[0].starts_with(&row_head), "{dry:?}");
    assert!(
        !dry.contains(&acc[..8]) && !dry.contains("Dismiss 1 open"),
        "{dry:?}"
    );
    assert_eq!(
        fs::read_to_string(&store).unwrap(),
        filed,
        "a dry run changes nothing"
    );

    let all_done = "Dismissed 1; .mesh envoy questions shows what is still open.";
    let (row, all) = command_row_and_transcript(
        &mut session,
        ".mesh envoy dismiss --all --silent --yes",
        &literally(all_done),
        SESSION_PROMPT,
    );
    assert_eq!(row, all_done, "{all:?}");
    assert!(
        all.contains(&row_head)
            && !all.contains("Dismiss 1 open question")
            && !all.contains("Telling "),
        "{all:?}"
    );
    let filed = fs::read_to_string(&store).unwrap();
    assert!(!filed.contains(&q2) && filed.contains(&acc), "{filed:?}");
    let (left, _) = open_lists(&mut session, SESSION_PROMPT);
    assert!(left.ends_with("Asked by your sessions: none"), "{left:?}");
    let lines = transcript_lines(&left);
    let escalated = lines
        .iter()
        .position(|line| *line == "Waiting for YOU: none")
        .unwrap_or_else(|| panic!("{left:?}"));
    assert_eq!(lines[escalated + 1], access_header, "{left:?}");
    let nothing = command_prints(
        &mut session,
        ".mesh envoy dismiss --all --dry-run",
        &literally(
            "No open questions to dismiss; `.mesh envoy questions` lists what you know about.",
        ),
        SESSION_PROMPT,
    );
    assert!(!nothing.contains(DRY_RUN_LINE), "{nothing:?}");

    // With the node off, every form is refused by the teaching line first.
    let off = command_prints(
        &mut session,
        ".mesh off --yes",
        STAYS_OFF_PATTERN,
        SESSION_PROMPT,
    );
    assert!(off.contains("Mesh is off for this session"), "{off:?}");
    probe.wait_for_marker("MESH_STOPPED");
    let before_off = fs::read(&store).unwrap();
    for line in [
        format!(".mesh envoy dismiss {acc}"),
        format!(".mesh envoy dismiss {q2} --silent"),
        ".mesh envoy dismiss --all --dry-run".to_string(),
        ".mesh envoy dismiss --all --silent --yes".to_string(),
    ] {
        let refused = command_prints(&mut session, &line, MESH_OFF_PATTERN, SESSION_PROMPT);
        assert!(
            !refused.contains("Dismissed")
                && !refused.contains("Telling ")
                && !refused.contains("No open question")
                && !refused.contains("is an access request")
                && !refused.contains(" . asked ")
                && !refused.contains("Unknown .mesh command")
                && !refused.contains("Usage:"),
            "{line}: {refused:?}"
        );
    }
    assert_eq!(
        fs::read(&store).unwrap(),
        before_off,
        "nothing touched the store while off"
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// Cold start, mesh off, no session: `.mesh envoy brief auto|manual|off` answer at the first
/// prompt with the per-mode line (what the envoy answers peers from, config.yaml untouched,
/// the next command), and bare `.mesh envoy brief` right after leads with `brief mode: <mode>`
/// and names every section the envoy sees, present or not: under auto the digest reads
/// `none yet`, under manual `not used in manual mode`, the note names the command that
/// sets it; under off no brief is assembled and the two commands that turn it back on are
/// named. No node starts for any of it. Then `.session work` + `.mesh on --yes` previews
/// the status card and the brief on two rows of their own.
#[test]
fn brief_modes_and_the_bare_brief_before_a_turn_answer_at_a_cold_prompt() {
    const AUTO: &str = "Brief mode is auto for this session: your envoy answers other sessions from the status card, the session digest, your note and the todo list (the digest is model-written, so it spends tokens). config.yaml is not changed; the change applies at the next turn boundary. Run .mesh envoy brief to see the sections.";
    const MANUAL: &str = "Brief mode is manual for this session: your envoy answers other sessions from the status card, your note and the todo list; no model spend. config.yaml is not changed; the change applies at the next turn boundary. Run .mesh envoy brief to see the sections.";
    const OFF: &str = "Brief mode is off for this session: no brief is assembled, so your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. config.yaml is not changed; the change applies at the next turn boundary. .mesh envoy brief auto or .mesh envoy brief manual turns the brief back on.";
    const NOTE_LABEL: &str = "your note (none; .mesh envoy brief note \"text\" sets it)";
    const OFF_BARE: &str = "No brief is assembled in off mode: your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. .mesh envoy brief auto or .mesh envoy brief manual turns it back on.";

    let relay = SilentRelay::start();
    let probe = Probe::new("brief-modes-cold", false, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!startup.contains("joining the mesh"), "{startup:?}");

    for (mode, line, digest_label) in [
        ("auto", AUTO, "digest (none yet)"),
        ("manual", MANUAL, "digest (not used in manual mode)"),
    ] {
        let (row, transcript) = command_row_and_transcript(
            &mut session,
            &format!(".mesh envoy brief {mode}"),
            &literally(line),
            BARE_PROMPT,
        );
        assert_eq!(row.trim(), line, "{mode}: {transcript:?}");
        assert!(
            !transcript.contains("Error:"),
            "{mode} is a confirmation, not a refusal: {transcript:?}"
        );

        // The match covers the whole row (`row_of` ends where the match does), so the
        // card label is left open to its two spellings in the pattern itself.
        let sections = format!(
            r"sections: card( \(empty\))? \. {} \. {} \. todo \(empty\)",
            literally(digest_label),
            literally(NOTE_LABEL)
        );
        let (row, transcript) =
            command_row_and_transcript(&mut session, ".mesh envoy brief", &sections, BARE_PROMPT);
        // The card source is present even at a cold prompt (the session's state and caps).
        assert_eq!(
            row.trim(),
            format!("sections: card . {digest_label} . {NOTE_LABEL} . todo (empty)"),
            "{mode}: {transcript:?}"
        );
        let flat = transcript.replace("\r\n", "\n");
        assert!(
            flat.contains(&format!("\nbrief mode: {mode}\nsections: card . ")),
            "bare .mesh envoy brief under {mode} leads with the mode line, then the sections: {transcript:?}"
        );
        assert!(
            flat.contains("\n## Status\n"),
            "the rendered brief follows the sections line: {transcript:?}"
        );
        assert!(
            !transcript.contains("No brief is"),
            "a snapshot exists at the prompt, so a brief is assembled: {transcript:?}"
        );
    }

    let (row, _) = command_row_and_transcript(
        &mut session,
        ".mesh envoy brief off",
        &literally(OFF),
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), OFF);
    let (row, transcript) = command_row_and_transcript(
        &mut session,
        ".mesh envoy brief",
        &literally(OFF_BARE),
        BARE_PROMPT,
    );
    assert_eq!(row.trim(), OFF_BARE, "{transcript:?}");
    assert!(
        transcript.contains("brief mode: off") && !transcript.contains("sections:"),
        "off assembles no brief, so no sections line: {transcript:?}"
    );
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        0,
        "no node was started so far"
    );

    // `.mesh on` previews the two surfaces on two rows of their own: the card is served
    // to trusted peers, and the brief row follows the mode just set (off here, so it
    // says no brief is assembled and names the commands that turn it on); the old
    // single `status card and brief` row is gone.
    const CARD_ROW: &str = "  status card: this session's objective, state, repo and todo, served to trusted sessions on request";
    const BRIEF_ROW: &str = "  brief: none (brief mode is off): your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card; .mesh envoy brief auto or .mesh envoy brief manual turns it on";
    let prompt = session_prompt("work");
    session.send(".session work\r").expect("enter a session");
    let entered = strip_escapes(&wait_for(&mut session, &prompt));
    assert!(!entered.contains(MESH_ON_SUMMARY), "{entered:?}");
    let on = command_prints(&mut session, ".mesh on --yes", MESH_ON_SUMMARY, &prompt);
    let rows: Vec<&str> = on.lines().map(str::trim_end).collect();
    assert!(rows.contains(&CARD_ROW), "{on}");
    assert!(rows.contains(&BRIEF_ROW), "{on}");
    assert!(
        !on.contains("never sent as such"),
        "under off no brief is assembled, so the auto and manual row text is absent: {on}"
    );
    assert!(
        !on.contains("status card and brief"),
        "the preview no longer folds the two surfaces into one row: {on}"
    );
    probe.wait_for_marker_count("MESH_STARTED", 1);

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    probe.wait_for_marker("MESH_STOPPED");
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        1,
        "one join, on `.mesh on`"
    );
}

/// Under `command_prefix: slash` every brief confirmation this release reworded names its
/// next command under the configured sigil: the note confirmation, the mode lines, the
/// off-mode bare brief and the retired-spelling refusal all read `/mesh envoy brief ...` and none
/// of them keeps a `.mesh` the user cannot type.
#[test]
fn brief_confirmations_under_slash_name_their_next_command_with_the_slash_sigil() {
    const NOTE_SET: &str = "Note set; your envoy includes it the next time it answers another session (with the card and, in auto mode, the digest). Run `/mesh envoy brief` to see what your envoy answers from.";
    const OFF: &str = "Brief mode is off for this session: no brief is assembled, so your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. config.yaml is not changed; the change applies at the next turn boundary. /mesh envoy brief auto or /mesh envoy brief manual turns the brief back on.";
    const OFF_BARE: &str = "No brief is assembled in off mode: your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. /mesh envoy brief auto or /mesh envoy brief manual turns it back on.";
    const MANUAL_TAIL: &str = "Run /mesh envoy brief to see the sections.";
    const RETIRED: &str = "/mesh envoy brief has no 'set' argument. Set the note with `/mesh envoy brief note \"text\"` and remove it with `/mesh envoy brief note clear`.";

    let relay = SilentRelay::start();
    let probe = Probe::new("brief-slash-cold", false, &[relay.port]).with_command_prefix("slash");
    let mut session = spawn_repl(probe.command());
    let startup = strip_escapes(&wait_for(&mut session, BARE_PROMPT));
    assert!(!startup.contains("joining the mesh"), "{startup:?}");

    let mut seen = String::new();
    for (line, expected) in [
        ("/mesh envoy brief note \"we ship on Friday\"", NOTE_SET),
        ("/mesh envoy brief manual", MANUAL_TAIL),
        ("/mesh envoy brief off", OFF),
        ("/mesh envoy brief", OFF_BARE),
        ("/mesh envoy brief set \"other\"", RETIRED),
    ] {
        let (row, transcript) =
            command_row_and_transcript(&mut session, line, &literally(expected), BARE_PROMPT);
        assert!(
            row.trim().ends_with(expected),
            "{line}: {row:?} does not end with {expected:?}"
        );
        seen.push_str(&transcript);
    }
    // The typed lines are the only `/mesh` the transcript needs; a `.mesh` hint anywhere
    // would name a sigil the configured prefix does not accept.
    assert!(
        !seen.contains(".mesh"),
        "a brief confirmation under slash still spells a dot hint:\n{seen}"
    );

    session.send("/exit\r").expect("leave the REPL under slash");
    session.expect(Eof).expect("the REPL exits after /exit");
    let status = session.get_process().wait().unwrap();
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert_eq!(probe.marker_count("MESH_STARTED"), 0, "no node was started");
}

/// The `local` interface kind at a real cold start, with a `local` entry nothing answers
/// at first. One entry carries both overrides, so on every platform it points at an
/// endpoint only this test opens: a closed loopback `port` where rnsd has no abstract
/// socket, the abstract socket `@rns/<instance>` under a name no rnsd uses where it has.
/// The port is closed rather than held because a dial to a bound socket that is not
/// listening is not refused everywhere (macOS lets it time out), and the refusal is what
/// the test reads.
struct LocalRnsd {
    port: u16,
    instance: String,
}

impl LocalRnsd {
    fn absent() -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let instance = format!("coyote-probe-{port}");
        Self { port, instance }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    /// The endpoint text the `local` row and the config row carry for this entry.
    fn endpoint(&self) -> String {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            format!("@rns/{}", self.instance)
        } else {
            format!("127.0.0.1:{}", self.port)
        }
    }

    /// Stands in for rnsd's shared-instance listener at the endpoint from now on: every
    /// connection is accepted and held silent.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn listen(&mut self) {
        hold_connections(TcpListener::bind(("127.0.0.1", self.port)).unwrap());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn listen(&mut self) {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        let addr = SocketAddr::from_abstract_name(format!("rns/{}", self.instance)).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        });
    }
}

/// A `local`-only config through the real binary, as the shipped default is used: with
/// nothing listening at the endpoint the bare `.mesh config show` already shows the entry as
/// `local rnsd at <endpoint>` and keys `reach` on it, `.mesh on` is refused with the
/// endpoint, the kind, the client's dial failure and the loopback hint, and nothing is started
/// (no `mesh.started`, `.mesh people list` still says the mesh is off). Once a listener answers
/// there the same `.mesh on` joins: the summary names the entry, the node's row reads
/// `local rnsd at <endpoint>  connected`, `reach` keeps the endpoint, no WARNING is
/// printed, and `.exit` stops the node once.
#[test]
fn a_local_only_node_is_refused_until_rnsd_listens_then_joins_through_it() {
    let mut rnsd = LocalRnsd::absent();
    let endpoint = rnsd.endpoint();
    let label = format!("local rnsd at {endpoint}");
    let reach = format!("via rnsd at {endpoint} - rnstatus shows what it reaches");
    let probe =
        Probe::new("local-only", false, &[]).with_local_interface(rnsd.port(), rnsd.instance());
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);

    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(
        !startup.contains(MESH_ON_SUMMARY) && !startup.contains("joining the mesh"),
        "mesh.enabled is false: {startup:?}"
    );

    // Node off: the config row names the entry by its endpoint and `reach` is keyed on it.
    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    assert!(
        info.contains("mesh: off - .mesh on joins"),
        "the node-off line precedes the settings table: {info}"
    );
    let table = boxed_table(".mesh config show (node off)", &info);
    assert_eq!(table.value("interfaces[0]"), label, "{info}");
    assert_eq!(table.value("reach"), reach, "{info}");
    assert!(!info.contains("private "), "{info}");

    // Nothing answers at the endpoint: `.mesh on` is refused with the reason and the one
    // next step the `local` refusal names, not the relay hint stacked on it.
    let refused = command_text(
        &mut session,
        ".mesh on --yes",
        "is not reachable",
        SESSION_PROMPT,
    );
    assert!(
        refused.contains(&format!(
            "Error: Local rnsd at {endpoint} (type: local) is not reachable: "
        )),
        "{refused:?}"
    );
    assert!(
        refused.contains(&format!(
            "is not reachable: nothing is listening at {endpoint}."
        )),
        "the refusal names the refused dial: {refused:?}"
    );
    assert!(
        refused.contains("start rnsd or fix mesh.interfaces."),
        "{refused:?}"
    );
    assert!(!refused.contains("Nothing is listening on"), "{refused:?}");
    assert!(
        !refused.contains(MESH_ON_SUMMARY) && !refused.contains("WARNING"),
        "a local-only node that cannot reach rnsd is refused, not started with a warning: {refused:?}"
    );
    let peers = command_text(
        &mut session,
        ".mesh people list",
        MESH_OFF_PATTERN,
        SESSION_PROMPT,
    );
    assert!(peers.contains(MESH_OFF), "{peers:?}");
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        0,
        "a refused `.mesh on` fires no mesh.started"
    );

    // rnsd (stood in for) comes up: the same command joins through it.
    rnsd.listen();
    // Waiting on the whole joined line is the assertion that the join printed it.
    let joined = command_prints(
        &mut session,
        ".mesh on --yes",
        JOINED_PROBE_PATTERN,
        SESSION_PROMPT,
    );
    assert!(
        !joined.contains("WARNING") && !joined.contains("not reachable"),
        "{joined:?}"
    );
    probe.wait_for_marker("MESH_STARTED");

    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    let table = boxed_table(".mesh config show (node on)", &info);
    assert_eq!(
        table.value("interfaces[0]"),
        format!("{label}  connected"),
        "the running node's row replaces the settings row: {info}"
    );
    assert_eq!(table.value("reach"), reach, "{info}");
    assert!(
        !info.contains("node: off"),
        "no node-off line while the node is on: {info}"
    );

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(
        probe.marker_count("MESH_STARTED"),
        1,
        "one join once rnsd answered"
    );
    assert_eq!(probe.marker_count("MESH_STOPPED"), 1, "one stop at exit");
}

/// Puts one hand-spelled `local` entry at the head of the fixture's `interfaces:` list.
/// `entry` is the flow-mapping body an operator would type after `type: local`.
fn probe_with_local_entry(label: &str, entry: &str) -> Probe {
    let probe = Probe::new(label, false, &[]);
    let path = probe.config_dir.join("config.yaml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("  interfaces:\n"), "{text}");
    let line = format!("  interfaces:\n    - {{type: local, {entry}}}\n");
    fs::write(&path, text.replacen("  interfaces:\n", &line, 1)).unwrap();
    probe
}

/// The three `local` entries the loader refuses are refused by the real binary at config
/// load, before any prompt: `--info` exits non-zero and stderr carries the exact sentence,
/// so an operator sees the rule and never a probe or a node. A padded `instance` is not a
/// refusal: it loads, and the `.info` row shows the endpoint built from the TRIMMED name
/// (the abstract socket on Linux and Android; the TCP endpoint everywhere else, where the
/// instance does not reach the label).
#[test]
fn a_cold_start_refuses_host_blank_instance_and_port_zero_on_a_local_entry_and_trims_the_instance()
{
    let refused = [
        (
            "local-entry-host-refused",
            "host: 127.0.0.1",
            "type 'local' takes no host; use port and instance to pick the local rnsd",
        ),
        (
            "local-entry-blank-instance-refused",
            "instance: '   '",
            "type 'local' requires a non-empty instance when one is given",
        ),
        (
            "local-entry-port-zero-refused",
            "port: 0",
            "port 0 is out of range; use 1-65535",
        ),
    ];
    for (label, entry, sentence) in refused {
        let probe = probe_with_local_entry(label, entry);
        let output = probe.command().arg("--info").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success(),
            "{entry}: the config must be refused at load\n{stdout}\n{stderr}"
        );
        assert!(
            stderr.contains(&format!("mesh.interfaces: {sentence}")),
            "{entry}: the refusal names the rule\n{stderr}"
        );
        assert!(
            !stdout.contains("interfaces[0]"),
            "{entry}: nothing is rendered from a refused config\n{stdout}"
        );
        assert_eq!(
            probe.marker_count("MESH_STARTED"),
            0,
            "{entry}: no node starts from a refused config"
        );
    }

    let probe = probe_with_local_entry("local-entry-padded-instance", "instance: '  lab  '");
    let output = probe.command().arg("--info").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let endpoint = if cfg!(any(target_os = "linux", target_os = "android")) {
        "@rns/lab"
    } else {
        "127.0.0.1:37428"
    };
    let row = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("interfaces[0]"))
        .unwrap_or_else(|| panic!("no interfaces[0] row\n{stdout}"));
    assert_eq!(
        row.split_whitespace().skip(1).collect::<Vec<_>>().join(" "),
        format!("local rnsd at {endpoint}"),
        "{row}"
    );
    assert!(
        !stdout.contains("@rns/  lab") && !stdout.contains("lab  "),
        "the padding never reaches a row\n{stdout}"
    );
}

/// Stands in for an rnsd the operator stops and starts: every connection is accepted and
/// held, and `stop` closes the listener together with every stream it accepted, the way
/// a daemon that exits takes its sockets with it, so an attached shared-instance client
/// sees the drop; `start` brings the same endpoint back, the way a restarted rnsd does.
/// The TCP shape is the `local` endpoint where rnsd has no abstract socket; the abstract
/// socket `@rns/<instance>` under a name no rnsd uses where it has.
struct LocalDaemon {
    port: u16,
    instance: String,
    held: std::sync::Arc<std::sync::Mutex<Vec<DaemonStream>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    accepting: Option<thread::JoinHandle<()>>,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
type DaemonStream = std::net::TcpStream;
#[cfg(any(target_os = "linux", target_os = "android"))]
type DaemonStream = std::os::unix::net::UnixStream;

impl LocalDaemon {
    fn new() -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Self {
            instance: format!("coyote-probe-daemon-{port}"),
            port,
            held: Default::default(),
            stop: Default::default(),
            accepting: None,
        }
    }

    fn endpoint(&self) -> String {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            format!("@rns/{}", self.instance)
        } else {
            format!("127.0.0.1:{}", self.port)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn start(&mut self) {
        assert!(self.accepting.is_none(), "the daemon is already up");
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket
            .bind(format!("127.0.0.1:{}", self.port).parse().unwrap())
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime
            .block_on(async { socket.listen(16).unwrap().into_std() })
            .unwrap();
        listener.set_nonblocking(false).unwrap();
        let held = self.held.clone();
        let stop = self.stop.clone();
        stop.store(false, std::sync::atomic::Ordering::SeqCst);
        self.accepting = Some(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                held.lock().unwrap().push(stream.try_clone().unwrap());
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        }));
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake the accept so the thread reads the flag and drops the listener.
        let _ = std::net::TcpStream::connect(format!("127.0.0.1:{}", self.port));
        self.accepting
            .take()
            .expect("the daemon is up")
            .join()
            .unwrap();
        for stream in self.held.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn start(&mut self) {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        assert!(self.accepting.is_none(), "the daemon is already up");
        let addr = SocketAddr::from_abstract_name(format!("rns/{}", self.instance)).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let held = self.held.clone();
        let stop = self.stop.clone();
        stop.store(false, std::sync::atomic::Ordering::SeqCst);
        self.accepting = Some(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                held.lock().unwrap().push(stream.try_clone().unwrap());
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        }));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stop(&mut self) {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixStream};
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let addr = SocketAddr::from_abstract_name(format!("rns/{}", self.instance)).unwrap();
        let _ = UnixStream::connect_addr(&addr);
        self.accepting
            .take()
            .expect("the daemon is up")
            .join()
            .unwrap();
        for stream in self.held.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Asks `.mesh config show` once a second until `interfaces[0]` reads `want`, or fails after
/// `budget` with the last table seen.
fn wait_for_local_row(session: &mut Target, want: &str, budget: Duration, what: &str) -> String {
    let deadline = Instant::now() + budget;
    loop {
        let info = command_text(session, ".mesh config show", "└", SESSION_PROMPT);
        let table = boxed_table(".mesh config show", &info);
        let row = table.value("interfaces[0]");
        if row == want {
            return info;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: interfaces[0] reads {row:?}, wanted {want:?}\n{info}"
        );
        thread::sleep(Duration::from_secs(1));
    }
}

/// The `local` row's whole lifecycle through the real binary, as an operator who stops
/// and restarts rnsd sees it: with rnsd (stood in for) listening, `.mesh on` joins with
/// no WARNING and `.mesh config show` reads `connected`; when rnsd goes away the row reads
/// `lost, retrying: rnsd closed the socket` (the fixed reason the client's drop sets,
/// nothing from a probe) and the kind leaves the join; when rnsd is back the row is
/// `connected` again. Through all of it nothing is printed between prompts: no WARNING,
/// no `not reachable`, no `reconnected` idle line (those are the TCP kinds'); `.exit`
/// stops the node once.
#[test]
fn the_local_row_reports_rnsd_going_away_and_coming_back_through_the_real_binary() {
    let mut rnsd = LocalDaemon::new();
    rnsd.start();
    let endpoint = rnsd.endpoint();
    let label = format!("local rnsd at {endpoint}");
    let reach = format!("via rnsd at {endpoint} - rnstatus shows what it reaches");
    const NOTHING_REACHABLE: &str = "nothing reachable yet (every interface is unreachable or still retrying; the interface rows below say which)";
    let probe =
        Probe::new("local-lifecycle", false, &[]).with_local_interface(rnsd.port, &rnsd.instance);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let mut transcript = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));

    // Waiting on the whole joined line is the assertion that the join printed it.
    let joined = command_prints(
        &mut session,
        ".mesh on --yes",
        JOINED_PROBE_PATTERN,
        SESSION_PROMPT,
    );
    transcript.push_str(&joined);
    probe.wait_for_marker("MESH_STARTED");
    let info = wait_for_local_row(
        &mut session,
        &format!("{label}  connected"),
        Duration::from_secs(10),
        "the local row to read connected after the join",
    );
    assert_eq!(
        boxed_table(".mesh config show (up)", &info).value("reach"),
        reach,
        "{info}"
    );
    transcript.push_str(&info);

    // rnsd exits, taking its sockets with it: the attached client reports the drop with
    // the one reason a drop has, and the row holds it while the redials are refused.
    rnsd.stop();
    let lost = format!("{label}  lost, retrying: rnsd closed the socket");
    let info = wait_for_local_row(
        &mut session,
        &lost,
        Duration::from_secs(15),
        "the local row to report the drop",
    );
    transcript.push_str(&info);
    thread::sleep(Duration::from_secs(3));
    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    let table = boxed_table(".mesh config show (rnsd down)", &info);
    assert_eq!(
        table.value("interfaces[0]"),
        lost,
        "the drop holds through the refused redials: {info}"
    );
    // `reach` is keyed on what is connected, so the lost rnsd takes it with it.
    assert_eq!(table.value("reach"), NOTHING_REACHABLE, "{info}");
    transcript.push_str(&info);

    // rnsd is back on the same endpoint: the client's next redial lands and the row is
    // `connected` again without a new join.
    rnsd.start();
    let info = wait_for_local_row(
        &mut session,
        &format!("{label}  connected"),
        Duration::from_secs(15),
        "the local row to read connected again",
    );
    assert_eq!(
        boxed_table(".mesh config show (back)", &info).value("reach"),
        reach,
        "{info}"
    );
    transcript.push_str(&info);

    for forbidden in ["WARNING", "not reachable", "reconnected"] {
        assert!(
            !transcript.contains(forbidden),
            "a local row says nothing between prompts, found {forbidden:?}:\n{transcript}"
        );
    }

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(probe.marker_count("MESH_STARTED"), 1, "one join");
    assert_eq!(probe.marker_count("MESH_STOPPED"), 1, "one stop at exit");
    rnsd.stop();
}

/// Through the real binary: a `local` entry nothing answers at, beside a relay that
/// connects, does not refuse the start. `.mesh on` joins through the relay and warns
/// that the local rnsd is not reachable yet, with the client's dial failure rendered as
/// Coyote's sentence and the start-the-daemon tail; `.mesh config show` lists the local row as
/// `connecting, retrying: <that sentence>` and keeps it there while the client redials.
/// Once a listener is up at the endpoint the background redial lands and the row reads
/// `connected` with no second WARNING.
#[test]
fn a_local_entry_beside_a_relay_starts_dialing_and_flips_to_connected_when_rnsd_listens() {
    let relay = SilentRelay::start();
    let mut rnsd = LocalRnsd::absent();
    let endpoint = rnsd.endpoint();
    let label = format!("local rnsd at {endpoint}");
    let probe = Probe::new("local-beside-relay", false, &[relay.port])
        .with_local_interface(rnsd.port(), rnsd.instance());
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);

    let joined = command_prints(
        &mut session,
        ".mesh on --yes",
        MESH_ON_SUMMARY,
        SESSION_PROMPT,
    );
    probe.wait_for_marker("MESH_STARTED");
    let warning_prefix = format!("WARNING: {label} is not reachable yet: ");
    let warnings: Vec<&str> = joined
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("WARNING"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "one WARNING, for the local entry: {joined:?}"
    );
    assert!(
        warnings[0].starts_with(&warning_prefix)
            && warnings[0].ends_with(
                "; start the local rnsd (`rnsd`), and `.mesh config show` shows when it connects"
            ),
        "{joined:?}"
    );
    let connecting_prefix = format!("{label}  connecting, retrying: ");
    let reason = format!("nothing is listening at {endpoint}");
    assert_eq!(
        warnings[0],
        format!(
            "{warning_prefix}{reason}; start the local rnsd (`rnsd`), and `.mesh config show` shows when it connects"
        ),
        "{joined:?}"
    );

    // Two reads a redial apart: the row holds the dial failure while nothing listens.
    for read in ["first", "after a redial"] {
        let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
        let table = boxed_table(&format!(".mesh config show ({read})"), &info);
        let row = table.value("interfaces[0]");
        assert_eq!(
            row,
            format!("{connecting_prefix}{reason}"),
            "{read}: {info}"
        );
        thread::sleep(Duration::from_secs(3));
    }

    // rnsd (stood in for) comes up: the client's background redial lands.
    rnsd.listen();
    let info = wait_for_local_row(
        &mut session,
        &format!("{label}  connected"),
        Duration::from_secs(15),
        "the local row to flip to connected once rnsd listens",
    );
    assert!(!info.contains("WARNING"), "no second WARNING: {info}");

    let status = exit_clean(&mut session);
    probe.wait_for_marker("MESH_STOPPED");
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
    assert_eq!(probe.marker_count("MESH_STARTED"), 1, "one join");
}

/// While a `local` entry beside a relay keeps failing its
/// dial with the same reason, Coyote's own log names that reason once, not once per 2 s
/// redial. Two log reads ~8 s apart (four redials) must show no new Coyote line naming
/// the endpoint. The transport library's own `couldn't connect ... (attempt N)` warning
/// (first attempt, a change of failure kind, then every 30th attempt) is not Coyote's
/// line and is left out of the count.
#[test]
fn a_dialing_local_entry_logs_its_unchanged_dial_failure_once_not_every_redial() {
    let relay = SilentRelay::start();
    let rnsd = LocalRnsd::absent();
    let endpoint = rnsd.endpoint();
    let probe = Probe::new("local-dial-log-cadence", false, &[relay.port])
        .with_local_interface(rnsd.port(), rnsd.instance());
    let log_path = probe.temp_root.join("probe-coyote.log");
    let mut command = probe.command();
    command
        .env("COYOTE_LOG_PATH", &log_path)
        .env("COYOTE_LOG_LEVEL", "debug")
        .args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    command_prints(
        &mut session,
        ".mesh on --yes",
        MESH_ON_SUMMARY,
        SESSION_PROMPT,
    );
    probe.wait_for_marker("MESH_STARTED");

    let naming = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.contains(&endpoint) && !line.contains("rns-transport"))
            .map(str::to_string)
            .collect()
    };
    // Let the first failed dial land and be logged.
    thread::sleep(Duration::from_secs(3));
    let before = naming(&fs::read_to_string(&log_path).unwrap_or_default());
    thread::sleep(Duration::from_secs(8));
    let after = naming(&fs::read_to_string(&log_path).unwrap_or_default());
    assert!(
        !before.is_empty(),
        "the debug log names the dialing local entry at least once (else the count is vacuous)"
    );
    let info = command_text(&mut session, ".mesh config show", "└", SESSION_PROMPT);
    assert_eq!(
        boxed_table(".mesh config show", &info).value("interfaces[0]"),
        format!(
            "local rnsd at {endpoint}  connecting, retrying: nothing is listening at {endpoint}"
        ),
        "{info}"
    );
    assert_eq!(
        after.len(),
        before.len(),
        "an unchanged dial failure is not re-logged every redial; new lines: {:#?}",
        &after[before.len().min(after.len())..]
    );
    assert!(
        after.len() <= 3,
        "the dial failure is logged once, not per redial: {after:#?}"
    );
    let status = exit_clean(&mut session);
    assert!(
        matches!(status, WaitStatus::Exited(_, 0)),
        ".exit: expected a clean exit, got {status:?}"
    );
}

/// Sends `line` and returns the escape-stripped transcript through the next prompt
/// the REPL paints after a cursor position query (the echo repaint of the typed line
/// asks none), so a step can sweep a refusal or a success without knowing which one
/// it will get.
fn people_command(session: &mut Target, line: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    read_through_prompt(session, line)
}

/// As `people_command`, but `line` is typed and its whole echo awaited before Enter is
/// pressed, and the time from Enter to the next prompt comes back with the transcript.
/// The echo repaints the prompt once per keystroke, which on a loaded host can take
/// seconds that the command itself does not.
fn timed_people_command(session: &mut Target, line: &str) -> (String, Duration) {
    session.send(line).expect("type the command");
    wait_for(session, &echoed(line));
    let entered = Instant::now();
    session.send("\r").expect("press Enter");
    let out = read_through_prompt(session, line);
    (out, entered.elapsed())
}

/// A regex for `line` as the editor paints it: the highlighter may put colour codes
/// between any two characters.
fn echoed(line: &str) -> String {
    line.chars()
        .map(|c| literally(&c.to_string()))
        .collect::<Vec<_>>()
        .join(r"(\x1b\[[0-9;]*m)*")
}

/// The rest of `people_command`: answers the cursor position queries and returns the
/// transcript after the echoed `line` through the next prompt.
fn read_through_prompt(session: &mut Target, line: &str) -> String {
    let query = b"\x1b[6n";
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([Regex(SESSION_PROMPT), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for the prompt after {line:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        let mut from = 0;
        while let Some(at) = involved[from..]
            .windows(query.len())
            .position(|window| window == query)
        {
            let at = from + at;
            session
                .send(cursor_position_reply(&involved[..at]))
                .expect("reply to the cursor position query");
            from = at + query.len();
            asked = true;
        }
        let prompt = captures.get(0).unwrap_or_default() != query;
        seen.extend_from_slice(&involved);
        if prompt && asked {
            let text = strip_escapes(&seen);
            // The typed line is echoed once per keystroke; keep what follows it.
            return match text.find("\r\n") {
                Some(at) => text[at + 2..].to_string(),
                None => text,
            };
        }
    }
}

/// The `people:` section of the trust list as YAML.
fn people_section(config_dir: &Path) -> serde_yaml::Value {
    let text = fs::read_to_string(config_dir.join("mesh").join("trust.yaml")).unwrap();
    let file: serde_yaml::Value = serde_yaml::from_str(&text).expect("trust.yaml parses");
    file["people"].clone()
}

const MAKI_ID: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";
const CAROL_ID: &str = "e5f6a7b8e5f6a7b8e5f6a7b8e5f6a7b8";
const MAKI_ONE: &str = "1111aaaa1111aaaa1111aaaa1111aaaa";
const MAKI_TWO: &str = "2222bbbb2222bbbb2222bbbb2222bbbb";
const CAROL_ONE: &str = "3333cccc3333cccc3333cccc3333cccc";

/// A trust list as a cold start finds it: one user with two trusted sessions and no
/// names, one user whose status card advertised a name for them and for their one
/// session. Nobody is heard this run.
fn seed_people_trust_file(config_dir: &Path) {
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let identity = |id: &str| {
        format!(
            "  {id}:\n    added_at: '{now}'\n    last_seen_at: '{now}'\n    note: null\n    all_destinations: false\n"
        )
    };
    let destination = |dest: &str, id: &str| {
        format!(
            "  {dest}:\n    identity: {id}\n    added_at: '{now}'\n    last_seen_at: '{now}'\n    note: null\n"
        )
    };
    let text = format!(
        "version: 2\nidentities:\n{}{}destinations:\n{}{}{}people:\n  {CAROL_ID}:\n    advertised: carol\n    sessions:\n      {CAROL_ONE}:\n        advertised: desk\n",
        identity(MAKI_ID),
        identity(CAROL_ID),
        destination(MAKI_ONE, MAKI_ID),
        destination(MAKI_TWO, MAKI_ID),
        destination(CAROL_ONE, CAROL_ID),
    );
    fs::create_dir_all(config_dir.join("mesh")).unwrap();
    fs::write(config_dir.join("mesh").join("trust.yaml"), text).unwrap();
}

/// Cold start over a seeded trust list, nobody heard: `people info` shows a user with
/// no name by its short hash and every session of theirs as `<user> / <session>`;
/// `people name` gives a user a name and `session name` a session a label that every
/// later line uses, an owner-set label wins over the advertised one, `--clear` falls back to the
/// short hash, and the naming rules refuse `/`, `you`, `unnamed`, 8+ hex, 65
/// characters, a name another user or session already has and naming yourself, each
/// leaving the people section as it was. A user's name where one session is needed is
/// refused while none of theirs is heard, and `access trust --label` is gone.
#[test]
fn people_names_at_a_cold_prompt_show_everywhere_and_the_naming_rules_refuse_what_they_name() {
    let relay = SilentRelay::start();
    let probe = Probe::new("people-names", true, &[relay.port]);
    seed_people_trust_file(&probe.config_dir);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");
    let dir = probe.config_dir.clone();

    // No name: the user reads as their short hash, each session as `<user8> / <dest8>`.
    let info = people_command(&mut session, ".mesh people info a1b2c3d4");
    assert!(info.contains("user: a1b2c3d4 (no name; "), "{info:?}");
    assert!(info.contains(&format!("user hash: {MAKI_ID}")), "{info:?}");
    assert!(
        info.contains(&format!("a1b2c3d4 / 1111aaaa . {MAKI_ONE} . trusted"))
            && info.contains(&format!("a1b2c3d4 / 2222bbbb . {MAKI_TWO} . trusted")),
        "{info:?}"
    );

    // Naming the user: the success line, the people section, and every later line.
    let named = people_command(&mut session, ".mesh people name a1b2c3d4 \"Maki\"");
    assert!(
        named.contains("is now Maki")
            && named.contains(
                "(a1b2c3d4). The name stays on this computer and is never sent to anyone."
            ),
        "{named:?}"
    );
    assert_eq!(
        people_section(&dir)[MAKI_ID]["alias"],
        serde_yaml::Value::from("Maki")
    );
    let info = people_command(&mut session, ".mesh people info maki");
    assert!(info.contains("user: Maki (the name you gave)"), "{info:?}");
    assert!(
        info.contains(&format!("Maki / 1111aaaa . {MAKI_ONE}")),
        "{info:?}"
    );

    // An advertised name shows until the owner gives one; the owner's wins.
    let info = people_command(&mut session, ".mesh people info carol");
    assert!(
        info.contains("user: carol (the name they advertise)"),
        "{info:?}"
    );
    assert!(
        info.contains(&format!("carol / desk . {CAROL_ONE}")),
        "{info:?}"
    );
    let named = people_command(&mut session, ".mesh session name carol/desk \"office\"");
    assert!(
        named.contains("carol / desk is now carol / office"),
        "{named:?}"
    );
    let info = people_command(&mut session, ".mesh people info carol");
    assert!(
        info.contains(&format!("carol / office . {CAROL_ONE}")),
        "{info:?}"
    );

    // A session label, then `--clear` back to the short hash.
    let named = people_command(&mut session, ".mesh session name maki/1111aaaa \"laptop\"");
    assert!(
        named.contains("Maki / 1111aaaa is now Maki / laptop"),
        "{named:?}"
    );
    let info = people_command(&mut session, ".mesh people info maki");
    assert!(
        info.contains(&format!("Maki / laptop . {MAKI_ONE}")),
        "{info:?}"
    );
    let cleared = people_command(&mut session, ".mesh session name maki/laptop --clear");
    assert!(
        cleared.contains("Cleared the label you gave 1111aaaa; it shows as Maki / 1111aaaa."),
        "{cleared:?}"
    );

    // The naming rules: each refusal changes nothing.
    let before = people_section(&dir);
    let long = "x".repeat(65);
    for name in [
        "a/b",
        "you",
        "unnamed",
        "deadbeef",
        long.as_str(),
        "OFFICE",
        "Probe",
    ] {
        let out = people_command(
            &mut session,
            &format!(".mesh people name a1b2c3d4 \"{name}\""),
        );
        assert!(
            out.contains("Error:") && !out.contains("is now"),
            "naming a user {name:?} must be refused: {out:?}"
        );
        assert_eq!(people_section(&dir), before, "after {name:?}");
    }
    let out = people_command(&mut session, ".mesh people name you \"me\"");
    assert!(
        out.contains("Error:") && out.contains("nothing was changed"),
        "{out:?}"
    );
    assert_eq!(people_section(&dir), before);

    // A user where one session is needed, with two trusted sessions none of which is
    // heard: refused listing both, the same sessions `<user>/<session>` picks from.
    let out = people_command(&mut session, ".mesh people status maki");
    assert!(
        out.contains("Error: `Maki` is a user with 2 sessions")
            && out.contains("`Maki/1111aaaa` (1111aaaa)")
            && out.contains("`Maki/2222bbbb` (2222bbbb)"),
        "{out:?}"
    );

    // `--label` is gone: names come from `people name`.
    let out = people_command(
        &mut session,
        &format!(".mesh access trust session {MAKI_ONE} --yes --label x"),
    );
    assert!(out.contains("Error: Unexpected '--label'"), "{out:?}");
    let text = fs::read_to_string(dir.join("mesh").join("trust.yaml")).unwrap();
    assert!(!text.contains("label: x"), "{text}");

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// A real rnsd with one loopback TCP server interface on a free port and no shared
/// instance, under its own config dir, so the nodes joined to it hear each other's
/// announces and nothing else on the host is touched. Killed and removed on drop.
struct RnsdRelay {
    port: u16,
    dir: PathBuf,
    child: std::process::Child,
}

impl RnsdRelay {
    /// `None` when no `rnsd` is on the PATH.
    fn start(label: &str) -> Option<Self> {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = fresh_dir(&format!("{label}-rnsd"));
        fs::write(
            dir.join("config"),
            format!(
                "[reticulum]\n  enable_transport = True\n  share_instance = No\n  panic_on_interface_error = No\n\n\
                 [logging]\n  loglevel = 4\n\n\
                 [interfaces]\n  [[Probe Server]]\n    type = TCPServerInterface\n    enabled = yes\n    listen_ip = 127.0.0.1\n    listen_port = {port}\n"
            ),
        )
        .unwrap();
        let child = Command::new("rnsd")
            .arg("--config")
            .arg(&dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let relay = Self { port, dir, child };
        let deadline = Instant::now() + Duration::from_secs(30);
        while std::net::TcpStream::connect(("127.0.0.1", relay.port)).is_err() {
            assert!(Instant::now() < deadline, "rnsd never listened on {port}");
            thread::sleep(Duration::from_millis(100));
        }
        Some(relay)
    }
}

impl Drop for RnsdRelay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The session hashes `.mesh people list` shows under user `user8`, from its `hashes`
/// column, in table order.
fn sessions_of(list: &str, user8: &str) -> Vec<String> {
    let needle = format!("{user8} / ");
    list.lines()
        .filter_map(|line| line.split(needle.as_str()).nth(1))
        .map(|rest| rest[..8].to_string())
        .collect()
}

/// Three nodes on one real rnsd, all announcing: one user with two live sessions and
/// one with a single session, heard from this node. A user where one session is
/// needed is refused listing both `<user>/<session>` paths when they have two, and
/// stands for their session when they have one, whether typed as their name or as the
/// short user hash the `user` column shows for them; `<user>/<session>`, a unique
/// session name and a session hash prefix each reach the one session; two users'
/// sessions may share a name, which `<user>/<session>` then tells apart while the bare
/// name is refused naming both.
#[test]
fn people_addressing_against_heard_sessions_refuses_a_user_with_two_and_reaches_one() {
    let Some(relay) = RnsdRelay::start("people-addressing") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("people-addr-me", true, &[relay.port]).with_announce();
    let mut command = me.command();
    command.args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    me.wait_for_marker("MESH_STARTED");

    let peer = Probe::new("people-addr-peer", true, &[relay.port]).with_announce();
    let mut peer_sessions = Vec::new();
    for (count, name) in ["laptop", "desk"].into_iter().enumerate() {
        let mut command = peer.command();
        command.args(["--session", name]);
        let mut held = spawn_repl(command);
        wait_for(&mut held, &session_prompt(name));
        peer.wait_for_marker_count("MESH_STARTED", count + 1);
        peer_sessions.push(held);
    }
    let maki8 = peer.own_identity()[..8].to_string();
    let other = Probe::new("people-addr-other", true, &[relay.port]).with_announce();
    let mut command = other.command();
    command.args(["--session", "solo"]);
    let mut solo = spawn_repl(command);
    wait_for(&mut solo, &session_prompt("solo"));
    other.wait_for_marker("MESH_STARTED");
    let carol8 = other.own_identity()[..8].to_string();

    // Bounded wait for all three announces.
    let deadline = Instant::now() + Duration::from_secs(30);
    let list = loop {
        let list = people_command(&mut mine, ".mesh people list");
        if sessions_of(&list, &maki8).len() == 2 && sessions_of(&list, &carol8).len() == 1 {
            break list;
        }
        assert!(
            Instant::now() < deadline,
            "the announces never arrived: {list:?}"
        );
        thread::sleep(Duration::from_secs(1));
    };
    let maki_sessions = sessions_of(&list, &maki8);
    let (one, two) = (&maki_sessions[0], &maki_sessions[1]);
    let carol_one = sessions_of(&list, &carol8)[0].clone();

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };

    // An unnamed user with one heard session, by the short hash the user column shows.
    let out = people_command(&mut mine, &format!(".mesh people status {carol8}"));
    check(
        out.contains(&format!("{carol_one} is untrusted")),
        "a user hash with one heard session stands for that session",
        &out,
    );
    // The same user hash with two heard sessions: refused listing both.
    let out = people_command(&mut mine, &format!(".mesh people status {maki8}"));
    check(
        out.contains("Error:") && out.contains(one.as_str()) && out.contains(two.as_str()),
        "a user hash with two heard sessions is refused listing both",
        &out,
    );

    let out = people_command(&mut mine, &format!(".mesh people name {maki8} \"Maki\""));
    check(out.contains("is now Maki"), "name the user", &out);
    let out = people_command(&mut mine, &format!(".mesh people name {carol8} \"carol\""));
    check(out.contains("is now carol"), "name the other user", &out);

    for line in [
        ".mesh people status maki",
        ".mesh messaging send maki hello",
    ] {
        let out = people_command(&mut mine, line);
        check(
            out.contains("Error: `Maki` is a user with 2 sessions you have heard:")
                && out.contains(&format!("`Maki/{one}`"))
                && out.contains(&format!("`Maki/{two}`")),
            "a named user with two heard sessions is refused listing both paths",
            &out,
        );
    }
    let out = people_command(&mut mine, ".mesh people status carol");
    check(
        out.contains(&format!("{carol_one} is untrusted")),
        "a named user with one heard session stands for it",
        &out,
    );

    let out = people_command(
        &mut mine,
        &format!(".mesh session name maki/{one} \"laptop\""),
    );
    check(
        out.contains(&format!("Maki / {one} is now Maki / laptop")),
        "name a session",
        &out,
    );
    for line in [
        ".mesh people info laptop".to_string(),
        ".mesh people info maki/laptop".to_string(),
        format!(".mesh people info {maki8}/{one}"),
    ] {
        let out = people_command(&mut mine, &line);
        check(
            out.contains("who: Maki / laptop") && out.contains(&format!("session hash: {one}")),
            &format!("{line} reaches the named session"),
            &out,
        );
    }
    let out = people_command(&mut mine, &format!(".mesh people info {two}"));
    check(
        out.contains(&format!("who: Maki / {two}")),
        "a session hash prefix reaches its session",
        &out,
    );
    let out = people_command(&mut mine, ".mesh access trust session maki --yes");
    check(
        out.contains("`Maki/laptop`") && out.contains(&format!("`Maki/{two}`")),
        "access trust of a user with two sessions lists the paths",
        &out,
    );
    let list = people_command(&mut mine, ".mesh people list");
    check(
        list.lines().any(|line| {
            line.contains("Maki") && line.contains("laptop") && line.contains(one.as_str())
        }),
        "people list shows Maki / laptop",
        &list,
    );

    // Another user's session under the name one of Maki's sessions has, case aside: a
    // session name is unique among its own user's sessions only.
    let out = people_command(
        &mut mine,
        &format!(".mesh session name carol/{carol_one} \"Laptop\""),
    );
    check(
        out.contains(&format!("carol / {carol_one} is now carol / Laptop")),
        "another user's session may share a session name",
        &out,
    );
    let out = people_command(&mut mine, ".mesh people info laptop");
    check(
        out.contains("Error:")
            && out.contains("names more than one session")
            && out.contains("Maki/laptop")
            && out.contains("carol/Laptop"),
        "the shared bare name is refused naming both paths",
        &out,
    );
    let out = people_command(&mut mine, ".mesh people info carol/laptop");
    check(
        out.contains("who: carol / Laptop"),
        "`<user>/<session>` tells the shared name apart",
        &out,
    );

    let _ = exit_clean(&mut solo);
    for mut held in peer_sessions {
        let _ = exit_clean(&mut held);
    }
    let status = exit_clean(&mut mine);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The real binary in a test reads its rnsd stats from the dir the harness names, never
/// from /etc/reticulum or a home dir: joined through a local rnsd, its read at join logs
/// that dir as the one it looked in.
#[test]
fn the_binary_reads_its_rnsd_config_from_the_harness_dir() {
    let mut rnsd = LocalRnsd::absent();
    rnsd.listen();
    let probe = Probe::new("rnsd-config-redirect", false, &[])
        .with_local_interface(rnsd.port(), rnsd.instance());
    let log_path = probe.temp_root.join("probe-coyote.log");
    let mut command = probe.command();
    command
        .env("COYOTE_LOG_PATH", &log_path)
        .env("COYOTE_LOG_LEVEL", "debug")
        .args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    command_prints(
        &mut session,
        ".mesh on --yes",
        JOINED_PROBE_PATTERN,
        SESSION_PROMPT,
    );
    probe.wait_for_marker("MESH_STARTED");
    let expected = format!(
        "no rnsd config directory at {}",
        probe.rnsd_config_dir().display()
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains(&expected) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the read at join never named the harness dir: {:?}",
            log.lines()
                .filter(|line| line.contains("rnsd"))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(200));
    }
    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

const SAM_OWN_ID: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
const SAM_CARD_ID: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const SAM_OWN_ONE: &str = "4444dddd0000000000000000000000aa";
const SAM_OWN_TWO: &str = "4444dddd1111111111111111111111bb";
const SAM_CARD_ONE: &str = "5555eeee5555eeee5555eeee5555eeee";

/// A trust list where the owner named one user `sam` and another user's card
/// advertises `sam` too, and the owner-named user has two sessions whose hashes share
/// their first 8 characters.
fn seed_colliding_people_trust_file(config_dir: &Path) {
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let identity = |id: &str| {
        format!(
            "  {id}:\n    added_at: '{now}'\n    last_seen_at: '{now}'\n    note: null\n    all_destinations: false\n"
        )
    };
    let destination = |dest: &str, id: &str| {
        format!(
            "  {dest}:\n    identity: {id}\n    added_at: '{now}'\n    last_seen_at: '{now}'\n    note: null\n"
        )
    };
    let text = format!(
        "version: 2\nidentities:\n{}{}destinations:\n{}{}{}people:\n  {SAM_OWN_ID}:\n    alias: sam\n  {SAM_CARD_ID}:\n    advertised: sam\n    sessions:\n      {SAM_CARD_ONE}:\n        advertised: den\n",
        identity(SAM_OWN_ID),
        identity(SAM_CARD_ID),
        destination(SAM_OWN_ONE, SAM_OWN_ID),
        destination(SAM_OWN_TWO, SAM_OWN_ID),
        destination(SAM_CARD_ONE, SAM_CARD_ID),
    );
    fs::create_dir_all(config_dir.join("mesh")).unwrap();
    fs::write(config_dir.join("mesh").join("trust.yaml"), text).unwrap();
}

/// Cold start: an advertised name that collides with a name the owner
/// gave is dropped from every human-facing line (the owner's wins), the owner's name
/// addresses the owner-named user, and a hash prefix addresses a session only when it
/// is 8+ characters and unique.
#[test]
fn a_colliding_advertised_name_is_dropped_and_hash_prefixes_must_be_unique() {
    let relay = SilentRelay::start();
    let probe = Probe::new("people-collide", true, &[relay.port]);
    seed_colliding_people_trust_file(&probe.config_dir);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };
    let card8 = &SAM_CARD_ID[..8];

    // The owner's `sam` addresses the owner-named user.
    let out = people_command(&mut session, ".mesh people info sam");
    check(
        out.contains("user: sam (the name you gave)")
            && out.contains(&format!("user hash: {SAM_OWN_ID}")),
        "the owner's name addresses the owner-named user",
        &out,
    );
    // The card user's colliding `sam` is not shown: it reads as its short hash.
    let out = people_command(&mut session, &format!(".mesh people info {card8}"));
    check(
        out.contains(&format!("user hash: {SAM_CARD_ID}"))
            && !out.contains("user: sam")
            && out.contains(&format!("{card8} / den")),
        "a colliding advertised user name is dropped; its session reads <hash8> / den",
        &out,
    );
    // The hidden user's own session name still addresses that session (an unheard
    // session's info asks the mesh for it, naming its short hash).
    let out = people_command(&mut session, ".mesh people info den");
    check(
        out.contains("Asking the mesh for 5555eeee"),
        "an advertised session name of a user whose name is hidden still addresses it",
        &out,
    );
    // A shared 8-char prefix is refused naming both; a longer unique prefix resolves
    // (and, unheard, is asked for); under 8 characters is not a hash prefix.
    let out = people_command(&mut session, ".mesh people info 4444dddd");
    check(
        out.contains("Error: '4444dddd' matches 2 known sessions")
            && out.contains("4444dddd0")
            && out.contains("4444dddd1"),
        "an 8-char prefix shared by two sessions is refused naming both",
        &out,
    );
    let out = people_command(&mut session, ".mesh people info 4444dddd0");
    check(
        !out.contains("matches 2 known sessions") && out.contains("Asking the mesh for 4444dddd"),
        "a unique 9-char prefix resolves to its session",
        &out,
    );
    let out = people_command(&mut session, ".mesh people info 4444ddd");
    check(
        out.contains("Error:"),
        "a 7-char prefix is not an address",
        &out,
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The naming lifecycle across a cold restart: the owner's alias
/// beats the advertised one, `--clear` on a user falls back to the advertised name and
/// then (none advertised) to the short hash, re-giving the same name changes nothing,
/// an unknown address is refused without touching the people section, names given in
/// one run read back after a restart, and a trust verb's line names the peer as
/// `<user> / <session>`.
#[test]
fn people_names_survive_a_cold_restart_and_clear_falls_back_advertised_then_hash() {
    let relay = SilentRelay::start();
    let probe = Probe::new("people-lifecycle", true, &[relay.port]);
    seed_people_trust_file(&probe.config_dir);
    let dir = probe.config_dir.clone();
    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };

    {
        let mut command = probe.command();
        command.args(["--session", "probe"]);
        let mut session = spawn_repl(command);
        let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
        assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
        probe.wait_for_marker("MESH_STARTED");

        // Owner alias beats the advertised user name.
        let out = people_command(&mut session, ".mesh people name carol \"Caz\"");
        check(
            out.contains("is now Caz"),
            "naming an advertised user",
            &out,
        );
        let out = people_command(&mut session, ".mesh people info caz");
        check(
            out.contains("user: Caz (the name you gave)")
                && out.contains(&format!("Caz / desk . {CAROL_ONE}")),
            "owner alias wins over advertised",
            &out,
        );
        // Clearing the alias falls back to the advertised name.
        let out = people_command(&mut session, ".mesh people name caz --clear");
        check(!out.contains("Error:"), "--clear on a user alias", &out);
        let out = people_command(&mut session, ".mesh people info carol");
        check(
            out.contains("user: carol (the name they advertise)"),
            "after --clear the advertised name shows again",
            &out,
        );

        // Name maki; giving the same name again leaves the file as it was.
        let out = people_command(&mut session, ".mesh people name a1b2c3d4 \"Maki\"");
        check(out.contains("is now Maki"), "naming maki", &out);
        let before = people_section(&dir);
        let out = people_command(&mut session, ".mesh people name maki \"Maki\"");
        check(
            people_section(&dir) == before,
            "re-giving the same name changes nothing",
            &out,
        );
        let out = people_command(&mut session, ".mesh session name maki/2222bbbb \"tower\"");
        check(
            out.contains("Maki / 2222bbbb is now Maki / tower"),
            "naming a session",
            &out,
        );

        // An unknown address is refused and changes nothing.
        let before = people_section(&dir);
        for line in [
            ".mesh people info nobody",
            ".mesh people name nobody \"x\"",
            ".mesh session name maki/nowhere \"x\"",
            ".mesh people status nobody",
        ] {
            let out = people_command(&mut session, line);
            check(out.contains("Error:"), &format!("{line} is refused"), &out);
        }
        check(
            people_section(&dir) == before,
            "refused addresses leave the people section",
            "",
        );

        // A trust verb names the peer with the display helper.
        let out = people_command(
            &mut session,
            &format!(".mesh access revoke session {MAKI_TWO} --yes"),
        );
        check(
            out.contains("Maki / tower"),
            "a trust verb line reads <user> / <session>",
            &out,
        );

        let status = exit_clean(&mut session);
        assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    }

    // Cold restart over the same config dir: the names read back.
    {
        let mut command = probe.command();
        command.args(["--session", "probe"]);
        let mut session = spawn_repl(command);
        let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
        assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
        let out = people_command(&mut session, ".mesh people info maki");
        check(
            out.contains("user: Maki (the name you gave)")
                && out.contains(&format!("Maki / 1111aaaa . {MAKI_ONE}")),
            "a user name survives a cold restart",
            &out,
        );
        let out = people_command(&mut session, ".mesh people info carol");
        check(
            out.contains("user: carol (the name they advertise)"),
            "the cleared alias stays cleared after a restart",
            &out,
        );
        // Clearing the only name left falls back to the short hash.
        let out = people_command(&mut session, ".mesh people name maki --clear");
        check(!out.contains("Error:"), "--clear of maki", &out);
        let out = people_command(&mut session, ".mesh people info a1b2c3d4");
        check(
            out.contains("user: a1b2c3d4 (no name; "),
            "with no alias and nothing advertised the user reads as its short hash",
            &out,
        );
        let status = exit_clean(&mut session);
        assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    }

    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Two sessions of one config dir on a real rnsd, both announcing. Each
/// hears the other as one of your own sessions, displayed `you / <session name>`, and
/// the bare local session name addresses it.
#[test]
fn an_own_sibling_session_reads_you_slash_its_session_name() {
    let Some(relay) = RnsdRelay::start("people-you") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("people-you", true, &[relay.port]).with_announce();
    let mut command = me.command();
    command.args(["--session", "probe"]);
    let mut alpha = spawn_repl(command);
    wait_for(&mut alpha, SESSION_PROMPT);
    me.wait_for_marker_count("MESH_STARTED", 1);
    let mut command = me.command();
    command.args(["--session", "beta"]);
    let mut beta = spawn_repl(command);
    wait_for(&mut beta, &session_prompt("beta"));
    me.wait_for_marker_count("MESH_STARTED", 2);

    let deadline = Instant::now() + Duration::from_secs(45);
    let list = loop {
        let list = people_command(&mut alpha, ".mesh people list");
        if list
            .lines()
            .any(|line| line.contains(" you ") && line.contains(" beta "))
        {
            break list;
        }
        assert!(
            Instant::now() < deadline,
            "beta never showed as user `you`, session `beta`: {list:?}"
        );
        thread::sleep(Duration::from_secs(1));
    };
    assert!(
        !list.lines().any(|line| line.contains(" probe ")),
        "this session is not listed as a peer: {list:?}"
    );
    let out = people_command(&mut alpha, ".mesh people info beta");
    let ok = out.contains("who: you / beta");

    let _ = exit_clean(&mut beta);
    let status = exit_clean(&mut alpha);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(
        ok,
        "`people info beta` reaches the sibling as you / beta: {out:?}"
    );
}

/// Cold start over a trust list where a card's advertised user name collides with a
/// name the owner gave: after the owner names that user, every access verb that acts
/// on them names them `<user> / <session>` (or the user's name for an identity-wide
/// verb) on its success line, never only by hash, and the bare session name the card
/// advertised addresses the one session.
#[test]
fn access_verb_lines_name_the_peer_through_the_people_view() {
    let relay = SilentRelay::start();
    let probe = Probe::new("people-access-lines", true, &[relay.port]);
    seed_colliding_people_trust_file(&probe.config_dir);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    let startup = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    assert!(startup.contains(MESH_ON_SUMMARY), "{startup:?}");
    probe.wait_for_marker("MESH_STARTED");

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };

    let out = people_command(&mut session, ".mesh people name d1d1d1d1 \"zed\"");
    check(out.contains("is now zed"), "name the card user", &out);
    // The colliding advertised `sam` stays hidden, the owner's `sam` addresses c0c0c0c0.
    let out = people_command(&mut session, ".mesh people info zed");
    check(
        out.contains("user: zed (the name you gave)") && out.contains("zed / den"),
        "the card user reads zed, its session zed / den",
        &out,
    );

    let out = people_command(&mut session, ".mesh access block session den --yes");
    check(
        out.contains("Blocked zed / den"),
        "access block names the session <user> / <session>",
        &out,
    );
    let out = people_command(&mut session, ".mesh access unblock session den --yes");
    check(
        out.contains("Unblocked zed / den"),
        "access unblock names the session <user> / <session>",
        &out,
    );
    let out = people_command(&mut session, ".mesh access trust user zed --yes");
    check(
        out.lines()
            .any(|line| line.starts_with("Trusted") && line.contains("zed")),
        "access trust of a user names the user on its success line",
        &out,
    );
    let out = people_command(&mut session, ".mesh access forget user zed --dry-run");
    check(
        out.contains("zed"),
        "access forget names the user it would erase",
        &out,
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Two nodes on one real rnsd, the other announcing: once the owner names the heard
/// user, the refusals `people status` and `messaging send` print for an untrusted
/// session and the success line of `access trust` name it `<user> / <session>`, not
/// only by its hash.
#[test]
fn lines_about_a_heard_named_session_name_it_user_slash_session() {
    let Some(relay) = RnsdRelay::start("people-lines") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("people-lines-me", true, &[relay.port]).with_announce();
    let mut command = me.command();
    command.args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    me.wait_for_marker("MESH_STARTED");
    let other = Probe::new("people-lines-other", true, &[relay.port]).with_announce();
    let mut command = other.command();
    command.args(["--session", "solo"]);
    let mut solo = spawn_repl(command);
    wait_for(&mut solo, &session_prompt("solo"));
    other.wait_for_marker("MESH_STARTED");
    let carol8 = other.own_identity()[..8].to_string();

    let deadline = Instant::now() + Duration::from_secs(30);
    let dest8 = loop {
        let list = people_command(&mut mine, ".mesh people list");
        if let Some(dest8) = sessions_of(&list, &carol8).into_iter().next() {
            break dest8;
        }
        assert!(
            Instant::now() < deadline,
            "the announce never arrived: {list:?}"
        );
        thread::sleep(Duration::from_secs(1));
    };

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };
    let out = people_command(&mut mine, &format!(".mesh people name {carol8} \"carol\""));
    check(out.contains("is now carol"), "name the user", &out);
    let who = format!("carol / {dest8}");

    let out = people_command(&mut mine, ".mesh people status carol");
    check(
        out.contains(&format!("Error: {who} is untrusted")),
        "the people status refusal names the session <user> / <session>",
        &out,
    );
    let out = people_command(&mut mine, ".mesh messaging send carol --yes hello");
    check(
        out.contains(&format!("Error: {who} is untrusted")),
        "the messaging send refusal names the session <user> / <session>",
        &out,
    );
    let out = people_command(&mut mine, ".mesh access trust session carol --yes");
    check(
        out.lines()
            .any(|line| line.starts_with(&format!("Trusted {who}"))),
        "the access trust success line names the session <user> / <session>",
        &out,
    );

    let _ = exit_clean(&mut solo);
    let status = exit_clean(&mut mine);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The words a user-facing access line must not use; help defines them once, under
/// the hood, after its guide.
const UNDER_THE_HOOD_WORDS: [&str; 4] = ["identity", "destination", "instance", "knock"];

/// Cold start with a node on and nobody heard: `.mesh access`, `.mesh access help` and
/// `.mesh help access` open with the "which one do I want?" guide and the state line,
/// and the guide uses only people and session words; the retired spellings
/// (`knocks`, `knock`, `untrust`, `--identity`) are refused, never aliased, and write
/// nothing; `access requests` with nothing filed says so; `access revoke --stale` with
/// nothing stale says so and keeps refusing `--yes` in favour of its prune token.
#[test]
fn access_help_opens_with_the_guide_and_the_retired_access_spellings_are_refused() {
    const STATE_LINE: &str =
        "stranger -trust-> trusted -revoke-> known -block-> blocked; forget -> stranger";
    let relay = SilentRelay::start();
    let probe = Probe::new("access-guide", true, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");
    let dir = probe.config_dir.clone();
    let own = probe.own_identity();
    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };

    for line in [".mesh access", ".mesh access help", ".mesh help access"] {
        let out = people_command(&mut session, line);
        let first = out.lines().map(str::trim).find(|row| !row.is_empty());
        check(
            first == Some("Which one do I want?"),
            &format!("`{line}` opens with the guide"),
            &out,
        );
        let guide = out.split(STATE_LINE).next().unwrap_or_default();
        check(
            out.lines().any(|row| row.trim() == STATE_LINE),
            &format!("`{line}` carries the state line"),
            &out,
        );
        for word in UNDER_THE_HOOD_WORDS {
            check(
                !guide.to_lowercase().contains(word),
                &format!("`{line}`'s guide says {word:?}"),
                guide,
            );
        }
    }

    let id = "ef".repeat(16);
    for line in [
        ".mesh access knocks".to_string(),
        format!(".mesh access knock {id} --yes"),
        format!(".mesh access untrust user {id}"),
        format!(".mesh access trust --identity {id} --yes"),
    ] {
        let out = people_command(&mut session, &line);
        check(
            out.contains("Error: "),
            &format!("`{line}` is refused"),
            &out,
        );
        check(
            !out.contains("No requests to be trusted") && !out.contains("Trusted "),
            &format!("`{line}` is no alias"),
            &out,
        );
    }
    check(
        foreign_trust_file_keys(&dir, "identities", &own).is_empty(),
        "the refused spellings wrote no grant",
        "",
    );

    let out = people_command(&mut session, ".mesh access requests");
    check(
        out.contains(
            "No requests to be trusted. A session that asks you to trust it appears here.",
        ),
        "an empty `access requests`",
        &out,
    );
    let out = people_command(&mut session, ".mesh access revoke --stale");
    check(
        out.contains("No trusted session has gone unheard for 30d; nothing to drop."),
        "`revoke --stale` with nothing stale",
        &out,
    );
    let out = people_command(&mut session, ".mesh access revoke --stale --yes");
    check(
        out.contains(
            "`.mesh access revoke --stale` takes `--confirm prune-<N>` from a dry run, not `--yes`.",
        ),
        "`revoke --stale --yes` keeps the token flow",
        &out,
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Two nodes on one real rnsd, both announcing. The owner names the other user, trusts
/// every session of theirs (the confirmation says so, now and later), revokes the user
/// with the dry-run token, and the user stays known: the request to be trusted the
/// other side then sends with `.mesh access ask` is announced at the idle prompt and
/// listed by `.mesh access requests`, both naming the asker `<user> / <session>` and
/// never by the under-the-hood words. `.mesh people name <TAB>` offers the named user.
#[test]
fn a_revoked_user_stays_known_and_their_request_to_be_trusted_reads_user_slash_session() {
    let Some(relay) = RnsdRelay::start("access-ask") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("access-ask-me", true, &[relay.port]).with_announce();
    let mut command = me.command();
    command.args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    me.wait_for_marker("MESH_STARTED");
    let other = Probe::new("access-ask-other", true, &[relay.port]).with_announce();
    let mut command = other.command();
    command.args(["--session", "probe"]);
    let mut theirs = spawn_repl(command);
    wait_for(&mut theirs, SESSION_PROMPT);
    other.wait_for_marker("MESH_STARTED");
    let carol8 = other.own_identity()[..8].to_string();
    let me8 = me.own_identity()[..8].to_string();

    let heard = |session: &mut Target, user8: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let list = people_command(session, ".mesh people list");
            if let Some(dest8) = sessions_of(&list, user8).into_iter().next() {
                return dest8;
            }
            assert!(
                Instant::now() < deadline,
                "the announce never arrived: {list:?}"
            );
            thread::sleep(Duration::from_secs(1));
        }
    };
    let dest8 = heard(&mut mine, &carol8);
    let my_dest8 = heard(&mut theirs, &me8);

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };
    let out = people_command(&mut mine, &format!(".mesh people name {carol8} \"carol\""));
    check(out.contains("is now carol"), "name the user", &out);

    let out = people_command(&mut mine, ".mesh access trust user carol --yes");
    check(
        out.contains("Trusted carol, every session of theirs, now and later - added."),
        "the user grant says it covers every session, now and later",
        &out,
    );
    let out = people_command(&mut mine, ".mesh access revoke user carol");
    check(
        out.contains(&format!("--confirm revoke-{carol8}")),
        "revoke user is a dry run naming its token",
        &out,
    );
    let out = people_command(
        &mut mine,
        &format!(".mesh access revoke user carol --confirm revoke-{carol8}"),
    );
    check(
        out.contains("Revoked carol: the trust in every session of theirs is gone. carol stays known but not trusted"),
        "revoke user keeps the user known",
        &out,
    );

    let out = people_command(
        &mut theirs,
        &format!(".mesh access ask {my_dest8} --yes --intro \"hello again\""),
    );
    check(
        out.contains("Asked "),
        "the other side asks to be trusted",
        &out,
    );

    let who = format!("carol / {dest8}");
    let idle = strip_escapes(&wait_for(&mut mine, "asks you to trust them"));
    let idle_row = idle.rsplit('\n').next().unwrap_or_default().to_string();
    check(
        idle_row.contains("[mesh:request]") && idle_row.contains(&who),
        "the idle request line names the asker <user> / <session>",
        &idle,
    );
    check(!idle.contains("knocks from"), "no knock wording", &idle);
    // The two-line announcement ends on its block hint; the prompt is painted again after.
    wait_for(&mut mine, &format!("block user {}", other.own_identity()));
    wait_for(&mut mine, SESSION_PROMPT);
    let out = people_command(&mut mine, ".mesh access requests");
    check(
        out.contains(&who),
        "a revoked user's request is listed, named <user> / <session>",
        &out,
    );

    // `people name <TAB>` offers the users by the names the people view uses; the wait
    // fails the test when no completion naming carol is painted.
    mine.send(".mesh people name \t").unwrap();
    wait_for(&mut mine, "carol");
    mine.send("\x1b").unwrap();
    mine.send("\x7f".repeat(40)).unwrap();

    let _ = exit_clean(&mut theirs);
    let status = exit_clean(&mut mine);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// `people_command` for a REPL whose prompt is `prompt` (a regex): sends `line` and
/// returns the escape-stripped transcript through the next prompt painted after a
/// cursor position query.
fn command_at(session: &mut Target, line: &str, prompt: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    let query = b"\x1b[6n";
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([Regex(prompt), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for the prompt after {line:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        let mut from = 0;
        while let Some(at) = involved[from..]
            .windows(query.len())
            .position(|window| window == query)
        {
            let at = from + at;
            session
                .send(cursor_position_reply(&involved[..at]))
                .expect("reply to the cursor position query");
            from = at + query.len();
            asked = true;
        }
        let painted = captures.get(0).unwrap_or_default() != query;
        seen.extend_from_slice(&involved);
        if painted && asked {
            let text = strip_escapes(&seen);
            return match text.find("\r\n") {
                Some(at) => text[at + 2..].to_string(),
                None => text,
            };
        }
    }
}

/// The `<user8> / <dest8>` hashes cell of the first `.mesh people list` row whose line
/// contains `needle`, as the dest8.
fn dest8_of_row(list: &str, needle: &str) -> Option<String> {
    let line = list.lines().find(|line| line.contains(needle))?;
    let chars: Vec<char> = line.chars().collect();
    let hex = |s: &[char]| {
        s.iter()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(c))
    };
    (0..chars.len().saturating_sub(18)).find_map(|at| {
        let window = &chars[at..at + 19];
        let (user, rest) = window.split_at(8);
        (hex(user) && rest[..3] == [' ', '/', ' '] && hex(&rest[3..]))
            .then(|| rest[3..].iter().collect())
    })
}

/// Cold start over a seeded trust list: `.mesh help` lists `.mesh session`; `people
/// name` refuses a `<user>/<session>` pointing at `session name` and writes nothing; a
/// session may be labelled with its own user's name (advertised or given), which reads
/// `<name> / <name>` while the bare name still reaches the user; another user's session
/// may not take it; `--clear` gives back the advertised session name.
#[test]
fn a_session_label_may_read_as_its_own_users_name_at_a_cold_prompt() {
    let relay = SilentRelay::start();
    let probe = Probe::new("session-label-own-user", true, &[relay.port]);
    seed_people_trust_file(&probe.config_dir);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");
    let dir = probe.config_dir.clone();
    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };

    let help = people_command(&mut session, ".mesh help");
    check(
        help.lines().any(|line| {
            line.contains(".mesh session ")
                && line.contains("Give one session the label you call it")
        }),
        ".mesh help lists .mesh session",
        &help,
    );

    let before = people_section(&dir);
    let out = people_command(&mut session, ".mesh people name carol/desk \"x\"");
    check(
        out.contains("`.mesh people name` names a user; to label one of their sessions run `.mesh session name <user>/<session> \"label\"`."),
        "people name refuses a session pointing at session name",
        &out,
    );
    check(
        people_section(&dir) == before,
        "the refusal writes nothing",
        &format!("{:?}", people_section(&dir)),
    );

    // Advertised user name `carol`, owner label `carol` on her session.
    let out = people_command(&mut session, ".mesh session name carol/desk \"carol\"");
    check(
        out.contains("carol / desk is now carol / carol;"),
        "a session label may read as its user's advertised name",
        &out,
    );
    let info = people_command(&mut session, ".mesh people info carol");
    check(
        info.contains("user: carol (the name they advertise)")
            && info.contains(&format!("carol / carol . {CAROL_ONE}")),
        "the bare name reaches the user, whose session reads carol / carol",
        &info,
    );
    let out = people_command(&mut session, ".mesh session name carol/carol --clear");
    check(
        out.contains("Cleared the label you gave 3333cccc; it shows as carol / desk."),
        "clearing gives back the advertised session name",
        &out,
    );

    // A name you give the user, then the same name (case aside) on her session.
    let out = people_command(&mut session, ".mesh people name carol \"Bob\"");
    check(out.contains("is now Bob"), "name the user Bob", &out);
    let out = people_command(&mut session, ".mesh session name Bob/desk \"bob\"");
    check(
        out.contains("Bob / desk is now Bob / bob;"),
        "a session label may read as its user's given name",
        &out,
    );
    let info = people_command(&mut session, ".mesh people info Bob");
    check(
        info.contains("user: Bob (the name you gave)"),
        "the bare name reaches the user",
        &info,
    );
    // A user's given name still collides with another user's session label.
    let out = people_command(&mut session, ".mesh session name a1b2c3d4/1111aaaa \"BOB\"");
    check(
        out.contains("Another user or session already has that name"),
        "another user's session may not take the name",
        &out,
    );
    let out = people_command(&mut session, ".mesh session name Bob/bob --clear");
    check(
        out.contains("Cleared the label you gave 3333cccc; it shows as Bob / desk."),
        "clearing the label",
        &out,
    );

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Two sessions of one user on one config dir and a real rnsd: `sib` is asked once
/// while it runs, so a path to it is held, then SIGKILLed. The survivor lists it as
/// `sib (ended)`, and `.mesh people status` typed by its name or its hash resolves and
/// fails within 3 s saying the session ended, never waiting out a link.
#[test]
fn a_sigkilled_sibling_session_reads_ended_and_status_of_it_fails_at_once() {
    let Some(relay) = RnsdRelay::start("sigkilled-sibling") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let probe = Probe::new("sigkilled-sibling", true, &[relay.port]).with_announce();
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    probe.wait_for_marker("MESH_STARTED");
    let mut command = probe.command();
    command.args(["--session", "sib"]);
    let mut sib = spawn_repl(command);
    wait_for(&mut sib, &session_prompt("sib"));
    probe.wait_for_marker_count("MESH_STARTED", 2);

    let list = people_command(&mut mine, ".mesh people list");
    let sib8 = dest8_of_row(&list, "sib").unwrap_or_else(|| panic!("no sib row: {list:?}"));
    // Asked while it runs, so a path to it is held.
    let alive = people_command(&mut mine, &format!(".mesh people status {sib8}"));

    let pid = sib.get_process().pid().to_string();
    let killed = Command::new("kill").args(["-9", &pid]).status().unwrap();
    assert!(killed.success());
    // Drain the pty so the killed process can finish exiting, then reap it as a shell
    // would; an unreaped or still-exiting pid reads as running.
    let _ = sib.expect(Eof);
    let _ = sib.get_process().wait();

    let list = people_command(&mut mine, ".mesh people list");
    assert!(
        list.lines()
            .any(|line| line.contains("sib (ended)") && line.contains(&sib8)),
        "the killed session reads ended: {list:?} (while alive: {alive:?})"
    );
    let ended = "you / sib ended (its process on this computer is gone), so it cannot answer; .mesh people list shows your running sessions.";
    let mut timings = Vec::new();
    for line in [
        ".mesh people status sib".to_string(),
        format!(".mesh people status {sib8}"),
        ".mesh people status sib".to_string(),
    ] {
        // A local read of the same token just before, as the pty round trip a refusal
        // at once would take on a host as loaded as it is now. Both are timed from
        // Enter: the echo of the typed line is the editor's, not the command's.
        let (_, control) = timed_people_command(&mut mine, &line.replacen(" status ", " info ", 1));
        let (out, waited) = timed_people_command(&mut mine, &line);
        assert!(out.contains(ended), "{line}: {out:?}");
        timings.push((line, waited, control));
    }
    eprintln!("(line, waited, people info just before): {timings:?}");
    // Timed from Enter, so the editor's echo of the typed line is not counted: a refusal
    // at once stays within 3 s, under the path wait and far under the 10 s link timeout.
    for (line, waited, control) in &timings {
        assert!(
            *waited <= Duration::from_secs(3),
            "{line} took {waited:?} (people info took {control:?}); all: {timings:?}"
        );
    }

    let status = exit_clean(&mut mine);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
}

/// A saved peer session that trusts this user is heard here, leaves with `.exit`, is
/// trusted here while it is away, and starts again (same session hash) under a new
/// `person_name`: within the link timeout and a few seconds more, with nothing typed but
/// `.mesh people list`, this node names its session by what its card advertises, from
/// one card request on the re-hear.
#[test]
fn a_peer_that_restarts_is_named_from_its_new_card_with_nothing_typed() {
    let Some(relay) = RnsdRelay::start("reheard-peer") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("reheard-me", true, &[relay.port]).with_announce();
    let log_path = me.temp_root.join("reheard-me.log");
    let mut command = me.command();
    command
        .env("COYOTE_LOG_PATH", &log_path)
        .env("COYOTE_LOG_LEVEL", "debug")
        .args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    me.wait_for_marker("MESH_STARTED");
    let my_id = me.own_identity();

    let peer = Probe::new("reheard-peer", true, &[relay.port]).with_announce();
    // A saved session keeps its instance id, so its session hash, across a restart.
    let path = peer.config_dir.join("config.yaml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("save_session: false\n"), "{text}");
    fs::write(
        &path,
        text.replace("save_session: false\n", "save_session: true\n"),
    )
    .unwrap();
    let set_person_name = |name: &str| {
        let path = peer.config_dir.join("config.yaml");
        let text = fs::read_to_string(&path).unwrap();
        let text = match text.find("  person_name: ") {
            Some(at) => {
                let end = at + text[at..].find('\n').unwrap() + 1;
                format!("{}  person_name: {name}\n{}", &text[..at], &text[end..])
            }
            None => text.replace(
                "  announce: true\n",
                &format!("  announce: true\n  person_name: {name}\n"),
            ),
        };
        fs::write(&path, text).unwrap();
    };
    set_person_name("Beatrice");
    let laptop = session_prompt("laptop");
    let mut command = peer.command();
    command.args(["--session", "laptop"]);
    let mut theirs = spawn_repl(command);
    wait_for(&mut theirs, &laptop);
    peer.wait_for_marker("MESH_STARTED");
    let peer_id = peer.own_identity();

    // The peer trusts this user; this node has not trusted it yet, so it asks it nothing.
    let out = command_at(
        &mut theirs,
        &format!(".mesh access trust user {my_id} --yes"),
        &laptop,
    );
    assert!(out.contains("Trusted"), "{out:?}");
    let peer8 = &peer_id[..8];
    let deadline = Instant::now() + Duration::from_secs(30);
    let laptop8 = loop {
        let list = people_command(&mut mine, ".mesh people list");
        if let Some(dest8) = dest8_of_row(&list, &format!("{peer8} / ")) {
            break dest8;
        }
        assert!(
            Instant::now() < deadline,
            "the peer was never heard: {list:?}"
        );
        thread::sleep(Duration::from_secs(1));
    };

    let _ = exit_clean(&mut theirs);
    let left = people_command(&mut mine, ".mesh people list");
    // Trusted while it is away: there is nothing to ask until it is heard again.
    let out = people_command(
        &mut mine,
        &format!(".mesh access trust user {peer_id} --yes"),
    );
    assert!(out.contains("Trusted"), "{out:?}");
    set_person_name("Beatrix");
    let mut command = peer.command();
    command.args(["--session", "laptop"]);
    let mut theirs = spawn_repl(command);
    wait_for(&mut theirs, &laptop);
    peer.wait_for_marker_count("MESH_STARTED", 2);
    let restarted = Instant::now();

    let named = |line: &str| {
        line.contains("Beatrix") && line.contains("laptop") && line.contains(laptop8.as_str())
    };
    let list = loop {
        let list = people_command(&mut mine, ".mesh people list");
        if list.lines().any(named) || restarted.elapsed() > Duration::from_secs(30) {
            break list;
        }
        thread::sleep(Duration::from_millis(500));
    };
    let waited = restarted.elapsed();
    let _ = exit_clean(&mut theirs);
    let status = exit_clean(&mut mine);
    assert!(
        list.lines().any(named),
        "the restarted peer ({laptop8}) was never named Beatrix / laptop: {list:?}\nafter its .exit: {left:?}"
    );
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    let cards: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(laptop8.as_str()))
        .collect();
    // Trusted while it was away, the peer is first asked over its old path; that ask
    // fails at the 10 s link timeout and the restarted peer, heard meanwhile, is asked
    // again at once, so the name lands within the link timeout and a few seconds more.
    assert!(
        waited <= Duration::from_secs(15),
        "named after {waited:?}: {cards:#?}"
    );
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    let reheard = format!("Mesh background status card for {laptop8} (Reheard): ");
    let asked: Vec<&str> = log.lines().filter(|line| line.contains(&reheard)).collect();
    assert_eq!(asked.len(), 1, "one card request on the re-hear: {asked:?}");
    assert!(asked[0].ends_with("read"), "{asked:?}");
}

/// Result lines speak of users and sessions: the refusal a session-less `.mesh on`
/// prints and the line a set objective prints say neither "this node" nor
/// "destination" nor "instance"; only a group help's "Under the hood" paragraph does.
#[test]
fn result_lines_at_a_cold_prompt_say_session_not_this_node_or_destination() {
    const BANNED: [&str; 5] = ["this node", "identity", "destination", "instance", "knock"];
    let relay = SilentRelay::start();
    let probe = Probe::new("result-words", false, &[relay.port]);
    let mut session = spawn_repl(probe.command());
    wait_for(&mut session, BARE_PROMPT);

    let mut failures = Vec::new();
    let mut check = |what: &str, out: &str| {
        let row = out
            .lines()
            .find(|line| line.contains(what))
            .unwrap_or_default()
            .to_ascii_lowercase();
        for word in BANNED {
            if row.contains(word) {
                failures.push(format!("{word:?} in the result line: {row}"));
            }
        }
    };

    let (_, refused) =
        command_row_and_transcript(&mut session, ".mesh on", NEEDS_SESSION, BARE_PROMPT);
    check(NEEDS_SESSION, &refused);

    session.send(".session probe\r").expect("enter a session");
    wait_for(&mut session, SESSION_PROMPT);
    command_prints(
        &mut session,
        ".mesh on --yes",
        JOINED_PROBE_PATTERN,
        SESSION_PROMPT,
    );
    let (_, set) = command_row_and_transcript(
        &mut session,
        ".mesh status \"probe objective\"",
        r"Objective set to",
        SESSION_PROMPT,
    );
    check("Objective set to", &set);

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The words only a group's one "Under the hood" paragraph may say.
const HELP_BANNED_WORDS: [&str; 5] = ["this node", "identity", "destination", "instance", "knock"];

/// The groups and the verbs each lists, as the Mesh-Commands wiki table names them.
const MESH_GROUPS: [(&str, &[&str]); 6] = [
    ("people", &["list", "name", "info", "status"]),
    (
        "access",
        &[
            "trust", "revoke", "block", "unblock", "forget", "requests", "ask",
        ],
    ),
    (
        "messaging",
        &["send", "broadcast", "inbox", "sync", "sent", "follow-up"],
    ),
    (
        "envoy",
        &["brief", "memory", "questions", "answer", "dismiss"],
    ),
    (
        "files",
        &[
            "list", "allow", "deny", "unshare", "requests", "grant", "refuse", "request", "fetch",
        ],
    ),
    ("config", &["show", "rotate-identity"]),
];

/// `people_command` waiting on the regex `prompt` and keeping the transcript as UTF-8,
/// so the help tables' box-drawing characters survive: everything the command printed
/// after the echoed line, through the next prompt.
fn transcript_at(session: &mut Target, line: &str, prompt: &str) -> String {
    session.send(format!("{line}\r")).expect("type the command");
    let query = b"\x1b[6n";
    let mut seen = Vec::new();
    let mut asked = false;
    loop {
        let captures = session
            .expect(Any([Regex(prompt), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for the prompt after {line:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        let mut from = 0;
        while let Some(at) = involved[from..]
            .windows(query.len())
            .position(|window| window == query)
        {
            let at = from + at;
            session
                .send(cursor_position_reply(&involved[..at]))
                .expect("reply to the cursor position query");
            from = at + query.len();
            asked = true;
        }
        let prompt_seen = captures.get(0).unwrap_or_default() != query;
        seen.extend_from_slice(&involved);
        if prompt_seen && asked {
            let text = utf8_text(&seen);
            return match text.find("\r\n") {
                Some(at) => text[at + 2..].to_string(),
                None => text,
            };
        }
    }
}

/// The rows of every bordered table in `text`, a wrapped cell's continuation lines
/// folded into the row they continue.
fn all_table_rows(text: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut continues = false;
    for line in transcript_lines(text) {
        let line = line.trim();
        if line.starts_with('┌') || line.starts_with('└') {
            continues = false;
            continue;
        }
        if !line.starts_with('│') {
            continue;
        }
        let cells = table_cells(line);
        if continues && cells.first().is_some_and(String::is_empty) {
            let row = rows.last_mut().unwrap();
            for (cell, more) in row.iter_mut().zip(cells) {
                if !more.is_empty() {
                    cell.push(' ');
                    cell.push_str(&more);
                }
            }
        } else {
            rows.push(cells);
            continues = true;
        }
    }
    rows
}

/// A row's first cell as the bare command word: backticks, a `.mesh <group>` prefix and
/// any arguments dropped.
fn command_word(cell: &str, group: &str) -> String {
    let cell = cell.replace('`', "");
    let cell = cell.trim();
    let cell = cell
        .strip_prefix(&format!(".mesh {group} "))
        .or_else(|| cell.strip_prefix(".mesh "))
        .unwrap_or(cell);
    cell.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// `text` with its "Under the hood" paragraph (the line naming it through the next
/// blank line) cut out, and how many such paragraphs it held.
fn without_under_the_hood(text: &str) -> (String, usize) {
    let mut kept = String::new();
    let mut paragraphs = 0;
    let mut inside = false;
    for line in transcript_lines(text) {
        if line.to_ascii_lowercase().contains("under the hood") {
            paragraphs += 1;
            inside = true;
            continue;
        }
        if inside && line.trim().is_empty() {
            inside = false;
        }
        if !inside {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    (kept, paragraphs)
}

/// The banned words `text` says, ignoring `allowed` (a verb's own name).
fn banned_words_in(text: &str, allowed: &str) -> Vec<&'static str> {
    let lower = text.to_ascii_lowercase().replace(allowed, "");
    HELP_BANNED_WORDS
        .into_iter()
        .filter(|word| lower.contains(word))
        .collect()
}

/// `.mesh help` at a cold prompt is a table of the groups, one line each,
/// and a short table of the concepts (users, sessions, envoys, trust, the propagation
/// node as where messages wait while a session is away), in user and session words.
#[test]
fn mesh_help_at_a_cold_prompt_is_a_group_table_and_a_concepts_table() {
    let relay = SilentRelay::start();
    let probe = Probe::new("help-top", false, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);

    let out = transcript_at(&mut session, ".mesh help", SESSION_PROMPT);
    let mut failures = Vec::new();
    let tables = transcript_lines(&out)
        .iter()
        .filter(|line| line.trim().starts_with('┌'))
        .count();
    if tables < 2 {
        failures.push(format!("a groups table and a concepts table, got {tables}"));
    }
    let rows = all_table_rows(&out);
    for (group, _) in MESH_GROUPS {
        let lines = rows
            .iter()
            .filter(|row| {
                row.first().is_some_and(|cell| {
                    cell.replace('`', "").starts_with(".mesh ") && command_word(cell, "") == group
                })
            })
            .count();
        if lines != 1 {
            failures.push(format!("group {group} has {lines} row(s), expected one"));
        }
    }
    let lower = out.to_ascii_lowercase();
    for concept in ["user", "session", "envoy", "trust", "propagation node"] {
        if !lower.contains(concept) {
            failures.push(format!("the concepts do not mention {concept:?}"));
        }
    }
    let propagation = rows
        .iter()
        .map(|row| row.join(" ").to_ascii_lowercase())
        .find(|row| row.contains("propagation node"));
    match propagation {
        Some(row) if row.contains("wait") => {}
        other => failures.push(format!(
            "the propagation node row says where messages wait: {other:?}"
        )),
    }
    let (plain, _) = without_under_the_hood(&out);
    let banned = banned_words_in(&plain, "rotate-identity");
    if !banned.is_empty() {
        failures.push(format!("`.mesh help` says {banned:?}"));
    }

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}\n\n{out}", failures.join("\n"));
}

/// `.mesh <group>`, `.mesh <group> help`, `.mesh <group> --help` and
/// `.mesh help <group>` print the same thing: the group's commands as a table, its
/// concepts, and exactly one "Under the hood" paragraph, the only place the protocol
/// words appear; `people help` carries the people-list states.
#[test]
fn every_group_help_is_one_table_of_its_commands_with_one_under_the_hood_paragraph() {
    let relay = SilentRelay::start();
    let probe = Probe::new("help-groups", false, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);

    let mut failures = Vec::new();
    for (group, verbs) in MESH_GROUPS {
        let spellings = [
            format!(".mesh {group}"),
            format!(".mesh {group} help"),
            format!(".mesh {group} --help"),
            format!(".mesh help {group}"),
        ];
        // A pty in cooked mode may double a line's `\r`; what the user sees is the same.
        let outs: Vec<String> = spellings
            .iter()
            .map(|line| transcript_at(&mut session, line, SESSION_PROMPT).replace('\r', ""))
            .collect();
        let base = outs[0].trim();
        for (line, out) in spellings.iter().zip(&outs).skip(1) {
            if out.trim() != base {
                failures.push(format!(
                    "`{line}` differs from `.mesh {group}`:\n{out}\n---\n{base}"
                ));
            }
        }
        let rows = all_table_rows(base);
        for verb in verbs {
            if !rows.iter().any(|row| {
                row.first()
                    .is_some_and(|cell| command_word(cell, group) == *verb)
            }) {
                failures.push(format!("`.mesh {group}` lists no {verb} row:\n{base}"));
            }
        }
        let (plain, paragraphs) = without_under_the_hood(base);
        if paragraphs != 1 {
            failures.push(format!(
                "`.mesh {group}` has {paragraphs} Under the hood paragraph(s):\n{base}"
            ));
        }
        let banned = banned_words_in(&plain, "rotate-identity");
        if !banned.is_empty() {
            failures.push(format!(
                "`.mesh {group}` says {banned:?} outside Under the hood:\n{plain}"
            ));
        }
        if group == "people" {
            for state in ["trusted", "known", "blocked (session)", "blocked (user)"] {
                if !base.contains(state) {
                    failures.push(format!("`.mesh people help` does not explain {state:?}"));
                }
            }
        }
    }

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The sentences of `text` outside its backtick spans and usage lines; the one-line
/// summary under the usage counts as one whether or not it ends in a full stop.
fn prose_sentences(text: &str) -> usize {
    let mut prose = String::new();
    let mut unterminated_lines = 0;
    for line in transcript_lines(text) {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.to_ascii_lowercase().starts_with("usage")
            || trimmed.starts_with(".mesh ")
            || trimmed.starts_with("dry-model)")
            || trimmed.starts_with("dryrun:")
        {
            continue;
        }
        if !trimmed.ends_with(['.', '?', '!']) {
            unterminated_lines += 1;
        }
        prose.push_str(trimmed);
        prose.push(' ');
    }
    let mut outside = String::new();
    for (at, piece) in prose.split('`').enumerate() {
        if at % 2 == 0 {
            outside.push_str(piece);
        } else {
            outside.push('X');
        }
    }
    let chars: Vec<char> = outside.chars().collect();
    unterminated_lines
        + (0..chars.len())
            .filter(|&i| {
                matches!(chars[i], '.' | '?' | '!')
                    && chars.get(i + 1).is_none_or(|next| next.is_whitespace())
            })
            .count()
}

/// `<group> <verb> --help` is the usage and two or three plain sentences,
/// in user and session words; `envoy brief --help` says the brief is what the envoy may
/// tell other sessions (objective, status card, your note), answering without
/// interrupting you.
#[test]
fn verb_help_is_usage_and_two_or_three_sentences_and_the_brief_help_says_what_it_shares() {
    let relay = SilentRelay::start();
    let probe = Probe::new("help-verbs", false, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);

    let mut failures = Vec::new();
    for (group, verb) in [
        ("people", "name"),
        ("people", "status"),
        ("access", "trust"),
        ("access", "ask"),
        ("messaging", "send"),
        ("messaging", "sync"),
        ("envoy", "brief"),
        ("envoy", "dismiss"),
        ("files", "fetch"),
        ("config", "show"),
    ] {
        let line = format!(".mesh {group} {verb} --help");
        let out = transcript_at(&mut session, &line, SESSION_PROMPT);
        if !out.contains(&format!(".mesh {group} {verb}")) {
            failures.push(format!("`{line}` shows no usage:\n{out}"));
        }
        let sentences = prose_sentences(&out);
        if !(2..=3).contains(&sentences) {
            failures.push(format!("`{line}` has {sentences} sentence(s):\n{out}"));
        }
        let banned = banned_words_in(&out, "rotate-identity");
        if !banned.is_empty() {
            failures.push(format!("`{line}` says {banned:?}:\n{out}"));
        }
        if verb == "brief" {
            let lower = out.to_ascii_lowercase();
            for word in [
                "objective",
                "status card",
                "note",
                "interrupt",
                "other sessions",
            ] {
                if !lower.contains(word) {
                    failures.push(format!("`{line}` does not mention {word:?}:\n{out}"));
                }
            }
        }
    }

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A typed `.mesh on` keeps the privacy preview and its warnings but ends
/// with the one joined line in place of the old summary block.
#[test]
fn a_typed_mesh_on_ends_its_preview_with_the_one_joined_line_and_no_summary_block() {
    let relay = SilentRelay::start();
    let probe = Probe::new("on-one-line", false, &[relay.port]);
    let mut command = probe.command();
    command.args(["--session", "probe"]);
    let mut session = spawn_repl(command);
    wait_for(&mut session, SESSION_PROMPT);

    let out = transcript_at(&mut session, ".mesh on --yes", SESSION_PROMPT);
    let lines = transcript_lines(&out);
    let after: Vec<&str> = lines
        .iter()
        .copied()
        .skip_while(|line| !line.starts_with("Turn it off again with"))
        .skip(1)
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty() && !line.starts_with("dryrun:"))
        .collect();
    let joined = after
        .iter()
        .filter(|line| is_joined_line(line, "probe"))
        .count();
    let other: Vec<&&str> = after
        .iter()
        .filter(|line| {
            !is_joined_line(line, "probe") && !line.to_ascii_uppercase().starts_with("WARNING")
        })
        .collect();

    let status = exit_clean(&mut session);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(out.contains(ON_PREVIEW), "the preview stays: {out}");
    assert_eq!(joined, 1, "one joined line after the preview: {out}");
    assert!(
        other.is_empty(),
        "nothing but the joined line and warnings after the preview: {other:?}\n{out}"
    );
}

/// On two running nodes on one real rnsd, session `review`
/// trusts this session but never served it anything; the owner's
/// `.mesh access trust session <it> --yes` or `.mesh access trust user <them> --yes`
/// fetches its card within seconds, so `.mesh people list` names it `<user> / review`.
#[test]
fn the_owners_trust_grant_fetches_the_card_of_a_session_that_never_served_it() {
    for by_user in [false, true] {
        let label = if by_user {
            "grant-user"
        } else {
            "grant-session"
        };
        let Some(relay) = RnsdRelay::start(label) else {
            eprintln!("skipped: no rnsd on the PATH");
            return;
        };
        let review_prompt = session_prompt("review");
        let them = Probe::new(&format!("{label}-them"), true, &[relay.port]).with_announce();
        let mut command = them.command();
        command.args(["--session", "review"]);
        let mut theirs = spawn_repl(command);
        wait_for(&mut theirs, &review_prompt);
        them.wait_for_marker("MESH_STARTED");
        let me = Probe::new(&format!("{label}-me"), true, &[relay.port]).with_announce();
        let mut command = me.command();
        command.args(["--session", "probe"]);
        let mut mine = spawn_repl(command);
        wait_for(&mut mine, SESSION_PROMPT);
        me.wait_for_marker("MESH_STARTED");
        let their_id = them.own_identity();
        let their8 = their_id[..8].to_string();
        let my8 = me.own_identity()[..8].to_string();

        let heard = |session: &mut Target, prompt: &str, user8: &str| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let list = transcript_at(session, ".mesh people list", prompt);
                if let Some(dest8) = sessions_of(&list, user8).into_iter().next() {
                    return dest8;
                }
                assert!(
                    Instant::now() < deadline,
                    "the announce never arrived: {list}"
                );
                thread::sleep(Duration::from_secs(1));
            }
        };
        let their_dest8 = heard(&mut mine, SESSION_PROMPT, &their8);
        let my_dest8 = heard(&mut theirs, &review_prompt, &my8);

        let out = transcript_at(
            &mut theirs,
            &format!(".mesh access trust session {my_dest8} --yes"),
            &review_prompt,
        );
        assert!(out.contains("Trusted "), "they trust this session: {out}");
        thread::sleep(Duration::from_secs(3));
        let hashes = format!("{their8} / {their_dest8}");
        let session_cell = |list: &str| {
            all_table_rows(list)
                .into_iter()
                .find(|row| row.last().is_some_and(|cell| *cell == hashes))
                .and_then(|row| row.get(1).cloned())
        };
        let before = transcript_at(&mut mine, ".mesh people list", SESSION_PROMPT);
        assert_eq!(
            session_cell(&before).as_deref(),
            Some(their_dest8.as_str()),
            "{label}: no card fetched before the grant, so the session reads its hash: {before}"
        );

        let grant = if by_user {
            format!(".mesh access trust user {their8} --yes")
        } else {
            format!(".mesh access trust session {their_dest8} --yes")
        };
        let out = transcript_at(&mut mine, &grant, SESSION_PROMPT);
        assert!(out.contains("Trusted "), "{grant}: {out}");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut list;
        loop {
            list = transcript_at(&mut mine, ".mesh people list", SESSION_PROMPT);
            if session_cell(&list).as_deref() == Some("review") || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }

        let _ = exit_clean(&mut theirs);
        let status = exit_clean(&mut mine);
        assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
        assert_eq!(
            session_cell(&list).as_deref(),
            Some("review"),
            "{grant}: the grant fetched the card, so the session is named review: {list}"
        );
    }
}

/// Two nodes on one real rnsd, both announcing, the owner trusting the other session. A
/// message the other side refuses (it has not trusted the owner yet) prints a refusal
/// whose remedy is spelled in the live `.mesh` prefix and leaves `.mesh messaging sent`
/// with no `Sent by your sessions` section: a failed send opens nothing. Once the other
/// side trusts the owner, a sent message prints `Sent <id8> to <user> / <session>
/// (<dest8>, via direct).`; the other side's envoy answers on the dry-run model, the
/// answer lands in the inbox as a `reply` in the message's thread, and the answered
/// message is no longer listed under `Sent by your sessions`.
#[test]
fn a_sent_messages_reply_lands_in_its_thread_and_closes_it_and_a_refused_send_opens_nothing() {
    let Some(relay) = RnsdRelay::start("message-thread") else {
        eprintln!("skipped: no rnsd on the PATH");
        return;
    };
    let me = Probe::new("message-thread-me", true, &[relay.port]).with_announce();
    let mut command = me.command();
    command.args(["--session", "probe"]);
    let mut mine = spawn_repl(command);
    wait_for(&mut mine, SESSION_PROMPT);
    me.wait_for_marker("MESH_STARTED");
    let other = Probe::new("message-thread-other", true, &[relay.port]).with_announce();
    let mut command = other.command();
    command.args(["--session", "probe"]);
    let mut theirs = spawn_repl(command);
    wait_for(&mut theirs, SESSION_PROMPT);
    other.wait_for_marker("MESH_STARTED");
    let carol8 = other.own_identity()[..8].to_string();
    let me8 = me.own_identity()[..8].to_string();

    let heard = |session: &mut Target, user8: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let list = people_command(session, ".mesh people list");
            if let Some(dest8) = sessions_of(&list, user8).into_iter().next() {
                return dest8;
            }
            assert!(
                Instant::now() < deadline,
                "the announce never arrived: {list:?}"
            );
            thread::sleep(Duration::from_secs(1));
        }
    };
    let dest8 = heard(&mut mine, &carol8);
    let my_dest8 = heard(&mut theirs, &me8);

    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str, out: &str| {
        if !ok {
            failures.push(format!("{what}: {out:?}"));
        }
    };
    let out = people_command(&mut mine, &format!(".mesh people name {carol8} \"carol\""));
    check(out.contains("is now carol"), "name the user", &out);
    let out = people_command(&mut mine, ".mesh access trust session carol --yes");
    check(out.contains("Trusted "), "trust the other session", &out);

    let out = people_command(
        &mut mine,
        ".mesh messaging send carol --yes \"refused, I hope\"",
    );
    check(
        out.contains("Error: "),
        "a send the other side has not trusted is refused",
        &out,
    );
    check(
        !out.contains("/mesh ") && out.contains(".mesh access trust session "),
        "the refusal spells its remedy in the live `.mesh` prefix",
        &out,
    );
    let out = people_command(&mut mine, ".mesh messaging sent");
    check(
        out.contains("Asked by your sessions: none") && !out.contains("Sent by your sessions"),
        "a refused send opens no message entry",
        &out,
    );

    let out = people_command(
        &mut theirs,
        &format!(".mesh access trust session {my_dest8} --yes"),
    );
    check(out.contains("Trusted "), "the other side trusts back", &out);

    // Trusting back sends this session a status request, which lifts the stop that its
    // refused card fetch left, so the other session's card arrives and names it.
    let hashes = format!("{carol8} / {dest8}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = transcript_at(&mut mine, ".mesh people list", SESSION_PROMPT);
        let named = all_table_rows(&list)
            .into_iter()
            .find(|row| row.last().is_some_and(|cell| *cell == hashes))
            .and_then(|row| row.get(1).cloned());
        if named.as_deref() == Some("probe") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the card never named the session that trusted back: {list}"
        );
        thread::sleep(Duration::from_secs(1));
    }
    let who = "carol / probe".to_string();

    let out = people_command(
        &mut mine,
        ".mesh messaging send carol --yes \"are you there?\"",
    );
    let sent_line = out
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Sent "))
        .unwrap_or_default()
        .to_string();
    let id8 = sent_line
        .strip_prefix("Sent ")
        .and_then(|rest| rest.get(..8))
        .unwrap_or_default()
        .to_string();
    check(
        id8.len() == 8 && sent_line == format!("Sent {id8} to {who} ({dest8}, via direct)."),
        "the sent line names the session <user> / <session> before its hash",
        &out,
    );
    let reply_in_thread = |text: &str| {
        text.lines().map(str::trim).any(|line| {
            line.starts_with(&format!("reply . from {who} ({dest8}) . "))
                && line.contains(&format!(" . thread {id8}"))
        })
    };
    // The envoy's answer is announced at the idle prompt, which is painted again after.
    let idle = strip_escapes(&wait_for(
        &mut mine,
        &literally(&format!("{who} replies: ")),
    ));
    check(
        idle.contains("[mesh:reply]"),
        "the answer is announced as a reply",
        &idle,
    );
    wait_for(&mut mine, &literally("(full text: .mesh messaging inbox)"));
    wait_for(&mut mine, SESSION_PROMPT);
    let inbox = people_command(&mut mine, ".mesh messaging inbox");
    check(
        reply_in_thread(&inbox),
        "the reply lands in the inbox as a reply in the message's thread",
        &inbox,
    );
    let out = people_command(&mut mine, ".mesh messaging sent");
    check(
        out.contains("Asked by your sessions: none")
            && !out.contains(&format!(" . id {id8}"))
            && !out.contains("Sent by your sessions"),
        "the answered message is no longer listed as sent",
        &out,
    );

    let _ = exit_clean(&mut theirs);
    let status = exit_clean(&mut mine);
    assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
