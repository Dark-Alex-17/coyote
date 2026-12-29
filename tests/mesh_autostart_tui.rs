//! Black-box coverage of the mesh autostart through the full-screen UI, the
//! shell a terminal gets by default: `mesh.enabled: true` with a session held
//! joins before the first prompt without asking, the joined line lands in the
//! transcript rather than on the terminal under it, and a quit stops the node
//! before the process leaves with the terminal restored.
//!
//! Like `mesh_autostart_repl.rs` it stands in for rnsd with a private-relay
//! interface pointing at a loopback listener this test owns, accepted and held
//! silent, so nothing leaves the machine and no fixed port is taken. The binary
//! runs through the shared pty harness, so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_llm::{Chunk, FakeLlm, Reply};
use common::pty::{Pty, strip_ansi};
use common::tui_harness::*;

/// A cold debug build opens a vault, resolves a model and starts a Reticulum
/// transport before its first frame.
const MESH_DEADLINE: Duration = Duration::from_secs(60);

/// The start of the one line every join prints once the node is up.
const MESH_ON_SUMMARY: &str = "Joined the mesh as ";

/// What a typed `.mesh on` shows or asks before it joins; the join config.yaml
/// asks for shows none of it.
const ASKING_TEXT: [&str; 5] = [
    "Joining the mesh for session",
    "Join the mesh on",
    "What leaves this machine",
    "Join anyway?",
    "(y/N)",
];

/// How often a filesystem or socket poll reads the pty while it waits.
const POLL_READ: Duration = Duration::from_millis(100);

/// A loopback TCP listener that accepts every connection and holds it open,
/// silently, counting what it accepted.
struct SilentRelay {
    port: u16,
    accepted: Arc<AtomicUsize>,
}

impl SilentRelay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                });
            }
        });
        Self { port, accepted }
    }

    fn wait_for_a_connection(&self, pty: &mut Pty) {
        let connected = || self.accepted.load(Ordering::SeqCst) > 0;
        let deadline = Instant::now() + MESH_DEADLINE;
        while !connected() {
            assert!(
                Instant::now() < deadline,
                "the node never connected to the relay:\n{}",
                pty.transcript()
            );
            pty.read_until(pty.raw().len(), POLL_READ, |_| connected());
        }
    }
}

fn marker_log(dir: &Path, marker: &str) -> PathBuf {
    dir.join(format!("mesh-events-{marker}.log"))
}

fn marker_count(dir: &Path, marker: &str) -> usize {
    fs::read_to_string(marker_log(dir, marker))
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == marker)
        .count()
}

/// Hooks are spawned, not awaited, by the binary; bounded poll until the
/// marker has been written `count` times. The pty is drained while polling:
/// a full-screen UI whose output nobody reads blocks on its next frame, and
/// the line that would run the hook never gets dispatched.
fn wait_for_markers(pty: &mut Pty, dir: &Path, marker: &str, count: usize) {
    let written = || marker_count(dir, marker) >= count;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !written() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} {marker} hook marker(s):\n{}",
            pty.transcript()
        );
        pty.read_until(pty.raw().len(), POLL_READ, |_| written());
    }
}

fn wait_for_marker(pty: &mut Pty, dir: &Path, marker: &str) {
    wait_for_markers(pty, dir, marker, 1);
}

/// The mesh block and the start and stop hooks, appended to the harness's
/// dry-run config.
fn mesh_config(dir: &Path, relay_port: u16) -> String {
    let hook = |marker: &str| {
        format!(
            "  mesh.{}:\n    - name: mark\n      command: 'echo {marker} >> \"{}\"'\n",
            marker
                .strip_prefix("MESH_")
                .expect("hook markers start with MESH_")
                .to_lowercase(),
            marker_log(dir, marker).display()
        )
    };
    format!(
        "save_session: false\n\
         hooks:\n\
         {started}\
         {stopped}\
         mesh:\n\
         \x20 enabled: true\n\
         \x20 announce: false\n\
         \x20 rnsd: {{port: {relay_port}}}\n",
        started = hook("MESH_STARTED"),
        stopped = hook("MESH_STOPPED"),
    )
}

/// Spawns the full-screen UI (no shell flag) under `dir` with the private
/// rnsd config dir and temp dir the mesh suites use.
fn spawn_mesh_tui(dir: &Path, args: &[&str]) -> Pty {
    let tmp = dir.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let rnsd = dir.join("rnsd-config");
    spawn_with_args(
        dir,
        &[
            ("COYOTE_TEST_RNSD_CONFIG_DIR", rnsd.to_str().unwrap()),
            ("TMPDIR", tmp.to_str().unwrap()),
        ],
        args,
    )
}

/// With a session held the full-screen UI joins before its first prompt with
/// the one joined line in the transcript and no question, and Ctrl+D stops the
/// node (`mesh.stopped`) before the process exits 0 with the tty cooked and
/// nothing mesh-related printed under the screen.
#[test]
fn the_tui_with_mesh_enabled_joins_before_the_first_prompt_and_stops_the_node_on_quit() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    // The screen moves the cursor over blank cells instead of writing spaces, so
    // the line is matched with its whitespace squeezed out.
    let summary = squeezed(MESH_ON_SUMMARY);
    let shows_summary =
        |raw: &[u8]| squeezed(&strip_ansi(&String::from_utf8_lossy(raw))).contains(&summary);
    assert!(
        pty.read_until(0, MESH_DEADLINE, shows_summary),
        "the joined line never appeared:\n{}",
        pty.transcript()
    );
    let screen = pty.transcript();
    let pid = child_pid(&screen);
    let entered = find(pty.raw(), ENTER_ALT, 0).expect("the full-screen UI never started");
    assert!(
        !shows_summary(&pty.raw()[..entered]),
        "the joined line must be drawn inside the alternate screen, not printed before it"
    );
    let flat = squeezed(&screen);
    for asking in ASKING_TEXT {
        assert!(
            !flat.contains(&squeezed(asking)),
            "autostart must not ask or preview ({asking:?}): {screen}"
        );
    }
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    relay.wait_for_a_connection(&mut pty);

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    let after = printed_after_the_leave(&pty);
    assert!(
        !after.to_lowercase().contains("mesh"),
        "nothing mesh-related is printed under the screen: {after:?}"
    );
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
    assert_eq!(
        marker_count(&dir, "MESH_STARTED"),
        1,
        "one join at start-up"
    );
    assert_eq!(
        marker_count(&dir, "MESH_STOPPED"),
        1,
        "one stop on the way out"
    );
    // SAFETY: kill with signal 0 only checks that the pid exists.
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "the process is gone once the wrapper reported its exit"
    );
}

/// The refusal a typed `.mesh on` gives without a session.
const NEEDS_SESSION: &str = "Mesh needs a session";

/// The start of the note the first finished line gets when the start-up join
/// had no session to join with.
const SESSION_NOTE: &str = "The mesh starts with a session";

/// The run of the wide welcome wordmark's fifth row before its first space.
const WORDMARK_ROW: &str = "╚██████╗╚██████╔╝";
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Waits, as long as a join may take, until the squeezed text written at or
/// after raw offset `from` contains `needle`.
fn wait_for_mesh_text(pty: &mut Pty, needle: &str, from: usize, what: &str) {
    let needle = squeezed(needle);
    assert!(
        pty.read_until(from, MESH_DEADLINE, |raw| {
            squeezed(&strip_ansi(&String::from_utf8_lossy(raw))).contains(&needle)
        }),
        "{what} never appeared:\n{}",
        pty.transcript()
    );
}

/// Squeezed text the binary wrote before it entered the alternate screen.
fn printed_before_the_screen(pty: &Pty) -> String {
    let entered = find(pty.raw(), ENTER_ALT, 0).expect("the full-screen UI never started");
    squeezed(&strip_ansi(&String::from_utf8_lossy(&pty.raw()[..entered])))
}

/// Squeezed text of a full repaint, tall enough for a few exchanges.
fn squeezed_frame(pty: &mut Pty) -> String {
    squeezed(&flipped_frame(pty))
}

/// Failed precondition through the full-screen UI: `mesh.enabled: true`
/// with no session refuses the join quietly. The welcome is drawn as it is
/// without the mesh, no refusal, note or join notice is drawn or printed on
/// the terminal before or after the screen, and no node starts. The UI
/// stays usable and a quit exits 0 with the tty restored.
#[test]
fn the_tui_with_mesh_enabled_but_no_session_keeps_the_welcome_and_stays_off() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-no-session");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &[]);

    wait_for_mesh_text(&mut pty, "no session", 0, "the first frame");
    // The first frames show the wordmark building in; once they stop a repaint
    // shows it whole.
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(2));
    let booted = squeezed(&strip_ansi(&ctrl_l_frame(&mut pty)));
    assert!(
        booted.contains(WORDMARK_ROW) && booted.contains(VERSION),
        "the welcome is drawn whole with the mesh enabled and no session:\n{booted}"
    );
    for quiet in [NEEDS_SESSION, SESSION_NOTE, "Joining the mesh"] {
        assert!(
            !squeezed(&pty.transcript()).contains(&squeezed(quiet)),
            "nothing about the refused join is shown at start-up ({quiet:?}):\n{booted}"
        );
    }
    let typed_at = pty.raw().len();
    pty.send(b".info\r").unwrap();
    wait_for_mesh_text(
        &mut pty,
        INFO_LAST_ROW,
        typed_at,
        "`.info` after the refused join",
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert!(
        !printed_before_the_screen(&pty).contains(&squeezed(NEEDS_SESSION)),
        "the refusal is never printed before the screen"
    );
    let after = printed_after_the_leave(&pty);
    assert!(!after.to_lowercase().contains("mesh"), "{after:?}");
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 0, "no node was started");
    assert_eq!(relay.accepted.load(Ordering::SeqCst), 0, "{transcript}");
}

/// Without a session, the reply to the first message is followed by the one
/// note that the mesh starts with a session; the second message's reply is
/// not, so the note is on screen exactly once. The dry-run echo renders the
/// markdown, so the asterisk-free form of a message is its reply.
#[test]
fn without_a_session_the_first_reply_is_followed_by_the_session_note_once() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-session-note");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &[]);
    let note = squeezed(SESSION_NOTE);

    wait_for_mesh_text(&mut pty, "no session", 0, "the first frame");
    submit_and_settle(&mut pty, "**first** qz-note-a", "the first message");
    let frame = squeezed_frame(&mut pty);
    let reply = frame.find("firstqz-note-a").expect("the first reply");
    let shown = frame.find(&note).unwrap_or_else(|| {
        panic!("the note does not follow the first reply:\n{frame}");
    });
    assert!(reply < shown, "the note comes after the reply:\n{frame}");
    assert!(
        frame.contains(&squeezed(".session to join")),
        "the note names the session command:\n{frame}"
    );

    submit_and_settle(&mut pty, "**second** qz-note-b", "the second message");
    let frame = squeezed_frame(&mut pty);
    assert!(
        frame.contains("secondqz-note-b"),
        "the second reply:\n{frame}"
    );
    assert_eq!(
        frame.matches(&note).count(),
        1,
        "the note is given once:\n{frame}"
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 0, "no node was started");
    assert_eq!(relay.accepted.load(Ordering::SeqCst), 0, "{transcript}");
}

/// `mesh.enabled: false` with a session held never joins: no joined line, no
/// connection to the relay, no start hook, and a clean exit.
#[test]
fn the_tui_with_mesh_disabled_never_joins() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-disabled");
    let _guard = TempDirGuard(dir.clone());
    let config = mesh_config(&dir, relay.port).replace("enabled: true", "enabled: false");
    write_config(&dir, &config);
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    pty.wait_for("probe", MESH_DEADLINE).unwrap();
    // Fixed: a join that never comes paints nothing to wait on.
    pty.read_for(Duration::from_secs(3));
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert!(
        !squeezed(&transcript).contains(&squeezed(MESH_ON_SUMMARY)),
        "{transcript}"
    );
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 0);
    assert_eq!(relay.accepted.load(Ordering::SeqCst), 0);
}

/// `--no-mesh` under `mesh.enabled: true` with a session held skips the join the
/// UI runs before its first prompt: a `.info` typed after it answers with no
/// joined line drawn, no start hook and no connection to the relay.
#[test]
fn the_tui_with_no_mesh_skips_the_join_before_the_first_prompt() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-no-mesh");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--no-mesh", "--session", "probe"]);

    pty.wait_for("probe", MESH_DEADLINE).unwrap();
    // The start-up join is awaited before the loop reads a line, so an answered
    // `.info` comes after any join there would have been.
    let typed_at = pty.raw().len();
    pty.send(b".info\r").unwrap();
    wait_for_mesh_text(&mut pty, INFO_LAST_ROW, typed_at, "`.info`");
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    for joining in ["Joining the mesh", MESH_ON_SUMMARY] {
        assert!(
            !squeezed(&transcript).contains(&squeezed(joining)),
            "{joining:?}: {transcript}"
        );
    }
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 0);
    assert_eq!(relay.accepted.load(Ordering::SeqCst), 0);
}

/// `--no-mesh` only skips the start-up join: a `.mesh on --yes` typed into the UI
/// afterwards joins for the session (one start hook), and Ctrl+D
/// stops that node exactly once.
#[test]
fn the_tui_with_no_mesh_still_joins_on_a_typed_mesh_on() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-no-mesh-on");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--no-mesh", "--session", "probe"]);

    pty.wait_for("probe", MESH_DEADLINE).unwrap();
    let typed_at = pty.raw().len();
    pty.send(b".info\r").unwrap();
    wait_for_mesh_text(&mut pty, INFO_LAST_ROW, typed_at, "`.info`");
    assert_eq!(
        marker_count(&dir, "MESH_STARTED"),
        0,
        "no node before `.mesh on`"
    );

    pty.send(b".mesh on --yes\r").unwrap();
    // The joined line is redrawn piecemeal over the `.info` table, so the start
    // hook is the join's observable here, not the text.
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
    assert_eq!(
        marker_count(&dir, "MESH_STARTED"),
        1,
        "only the typed `.mesh on`"
    );
    assert_eq!(marker_count(&dir, "MESH_STOPPED"), 1);
}

/// A bulletin without `--yes` asks in a dialog that shows what a bulletin reaches: a
/// no or an Esc sends nothing, a yes goes on to the empty report of a mesh with no
/// trusted session, and a `--yes` after the quoted text goes there without asking.
/// Every answer closes the dialog.
#[test]
fn a_tui_broadcast_asks_in_a_dialog_unless_yes_follows_the_quoted_text() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-broadcast-yes");
    let _guard = TempDirGuard(dir.clone());
    let config = format!("command_prefix: slash\n{}", mesh_config(&dir, relay.port));
    write_config(&dir, &config);
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    let command = "/mesh messaging broadcast \"hi\"";
    let sent_nothing = "No trusted session is reachable right now";
    let dialog = [
        "Send the bulletin?",
        "every session you trust that is reachable",
        "y = yes",
    ];
    let assert_closed = |frame: &str, what: &str| {
        assert!(
            !frame.contains("y=yes") && !frame.contains("Esc=cancel"),
            "the dialog is still up after {what}: {frame}"
        );
    };

    let typed_at = pty.raw().len();
    pty.send(format!("{command}\r").as_bytes()).unwrap();
    wait_for_the_modal(&mut pty, typed_at, command, &dialog);
    pty.read_for(HOTKEY_GAP);
    pty.send(b"n").unwrap();
    wait_for_mesh_text(
        &mut pty,
        "Nothing was sent.",
        typed_at,
        "the declined bulletin",
    );
    let frame = squeezed(&repainted_frame_showing(
        &mut pty,
        "Nothing was sent.",
        "the declined bulletin",
    ));
    assert_closed(&frame, "a no");
    let declined = frame
        .rfind(&squeezed(command))
        .unwrap_or_else(|| panic!("the declined line is not in the transcript: {frame}"));
    let after = &frame[declined..];
    assert!(after.contains(&squeezed("Nothing was sent.")), "{after}");
    assert!(
        !after.contains(&squeezed(sent_nothing)) && !after.contains("Bulletin"),
        "a no sends nothing: {after}"
    );

    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    let typed_at = pty.raw().len();
    pty.send(format!("{command}\r").as_bytes()).unwrap();
    wait_for_the_modal(&mut pty, typed_at, command, &dialog);
    esc_cancels_the_modal(&mut pty, command);
    // The declined bulletin's line is already on screen, so the frame waited for shows
    // the line twice.
    let nothing_sent = squeezed("Nothing was sent.");
    let mut frame = String::new();
    for _ in 0..REPAINTS {
        frame = squeezed(&flipped_frame(&mut pty));
        if frame.matches(&nothing_sent).count() >= 2 {
            break;
        }
    }
    let cancelled = frame
        .rfind(&squeezed(command))
        .unwrap_or_else(|| panic!("the cancelled line is not in the transcript: {frame}"));
    let since = &frame[cancelled..];
    assert!(
        since.contains(&nothing_sent),
        "the bulletin cancelled with Esc never said so: {frame}"
    );
    assert!(
        !since.contains(&squeezed(sent_nothing)) && !since.contains("Bulletin"),
        "an Esc sends nothing: {since}"
    );

    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    let typed_at = pty.raw().len();
    pty.send(format!("{command}\r").as_bytes()).unwrap();
    wait_for_the_modal(&mut pty, typed_at, command, &dialog);
    pty.read_for(HOTKEY_GAP);
    pty.send(b"y").unwrap();
    wait_for_mesh_text(&mut pty, sent_nothing, typed_at, "the confirmed bulletin");
    let frame = squeezed(&repainted_frame_showing(
        &mut pty,
        sent_nothing,
        "the confirmed bulletin",
    ));
    assert_closed(&frame, "a yes");

    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    let typed_at = pty.raw().len();
    pty.send(b"/mesh messaging broadcast \"hi\" --yes\r")
        .unwrap();
    wait_for_mesh_text(
        &mut pty,
        sent_nothing,
        typed_at,
        "the empty bulletin report",
    );
    let since = squeezed(&strip_ansi(&String::from_utf8_lossy(
        &pty.raw()[typed_at..],
    )));
    assert!(
        !since.contains("Esc=cancel"),
        "a --yes after the quoted text asks nothing: {since}"
    );
    let frame = squeezed(&repainted_frame_showing(
        &mut pty,
        sent_nothing,
        "the empty bulletin report",
    ));
    let confirmed = frame
        .rfind(&squeezed("\"hi\" --yes"))
        .unwrap_or_else(|| panic!("the confirmed line is not in the transcript: {frame}"));
    let after = &frame[confirmed..];
    assert!(after.contains(&squeezed(sent_nothing)), "{after}");

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}

/// After the join, lines typed into the UI keep the mesh hosted: a chat turn
/// leaves the node up, a typed `.mesh off --yes` runs the `mesh.stopped` hook
/// through the hook bridge, and a typed `.exit` then leaves with exit 0,
/// the tty restored, nothing mesh-related printed under the screen, and no
/// second stop.
#[test]
fn lines_typed_after_the_join_keep_the_hooks_live_and_exit_stops_nothing_twice() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-autostart-lines");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    relay.wait_for_a_connection(&mut pty);

    submit_and_settle(&mut pty, "hello mesh probe qz4", "the chat turn");
    // Fixed: a stop the turn must not cause has no output to wait on.
    pty.read_for(Duration::from_secs(2));
    assert_eq!(
        marker_count(&dir, "MESH_STOPPED"),
        0,
        "a chat turn must not stop the node"
    );

    wait_until_no_turn_runs(&mut pty, "the chat turn");
    pty.send(b".mesh off --yes\r").unwrap();
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");

    pty.send(b".exit\r").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    let after = printed_after_the_leave(&pty);
    assert!(
        !after.to_lowercase().contains("mesh"),
        "nothing mesh-related is printed under the screen: {after:?}"
    );
    assert!(
        !printed_before_the_screen(&pty).contains(&squeezed(MESH_ON_SUMMARY)),
        "the joined line is drawn on the screen"
    );
    // Fixed: room for a second stop hook that must not come.
    pty.read_for(Duration::from_millis(500));
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 1);
    assert_eq!(
        marker_count(&dir, "MESH_STOPPED"),
        1,
        "a node already stopped by `.mesh off` is not stopped again on exit"
    );
}

/// Under `command_prefix: slash` the full-screen UI reads mesh output with the
/// configured sigil, as the line-editor REPL does: `/mesh off` with the node
/// already off names `/mesh on` as the way to join again, never the dot form
/// the prefix does not accept.
#[test]
fn under_slash_the_tui_spells_mesh_hints_with_the_slash_sigil() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-slash");
    let _guard = TempDirGuard(dir.clone());
    let config = format!("command_prefix: slash\n{}", mesh_config(&dir, relay.port))
        .replace("enabled: true", "enabled: false");
    write_config(&dir, &config);
    let mut pty = spawn_mesh_tui(&dir, &[]);

    wait_for_mesh_text(&mut pty, "dry-model", 0, "the first prompt");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    let typed_at = pty.raw().len();
    pty.send(b"/mesh off\r").unwrap();
    wait_for_mesh_text(&mut pty, "joins again", typed_at, "the already-off line");
    // Fixed: room for a dot hint that must not follow the line.
    pty.read_for(Duration::from_millis(500));
    let after = squeezed(&strip_ansi(&String::from_utf8_lossy(
        &pty.raw()[typed_at..],
    )));
    assert!(
        after.contains(&squeezed("`/mesh on` joins again")),
        "the already-off line under slash must name `/mesh on`: {after}"
    );
    assert!(
        !after.contains(&squeezed("`.mesh on` joins")),
        "a dot hint under slash names a sigil the prefix does not accept: {after}"
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert_eq!(relay.accepted.load(Ordering::SeqCst), 0);
}

/// While a turn is held, a typed `/mesh status` runs at once and its card is
/// drawn before the turn ends, while `/mesh off --yes` waits behind the turn
/// and stops the node only once the turn has ended.
#[test]
fn during_a_turn_mesh_status_runs_at_once_and_mesh_off_waits_for_the_turn() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-mid-turn");
    let _guard = TempDirGuard(dir.clone());
    let release = dir.join("release");
    let fake = FakeLlm::start(vec![Reply::Streamed(vec![
        Chunk::Text("part one mt5 ".to_string()),
        Chunk::WaitFor(release.clone()),
        Chunk::Text("reply one mt5".to_string()),
    ])]);
    let mesh = format!(
        "command_prefix: slash\n{}",
        mesh_config(&dir, relay.port).replacen("save_session: false\n", "", 1)
    );
    write_fake_llm_config_with(&dir, &fake, &mesh);
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    let turn_at = pty.raw().len();
    pty.send(b"first prompt mt5\r").unwrap();
    wait_for_squeezed_after(&mut pty, "part one mt5", turn_at, "the held stream");
    pty.read_for(Duration::from_millis(300));

    let status_at = pty.raw().len();
    pty.send(b"/mesh status\r").unwrap();
    wait_for_mesh_text(
        &mut pty,
        "envoy memory:",
        status_at,
        "the output of `/mesh status`",
    );
    let at = repaint_until(&mut pty, 40, 101, |f| f.contains("Esc to interrupt"));
    assert!(
        since(&pty, at).contains("Esc to interrupt"),
        "the turn was no longer running when `/mesh status` showed:\n{}",
        pty.transcript()
    );

    let off_at = pty.raw().len();
    pty.send(b"/mesh off --yes\r").unwrap();
    let at = repaint_showing(&mut pty, 40, 101, &["pending: 1"]);
    assert!(
        squeezed(&since(&pty, at)).contains("pending:1"),
        "`/mesh off` typed during the turn was not queued:\n{}",
        pty.transcript()
    );
    // Fixed: room for a stop that must not come while the turn runs.
    pty.read_for(Duration::from_millis(800));
    assert_eq!(
        marker_count(&dir, "MESH_STOPPED"),
        0,
        "`/mesh off` ran before the turn ended"
    );

    fs::write(&release, b"").unwrap();
    wait_for_squeezed_after(&mut pty, "reply one mt5", off_at, "the end of the turn");
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
    wait_for_mesh_text(
        &mut pty,
        "Mesh is off for this session",
        off_at,
        "the line `/mesh off` prints",
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert_eq!(fake.served(), 1);
}

/// While a turn is held, a typed bulletin asks in its dialog over the running
/// turn and the answer is carried out before the turn ends: a no sends
/// nothing, a yes goes on to the empty report of a mesh with no trusted
/// session.
#[test]
fn during_a_turn_a_bulletin_asks_over_the_turn_and_answers_before_it_ends() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-mid-turn-confirm");
    let _guard = TempDirGuard(dir.clone());
    let release = dir.join("release");
    let fake = FakeLlm::start(vec![Reply::Streamed(vec![
        Chunk::Text("part one mt6 ".to_string()),
        Chunk::WaitFor(release.clone()),
        Chunk::Text("reply one mt6".to_string()),
    ])]);
    let mesh = format!(
        "command_prefix: slash\n{}",
        mesh_config(&dir, relay.port).replacen("save_session: false\n", "", 1)
    );
    write_fake_llm_config_with(&dir, &fake, &mesh);
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    let turn_at = pty.raw().len();
    pty.send(b"first prompt mt6\r").unwrap();
    wait_for_squeezed_after(&mut pty, "part one mt6", turn_at, "the held stream");
    pty.read_for(Duration::from_millis(300));

    let command = "/mesh messaging broadcast \"hi\"";
    let dialog = [
        "Send the bulletin?",
        "every session you trust that is reachable",
        "y = yes",
    ];
    let assert_turn_runs = |pty: &mut Pty, what: &str| {
        let at = repaint_until(pty, 40, 101, |f| f.contains("Esc to interrupt"));
        assert!(
            since(pty, at).contains("Esc to interrupt"),
            "the turn was no longer running when {what} showed:\n{}",
            pty.transcript()
        );
    };

    for (answer, outcome, what) in [
        (b"n", "Nothing was sent.", "the declined bulletin"),
        (
            b"y",
            "No trusted session is reachable right now",
            "the confirmed bulletin",
        ),
    ] {
        let typed_at = pty.raw().len();
        pty.send(format!("{command}\r").as_bytes()).unwrap();
        wait_for_the_modal(&mut pty, typed_at, command, &dialog);
        pty.read_for(HOTKEY_GAP);
        pty.send(answer).unwrap();
        wait_for_mesh_text(&mut pty, outcome, typed_at, what);
        assert_turn_runs(&mut pty, what);
        pty.read_until_quiet(SETTLE_QUIET, Duration::from_secs(1));
    }

    let end_at = pty.raw().len();
    fs::write(&release, b"").unwrap();
    wait_for_squeezed_after(&mut pty, "reply one mt6", end_at, "the end of the turn");

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert_eq!(fake.served(), 1);
}

/// The join the full-screen UI makes at start-up does what a REPL join does
/// with `mesh.envoy_memory.prune_unused_after_days`: another instance's store
/// unused past N days is deleted, while the running session's own store stays.
#[test]
fn a_tui_autostart_sweeps_other_stale_envoy_stores_and_keeps_its_own() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-prune");
    let _guard = TempDirGuard(dir.clone());
    let config = format!(
        "{}  envoy_memory:\n    prune_unused_after_days: 7\n",
        mesh_config(&dir, relay.port)
    );
    write_config(&dir, &config);
    let own = uuid::Uuid::new_v4().simple().to_string();
    fs::write(
        dir.join("sessions").join("probe.yaml"),
        format!("model: dryrun:dry-model\nmesh_instance_id: {own}\nmessages: []\n"),
    )
    .unwrap();
    let stores = dir.join("cache").join("mesh").join("envoy-sessions");
    let seed = |id: &str, days: u64| {
        use std::os::unix::fs::PermissionsExt;
        let store = stores.join(id);
        fs::create_dir_all(&store).unwrap();
        for d in [
            dir.join("cache").join("mesh"),
            stores.clone(),
            store.clone(),
        ] {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let at = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        let stamp = chrono::DateTime::<chrono::Utc>::from(at).format("%Y-%m-%dT%H:%M:%SZ");
        let index = store.join("index.json");
        fs::write(
            &index,
            format!(r#"{{"version":1,"entries":[],"store_last_used":"{stamp}"}}"#),
        )
        .unwrap();
        fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
        store
    };
    let stale = seed(&uuid::Uuid::new_v4().simple().to_string(), 30);
    let recent = seed(&uuid::Uuid::new_v4().simple().to_string(), 1);
    let own_stale = seed(&own, 30);

    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);
    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    let deadline = Instant::now() + Duration::from_secs(30);
    while stale.exists() {
        assert!(
            Instant::now() < deadline,
            "the other instance's stale store was not swept after a TUI join:\n{}",
            pty.transcript()
        );
        pty.read_until(pty.raw().len(), POLL_READ, |_| !stale.exists());
    }

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    assert!(
        recent.join("index.json").exists(),
        "a store used yesterday was deleted"
    );
    assert!(
        own_stale.exists(),
        "the running session's own store was deleted"
    );
}

/// A rejoin typed into the UI runs the start hook again through the hook
/// bridge, and a typed `.exit` while on stops that second node exactly once,
/// with nothing mesh-related printed under the screen.
#[test]
fn a_typed_rejoin_fires_the_start_hook_again_and_exit_stops_it_once() {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-rejoin");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    pty.send(b".mesh off --yes\r").unwrap();
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));
    let typed_at = pty.raw().len();
    pty.send(b".mesh on --yes\r").unwrap();
    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, typed_at, "the rejoined line");
    wait_for_markers(&mut pty, &dir, "MESH_STARTED", 2);
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    pty.send(b".exit\r").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    let after = printed_after_the_leave(&pty);
    assert!(
        !after.to_lowercase().contains("mesh"),
        "nothing mesh-related is printed under the screen: {after:?}"
    );
    wait_for_markers(&mut pty, &dir, "MESH_STOPPED", 2);
    // Fixed: room for a third stop hook that must not come.
    pty.read_for(Duration::from_millis(500));
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 2);
    assert_eq!(marker_count(&dir, "MESH_STOPPED"), 2, "one stop per node");
}

/// A signal from outside is an orderly quit of the full-screen UI, so with the
/// node up it stops the node on the way out exactly as Ctrl+D does: exit 0,
/// the tty cooked, one `mesh.stopped`, nothing mesh-related under the screen.
fn a_signal_with_the_node_up_stops_it_once(scenario: &str, signal: libc::c_int) {
    let relay = SilentRelay::start();
    let dir = fresh_config_dir(scenario);
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(&dir, relay.port));
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    relay.wait_for_a_connection(&mut pty);
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    let pid = child_pid(&pty.transcript());
    // SAFETY: kill takes a pid and a signal number and touches no memory.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();

    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    let after = printed_after_the_leave(&pty);
    assert!(
        !after.to_lowercase().contains("mesh"),
        "nothing mesh-related is printed under the screen: {after:?}"
    );
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
    // Fixed: room for a second stop hook that must not come.
    pty.read_for(Duration::from_millis(500));
    assert_eq!(marker_count(&dir, "MESH_STARTED"), 1);
    assert_eq!(
        marker_count(&dir, "MESH_STOPPED"),
        1,
        "one stop on the way out"
    );
}

#[test]
fn sigterm_with_the_node_up_stops_it_once_and_exits_clean() {
    a_signal_with_the_node_up_stops_it_once("mesh-tui-sigterm", libc::SIGTERM);
}

#[test]
fn sighup_with_the_node_up_stops_it_once_and_exits_clean() {
    a_signal_with_the_node_up_stops_it_once("mesh-tui-sighup", libc::SIGHUP);
}

/// Text a typed `.mesh envoy brief` shows at or after raw offset `from`, once
/// the `sections:` line and what follows it have been painted.
fn bare_brief(pty: &mut Pty, from: usize) -> String {
    pty.send(b".mesh envoy brief\r").unwrap();
    wait_for_mesh_text(pty, "sections: card", from, "the bare brief");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(800));
    squeezed(&strip_ansi(&String::from_utf8_lossy(&pty.raw()[from..])))
}

/// Under `mesh.brief: auto` the full-screen UI keeps the session digest the
/// way the line-editor REPL does: before any turn the brief reads
/// `digest (none yet)`; once two chat turns have put four new messages in
/// the session, the turn boundary asks the session's model for a digest, and
/// the brief then carries it, `digest (as of <time>)` with the model's text.
#[test]
fn the_tui_refreshes_the_session_digest_at_a_turn_boundary_under_brief_auto() {
    const DIGEST_TEXT: &str = "DIGESTqz7 the user greeted twice";
    let fake = FakeLlm::start(vec![
        Reply::Text("first answer".into()),
        Reply::Text("second answer".into()),
        Reply::Text(DIGEST_TEXT.into()),
        Reply::Text(DIGEST_TEXT.into()),
    ]);
    let relay = SilentRelay::start();
    let dir = fresh_config_dir("mesh-tui-digest");
    let _guard = TempDirGuard(dir.clone());
    let mesh = mesh_config(&dir, relay.port)
        .replacen("save_session: false\n", "", 1)
        .replace("  announce: false\n", "  announce: false\n  brief: auto\n");
    write_fake_llm_config_with(&dir, &fake, &mesh);
    let mut pty = spawn_mesh_tui(&dir, &["--session", "probe"]);

    wait_for_mesh_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    wait_for_marker(&mut pty, &dir, "MESH_STARTED");
    pty.read_until_quiet(SETTLE_QUIET, Duration::from_millis(500));

    let at = pty.raw().len();
    let before = bare_brief(&mut pty, at);
    assert!(
        before.contains(&squeezed("digest (none yet)")),
        "before any turn the digest is not there yet: {before}"
    );

    submit_and_settle(&mut pty, "hello digest one", "the first turn");
    wait_until_no_turn_runs(&mut pty, "the first turn");
    submit_and_settle(&mut pty, "hello digest two", "the second turn");
    wait_until_no_turn_runs(&mut pty, "the second turn");

    let deadline = Instant::now() + Duration::from_secs(30);
    while fake.served() < 3 {
        assert!(
            Instant::now() < deadline,
            "no digest was asked of the model after four new messages \
             (requests served: {}):\n{}",
            fake.served(),
            pty.transcript()
        );
        pty.read_for(POLL_READ);
    }
    // Fixed: the digest is stored without painting anything to wait on.
    pty.read_for(Duration::from_secs(1));

    let at = pty.raw().len();
    let after = bare_brief(&mut pty, at);
    assert!(
        after.contains(&squeezed("digest (as of")),
        "after the boundary the brief lists the digest with its age: {after}"
    );
    assert!(
        after.contains("DIGESTqz7"),
        "the brief carries the digest the model wrote: {after}"
    );

    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
    let printed = printed_after_the_leave(&pty);
    assert!(
        !printed.to_lowercase().contains("mesh") && !printed.contains("DIGESTqz7"),
        "nothing mesh-related is printed under the screen: {printed:?}"
    );
    wait_for_marker(&mut pty, &dir, "MESH_STOPPED");
}
