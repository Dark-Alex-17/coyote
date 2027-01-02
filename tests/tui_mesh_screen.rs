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

/// TUI.md, During a turn: `.mesh network` is "At once", while `.mesh setup`
/// is "Queued" because it "asks questions while it runs"; `Ctrl+C`
/// "interrupts the turn and drops every held line, with `Dropped <n> queued
/// line(s)`". Both verbs come from the mesh-ux side of the merge, so this
/// pins the TUI's turn classes for them.
#[test]
fn during_a_turn_mesh_network_runs_at_once_and_mesh_setup_is_held() {
    let port = silent_relay();
    let dir = fresh_config_dir("mesh-screen-network-setup-mid-turn");
    let _guard = TempDirGuard(dir.clone());
    let release = dir.join("release");
    let fake = FakeLlm::start(vec![Reply::Streamed(vec![
        Chunk::Text("part one net8 ".to_string()),
        Chunk::WaitFor(release.clone()),
        Chunk::Text("reply one net8".to_string()),
    ])]);
    let mesh = mesh_config(port).replacen("save_session: false\n", "", 1);
    write_fake_llm_config_with(&dir, &fake, &mesh);
    let mut pty = spawn_mesh_tui(&dir);
    wait_for_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");
    // `.mesh network list` reads the mesh service config (Mesh-Commands.md);
    // one Coyote added no entry to gives the empty-state line.
    fs::create_dir_all(dir.join("rnsd-config")).unwrap();
    fs::write(
        dir.join("rnsd-config").join("config"),
        format!(
            "[reticulum]\n  share_instance = Yes\n  shared_instance_type = tcp\n  \
             shared_instance_port = {port}\n\n[interfaces]\n"
        ),
    )
    .unwrap();

    let turn_at = pty.raw().len();
    pty.send(b"first prompt net8\r").unwrap();
    wait_for_squeezed_after(&mut pty, "part one net8", turn_at, "the held stream");
    pty.read_for(Duration::from_millis(300));

    let list_at = pty.raw().len();
    pty.send(b".mesh network list\r").unwrap();
    let tip = squeezed(MESH_TIP);
    let tipped = pty.read_until(list_at, MESH_DEADLINE, |raw| {
        squeezed(&strip_ansi(&String::from_utf8_lossy(raw))).contains(&tip)
    });
    assert!(
        tipped,
        "the tip after `.mesh network list` mid-turn never appeared; drawn since:\n{}",
        squeezed(&since(&pty, list_at))
    );
    let shown = squeezed(&since(&pty, list_at));
    assert!(
        // The line names a long temp path, so only its opening is matched.
        shown.contains(&squeezed("Coyote has not added a public entry")),
        "`.mesh network list` did not print its empty-state line:\n{shown}"
    );
    assert!(
        !shown.contains("replyonenet8") && !shown.contains("pending:"),
        "`.mesh network list` waited for the turn instead of running at once:\n{shown}"
    );
    for refusal in ["Unknown", "unknown", "Usage:"] {
        assert!(
            !shown.contains(refusal),
            "`.mesh network list` was refused in the TUI ({refusal}):\n{shown}"
        );
    }

    let setup_at = pty.raw().len();
    pty.send(b".mesh setup\r").unwrap();
    wait_for_squeezed_after(&mut pty, "pending:", setup_at, "the held `.mesh setup`");

    let cancel_at = pty.raw().len();
    pty.send(b"\x03").unwrap();
    wait_for_text(
        &mut pty,
        "Dropped 1 queued line",
        cancel_at,
        "the dropped `.mesh setup`",
    );
    fs::write(&release, b"").unwrap();
    quit(pty);
    assert_eq!(fake.served(), 1);
}

/// The application name hash every coyote session address is derived from.
const NAME_HASH: &str = "ea4f596696414cef9e38";

/// A peer seen a minute ago, planted in the cache's table of seen sessions
/// before the TUI starts; returns its (user ID, session address).
fn plant_a_peer(dir: &Path) -> (String, String) {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let user = uuid::Uuid::new_v4().simple().to_string();
    let bytes = |text: &str| -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    };
    let mut hasher = Sha256::new();
    hasher.update(bytes(NAME_HASH));
    hasher.update(bytes(&user));
    let session: String = hasher.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let at = chrono::Utc::now().timestamp() - 60;
    let row = format!(
        r#"{{"destination_hash":"{session}","identity_hash":"{user}","name_hash":"{NAME_HASH}","public_key":null,"display_name":null,"protocol_version":1,"compatibility":"compatible","first_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}},"last_seen":{{"secs_since_epoch":{at},"nanos_since_epoch":0}}}}"#
    );
    let cache = dir.join("cache");
    let mesh = cache.join("mesh");
    fs::create_dir_all(&mesh).unwrap();
    for d in [&cache, &mesh] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = mesh.join("peers.json");
    fs::write(&path, format!(r#"{{"version":2,"peers":[{row}]}}"#)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    (user, session)
}

/// Mesh-Commands.md, Picking from a list: "`.mesh people info` ... offer[s]
/// the ones [it] name[s]" when typed without whom, "when there is a terminal to
/// answer it and this session is on the mesh"; the commands "work in the TUI
/// and the REPL alike" (Mesh.md). In the TUI the pick is a Select in the
/// prompt modal (TUI.md, Prompt modal); picking runs the verb as if typed, so
/// the full user ID and address are shown and the run ends with the mesh tip.
#[test]
fn a_bare_mesh_people_info_picks_a_session_in_the_prompt_modal() {
    let port = silent_relay();
    let dir = fresh_config_dir("mesh-screen-who-picker");
    let _guard = TempDirGuard(dir.clone());
    write_config(&dir, &mesh_config(port));
    let (user, session) = plant_a_peer(&dir);
    let mut pty = spawn_mesh_tui(&dir);
    wait_for_text(&mut pty, MESH_ON_SUMMARY, 0, "the joined line");

    let at = pty.raw().len();
    pty.send(b".mesh people info\r").unwrap();
    wait_for_text(
        &mut pty,
        &session[..8],
        at,
        "the planted session in the picker",
    );
    let picker = squeezed(&since(&pty, at));
    assert!(
        !picker.contains("Usage:"),
        "a bare `.mesh people info` printed its usage instead of picking:\n{picker}"
    );
    // TUI.md, Prompt modal: Enter only works after a second without a key.
    pty.read_for(Duration::from_millis(1500));
    let picked = pty.raw().len();
    pty.send(b"\r").unwrap();
    wait_for_text(&mut pty, &user, picked, "the picked user's full ID");
    wait_for_text(&mut pty, MESH_TIP, picked, "the tip after the picked info");
    let shown = squeezed(&since(&pty, picked));
    assert!(
        shown.contains(&session),
        "info on the pick does not name the full session address:\n{shown}"
    );
    quit(pty);
}
