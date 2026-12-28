//! Black-box coverage of the mesh screen through the full-screen UI: a
//! question another session left for this one, filed in this node's inbound
//! store, is listed on the screen Alt+M opens, marked new.
//!
//! Like `mesh_autostart_tui.rs` it stands in for rnsd with a loopback
//! listener this test owns, accepted and held silent, so nothing leaves the
//! machine. The binary runs through the shared pty harness, so the file is
//! unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use common::fake_llm::{Chunk, FakeLlm, Reply};
use common::pty::{Pty, strip_ansi};
use common::tui_harness::*;

/// A cold debug build opens a vault, resolves a model and starts a Reticulum
/// transport before its first frame.
const MESH_DEADLINE: Duration = Duration::from_secs(60);

const MESH_ON_SUMMARY: &str = "Joined the mesh as ";

/// What the envoy asks the user on the other session's behalf; the Inbox
/// row is titled with it.
const QUESTION: &str = "May they ship the release?";

/// The question's row as a full repaint draws it, whitespace squeezed out:
/// the new mark, the question mark, the question.
const NEW_QUESTION_ROW: &str = "●?May they ship the release?"; // debris-exempt: the glyph is drawn

/// A loopback TCP listener that accepts every connection and holds it open.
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

fn mesh_config(relay_port: u16) -> String {
    format!(
        "save_session: false\n\
         mesh:\n\
         \x20 enabled: true\n\
         \x20 announce: false\n\
         \x20 rnsd: {{port: {relay_port}}}\n"
    )
}

fn spawn_mesh_tui(dir: &Path) -> Pty {
    let tmp = dir.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let rnsd = dir.join("rnsd-config");
    spawn_with_args(
        dir,
        &[
            ("COYOTE_TEST_RNSD_CONFIG_DIR", rnsd.to_str().unwrap()),
            ("TMPDIR", tmp.to_str().unwrap()),
        ],
        &["--session", "probe"],
    )
}

/// Waits, as long as a join may take, until the squeezed text written at or
/// after raw offset `from` contains `needle`.
fn wait_for_text(pty: &mut Pty, needle: &str, from: usize, what: &str) {
    let needle = squeezed(needle);
    assert!(
        pty.read_until(from, MESH_DEADLINE, |raw| {
            squeezed(&strip_ansi(&String::from_utf8_lossy(raw))).contains(&needle)
        }),
        "{what} never appeared:\n{}",
        pty.transcript()
    );
}

/// The running node's inbound store: `<cache>/mesh/inbound-<instance>.jsonl`,
/// the instance named by the one lock file the node holds there.
fn inbound_store(dir: &Path) -> PathBuf {
    let mesh = dir.join("cache").join("mesh");
    let instances: Vec<String> = fs::read_dir(&mesh)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            let stem = path.file_stem()?.to_str()?.to_string();
            let lock = path.extension().is_some_and(|ext| ext == "lock");
            (lock && stem.len() == 32 && stem.chars().all(|c| c.is_ascii_hexdigit()))
                .then_some(stem)
        })
        .collect();
    assert_eq!(instances.len(), 1, "one instance lock under {mesh:?}");
    mesh.join(format!("inbound-{}.jsonl", instances[0]))
}

/// A question from another session, as the node files one it was asked.
fn file_a_question(store: &Path) {
    let record = serde_json::json!({
        "version": 2,
        "id": "0f1e2d3c4b5a69780f1e2d3c4b5a6978",
        "peer_destination": "3c4d5e6f".repeat(4),
        "peer_identity": "7d8e9fa0".repeat(4),
        "thread": "0f1e2d3c4b5a69780f1e2d3c4b5a6978",
        "question": "Is the release note final?",
        "envoy_question": QUESTION,
        "received_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "kind": "question",
        "paths": [],
        "reason": "",
    });
    fs::write(store, format!("{record}\n")).unwrap();
}

#[test]
fn a_question_from_another_session_is_listed_new_on_the_mesh_screen() {
    let port = silent_relay();
    let dir = fresh_config_dir("mesh-screen-question");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(port));
    let mut pty = spawn_mesh_tui(&dir);
    wait_for_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");

    file_a_question(&inbound_store(&dir));
    let opened = pty.raw().len();
    pty.send(b"\x1bm").unwrap();
    wait_for_text(
        &mut pty,
        QUESTION,
        opened,
        "the question on the mesh screen",
    );
    let frame = repainted_frame_showing(&mut pty, QUESTION, "the question left the screen");
    assert!(
        squeezed(&frame).contains(&squeezed(NEW_QUESTION_ROW)),
        "the question's row is not marked new:\n{frame}"
    );

    pty.send(b"\x1bm").unwrap();
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}

/// The footer the mesh screen draws while it is open (TUI.md, Opening a pop-up).
const MESH_OPEN_FOOTER: &str = "Alt+M = close mesh";

/// The dim tip a `.mesh` command with arguments ends with (TUI.md, Command hints).
const MESH_TIP: &str = "Tip: Alt+M opens the mesh screen.";

fn boot_joined(scenario: &str) -> (Pty, TempDirGuard) {
    let port = silent_relay();
    let dir = fresh_config_dir(scenario);
    let guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(port));
    let mut pty = spawn_mesh_tui(&dir);
    wait_for_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    (pty, guard)
}

fn quit(mut pty: Pty) {
    pty.send(b"\x04").unwrap();
    let transcript = pty.wait_for("tty-probe-done", MESH_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}

/// TUI.md, Command hints: "a bare `.mesh` opens the mesh screen itself", and
/// Alt+M then closes it again.
#[test]
fn a_bare_dot_mesh_typed_in_the_composer_opens_the_mesh_screen() {
    let (mut pty, _guard) = boot_joined("mesh-screen-bare-dot-mesh");
    let typed = pty.raw().len();
    pty.send(b".mesh\r").unwrap();
    wait_for_text(&mut pty, MESH_OPEN_FOOTER, typed, "the open mesh screen");

    let closed = pty.raw().len();
    pty.send(b"\x1bm").unwrap();
    wait_for_text(&mut pty, "Alt+M = mesh", closed, "the idle row after Alt+M");
    quit(pty);
}

/// TUI.md, Command hints: after a `.mesh` command with arguments the output
/// ends with `Tip: Alt+M opens the mesh screen.`, on every successful run,
/// the empty list included; the command does what it always did and the
/// screen stays closed. `.mesh invite list` is one of the newer verbs
/// (Mesh-Commands.md: "List your open invites", state "either"), so it also
/// shows the TUI running the merged verb set at once.
#[test]
fn mesh_commands_with_arguments_run_in_place_and_end_with_the_mesh_tip() {
    let (mut pty, _guard) = boot_joined("mesh-screen-command-tip");

    let status_at = pty.raw().len();
    pty.send(b".mesh status\r").unwrap();
    wait_for_text(
        &mut pty,
        "envoy memory:",
        status_at,
        "the `.mesh status` card",
    );
    wait_for_text(
        &mut pty,
        MESH_TIP,
        status_at,
        "the tip after `.mesh status`",
    );
    let frame = repainted_frame_showing(&mut pty, MESH_TIP, "the tip left the screen");
    assert!(
        !squeezed(&frame).contains(&squeezed(MESH_OPEN_FOOTER)),
        "`.mesh status` opened the mesh screen instead of running in place:\n{frame}"
    );

    let list_at = pty.raw().len();
    pty.send(b".mesh invite list\r").unwrap();
    wait_for_text(
        &mut pty,
        MESH_TIP,
        list_at,
        "the tip after `.mesh invite list`",
    );
    let out = squeezed(&since(&pty, list_at));
    for refusal in ["Unknown", "unknown", "Usage:", "Error"] {
        assert!(
            !out.contains(refusal),
            "`.mesh invite list` was refused in the TUI ({refusal}):\n{out}"
        );
    }
    quit(pty);
}

/// TUI.md, Command hints: the tip "shows on every successful run ... and not
/// when the command fails".
#[test]
fn a_failing_mesh_command_ends_without_the_mesh_tip() {
    let (mut pty, _guard) = boot_joined("mesh-screen-failed-no-tip");
    let at = pty.raw().len();
    pty.send(b".mesh people info 0123456789abcdef\r").unwrap();
    wait_for_text(
        &mut pty,
        "0123456789abcdef",
        at,
        "the echo of the failing command",
    );
    // Fixed: room for the failure line and any tip to be drawn.
    pty.read_for(Duration::from_millis(2500));
    let out = since(&pty, at);
    assert!(
        squeezed(&out).contains("notbeenseen") || squeezed(&out).contains("noonestarts"),
        "`.mesh people info` with an unknown prefix did not fail as Mesh-Commands.md says:\n{out}"
    );
    assert!(
        !squeezed(&out).contains(&squeezed(MESH_TIP)),
        "a failing `.mesh people info` still drew the mesh tip:\n{out}"
    );
    quit(pty);
}

/// TUI.md, During a turn: `.mesh invite` runs "At once" while a turn runs, so
/// `.mesh invite list` typed during a held stream shows its output (and the
/// mesh tip) before the turn ends.
#[test]
fn during_a_turn_mesh_invite_list_runs_at_once() {
    let port = silent_relay();
    let dir = fresh_config_dir("mesh-screen-invite-mid-turn");
    let _guard = TempDirGuard(dir.clone());
    let release = dir.join("release");
    let fake = FakeLlm::start(vec![Reply::Streamed(vec![
        Chunk::Text("part one inv7 ".to_string()),
        Chunk::WaitFor(release.clone()),
        Chunk::Text("reply one inv7".to_string()),
    ])]);
    let mesh = mesh_config(port).replacen("save_session: false\n", "", 1);
    write_fake_llm_config_with(&dir, &fake, &mesh);
    let mut pty = spawn_mesh_tui(&dir);
    wait_for_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");

    let turn_at = pty.raw().len();
    pty.send(b"first prompt inv7\r").unwrap();
    wait_for_squeezed_after(&mut pty, "part one inv7", turn_at, "the held stream");
    pty.read_for(Duration::from_millis(300));

    let list_at = pty.raw().len();
    pty.send(b".mesh invite list\r").unwrap();
    wait_for_text(
        &mut pty,
        MESH_TIP,
        list_at,
        "the tip after `.mesh invite list` mid-turn",
    );
    let shown = since(&pty, list_at);
    assert!(
        !squeezed(&shown).contains("reply one inv7") && !squeezed(&shown).contains("pending:1"),
        "`.mesh invite list` waited for the turn instead of running at once:\n{shown}"
    );

    fs::write(&release, b"").unwrap();
    wait_for_squeezed_after(&mut pty, "reply one inv7", list_at, "the end of the turn");
    quit(pty);
    assert_eq!(fake.served(), 1);
}
