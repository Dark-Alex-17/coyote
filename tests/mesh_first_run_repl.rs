//! Black-box coverage of the mesh question at the end of the first-run config wizard,
//! through the real `coyote` binary in a pty:
//!
//! - Once config.yaml is written, the wizard prints "The mesh lets your sessions talk to
//!   your other sessions and to people you trust." and asks "Set up the mesh now?",
//!   which defaults to Yes.
//! - No prints "You can set up the mesh any time with `.mesh setup`." and leaves the
//!   `mesh:` block as the template wrote it, with no config.yaml.bak.
//! - Yes walks the `.mesh setup` questions and writes the `mesh:` block, keeping the
//!   wizard's file as config.yaml.bak.
//! - Esc counts as No; Ctrl+C aborts and keeps the written config; a cancel inside the
//!   setup prints "Nothing was changed."; a failed write prints "The mesh setup did not
//!   finish: {error}" and the pointer, and the run still ends successfully.
//! - A plain `--repl` or `--tui` first run asks before the UI starts; a sandbox first
//!   run and a non-terminal first run never ask.
//!
//! Most runs are `coyote --add-client` with no config file, which runs the same wizard as
//! a plain first run and exits when it is done, so no REPL starts and nothing dials a
//! model. The `--repl` and `--tui` runs are killed once startup goes on past the wizard,
//! with the background model catalog refresh turned off. The wizard is answered with the
//! local vault, OpenAI with OAuth (no key to type) and the default model and prefix.
//!
//! No live mesh service is needed: the mesh service a Yes run picks is a local port,
//! held by a silent loopback listener or closed, and a local port gets no install offer. Stub
//! `bash`, `systemctl`, `launchctl` and `powershell` come first on PATH all the same, and
//! each run checks that none of them ran. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use expectrl::{Eof, Expect};

use support::bin::coyote_command;
use support::pty::{Probe, Target, spawn_repl, wait_for_text};

const MENU_READY: &str = r"type to filter";
const TEXT_READY: &str = r"Now:";
const CONFIRM_READY: &str = r"y/N";

const Q_CREATE: &str = r"create a new one\?";
const Q_SECRETS: &str = r"secrets provider";
const Q_PASSWORD_FILE: &str = r"create one now\?";
const Q_PASSWORD_PATH: &str = r"path to the password file to create";
const Q_PASSWORD: &str = r"encrypt all vault secrets";
const Q_PROVIDER: &str = r"API Provider \(required\):";
const Q_AUTH: &str = r"Authentication method:";
const Q_MODEL: &str = r"Default Model \(required\):";
const Q_PREFIX: &str = r"Command prefix:";
const Q_MESH: &str = r"Set up the mesh now\?";
const MESH_READY: &str = r"Y/n";

const Q_DISPLAY: &str = r"What name should other sessions see for this installation\?";
const Q_PERSON: &str = r"Your own name, shown with it \(optional\):";
const Q_SERVICE: &str = r"Which mesh service on this machine should Coyote use\?";
const Q_PORT: &str = r"The local TCP port the mesh service listens on:";
const Q_JOIN: &str = r"Join the mesh whenever Coyote starts\?";
const Q_BRIEF: &str = r"What should your envoy tell trusted people who ask about this session\?";
const Q_MAILBOX: &str = r"Add a mailbox server, where messages wait while you are away\?";
const Q_WIDER: &str = r"Reach sessions beyond this network\?";
const Q_CONFIRM: &str = r"Write these settings to config\.yaml\?";
const WROTE: &str = r"Wrote the mesh settings to config\.yaml";

const HELP_LINE: &str =
    "The mesh lets your sessions talk to your other sessions and to people you trust.";
const POINTER: &str = r"You can set up the mesh any time with `\.mesh setup`\.";

/// A loopback port this test owns, accepting and reading whatever arrives.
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

/// A dir holding the stub tools, and the dir they log into.
struct Stubs {
    bin: PathBuf,
    log: PathBuf,
}

impl Stubs {
    fn calls(&self) -> String {
        fs::read_to_string(self.log.join("calls")).unwrap_or_default()
    }
}

fn stub_tools(install: &Probe) -> Stubs {
    use std::os::unix::fs::PermissionsExt;
    let bin = install.temp_root.join("stub-bin");
    let log = install.temp_root.join("stub-log");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&log).unwrap();
    let body = "#!/bin/sh\necho \"$(basename \"$0\") $*\" >> \"$STUB_LOG/calls\"\nexit 1\n";
    for name in [
        "bash",
        "systemctl",
        "launchctl",
        "powershell",
        "powershell.exe",
    ] {
        let path = bin.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Stubs { bin, log }
}

fn config_path(install: &Probe) -> PathBuf {
    install.config_dir.join("config.yaml")
}

fn backup_path(install: &Probe) -> PathBuf {
    install.config_dir.join("config.yaml.bak")
}

fn read_config(install: &Probe) -> String {
    fs::read_to_string(config_path(install)).unwrap()
}

/// `coyote --add-client` on `install`, which holds no config file yet.
fn first_run(install: &Probe, stubs: &Stubs) -> Target {
    assert!(!config_path(install).exists());
    spawn_repl(first_run_with(install, stubs, &["--add-client"]))
}

/// Waits for the question `question` and for its input to be ready (`ready`), and
/// returns the text shown up to the ready marker.
fn ask(session: &mut Target, question: &str, ready: &str) -> String {
    let head = wait_for_text(session, question);
    let body = wait_for_text(session, ready);
    format!("{head}{body}")
}

/// Waits for `question` and lets the widget finish painting.
fn wait_settled(session: &mut Target, question: &str) -> String {
    let shown = wait_for_text(session, question);
    thread::sleep(Duration::from_millis(300));
    shown
}

fn keys(session: &mut Target, text: &str) {
    session.send(text).unwrap();
    thread::sleep(Duration::from_millis(200));
}

fn enter(session: &mut Target) {
    keys(session, "\r");
}

/// Picks the menu option holding `filter` by typing it into the menu's filter.
fn pick(session: &mut Target, filter: &str) {
    keys(session, filter);
    enter(session);
}

/// Answers the wizard up to the mesh question and returns what was shown from the
/// question before it through the mesh question's ready marker.
fn answer_the_wizard(session: &mut Target, install: &Probe) -> String {
    wait_settled(session, Q_CREATE);
    enter(session);
    wait_settled(session, Q_SECRETS);
    enter(session);
    wait_settled(session, Q_PASSWORD_FILE);
    enter(session);
    wait_settled(session, Q_PASSWORD_PATH);
    let password_file = install.temp_root.join("first-run-pass");
    keys(session, &password_file.display().to_string());
    enter(session);
    wait_settled(session, Q_PASSWORD);
    keys(session, "twelve-chars-long");
    enter(session);
    wait_settled(session, Q_PROVIDER);
    enter(session);
    wait_settled(session, Q_AUTH);
    pick(session, "OAuth");
    wait_settled(session, Q_MODEL);
    enter(session);
    wait_settled(session, Q_PREFIX);
    enter(session);
    ask(session, Q_MESH, MESH_READY)
}

/// The `mesh:` block of `config` (the line and its indented lines).
fn mesh_block(config: &str) -> String {
    let mut out = Vec::new();
    let mut inside = false;
    for line in config.lines() {
        if line.starts_with("mesh:") {
            inside = true;
        } else if inside && !line.starts_with(' ') && !line.trim().is_empty() {
            inside = false;
        }
        if inside {
            out.push(line);
        }
    }
    out.join("\n")
}

fn wait_for_exit(session: &mut Target) -> String {
    let rest = session.expect(Eof).expect("coyote exits after the wizard");
    let _ = session.get_process().wait();
    String::from_utf8_lossy(rest.before()).into_owned()
}

/// Kills the coyote in `session` and reaps it. The pty is read to its end before the
/// wait: on macOS a dying process closes its terminal only once the output it left
/// unread has drained, so a wait with that output still queued never returns.
fn kill_and_reap(session: &mut Target) {
    let pid = session.get_process().pid().as_raw();
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    session.set_expect_timeout(Some(Duration::from_secs(30)));
    let _ = session.expect(Eof);
    let _ = session.get_process().wait();
}

/// No at the mesh question prints the pointer to `.mesh setup` and leaves the template's
/// `mesh:` block alone.
#[test]
fn no_at_the_mesh_question_prints_the_pointer_and_writes_no_mesh_block() {
    let install = Probe::fresh("coyote-mesh-first-run", "no");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    let asked = answer_the_wizard(&mut session, &install);
    assert!(
        asked.contains(HELP_LINE),
        "the mesh question came without its help line:\n{asked}"
    );
    let written = read_config(&install);
    keys(&mut session, "n");
    enter(&mut session);
    wait_for_text(&mut session, POINTER);
    let tail = wait_for_exit(&mut session);

    assert!(
        !tail.contains("What name should other sessions see"),
        "No at the mesh question still asked the setup questions:\n{tail}"
    );
    assert_eq!(
        read_config(&install),
        written,
        "No at the mesh question changed config.yaml"
    );
    let block = mesh_block(&written);
    assert!(
        block.contains("display_name: null"),
        "the template's mesh block is not there:\n{block}"
    );
    assert!(
        !backup_path(&install).exists(),
        "No at the mesh question left config.yaml.bak"
    );
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

const ESC: &str = "\x1b";
const CTRL_C: &str = "\x03";
const NOTHING_CHANGED: &str = r"Nothing was changed\.";
const DID_NOT_FINISH: &str = r"The mesh setup did not finish: ";

/// The first run's command on `install` with `args`, PATH led by the stubs. The
/// template the wizard writes refreshes the model catalog over the network when a REPL
/// starts, so the refresh is turned off for the runs that go on into one.
fn first_run_with(install: &Probe, stubs: &Stubs, args: &[&str]) -> std::process::Command {
    let path = format!(
        "{}:{}",
        stubs.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = coyote_command(&install.dirs());
    cmd.env("XDG_CACHE_HOME", &install.temp_root)
        .env("TERM", "xterm-256color")
        .env("PATH", path)
        .env("STUB_LOG", &stubs.log)
        .env("COYOTE_SYNC_MODELS_AUTO", "false")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&install.home_dir)
        .args(args);
    cmd
}

/// Walks the setup questions after Yes, picking a local TCP port `port`, up to the
/// write confirm.
fn walk_setup_to_the_confirm(session: &mut Target, port: u16) -> String {
    ask(session, Q_DISPLAY, TEXT_READY);
    keys(session, "Alpha");
    enter(session);
    ask(session, Q_PERSON, TEXT_READY);
    enter(session);
    ask(session, Q_SERVICE, MENU_READY);
    pick(session, "local TCP port");
    ask(session, Q_PORT, TEXT_READY);
    keys(session, &port.to_string());
    enter(session);
    ask(session, Q_JOIN, MENU_READY);
    pick(session, "No");
    ask(session, Q_BRIEF, MENU_READY);
    pick(session, "manual");
    ask(session, Q_MAILBOX, MENU_READY);
    pick(session, "Keep the list");
    ask(session, Q_WIDER, MENU_READY);
    pick(session, "only this network");
    ask(session, Q_CONFIRM, CONFIRM_READY)
}

/// Esc at the mesh question counts as No: the pointer, no setup questions, the
/// wizard's file untouched.
#[test]
fn esc_at_the_mesh_question_prints_the_pointer() {
    let install = Probe::fresh("coyote-mesh-first-run", "esc");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    let written = read_config(&install);
    keys(&mut session, ESC);
    wait_for_text(&mut session, POINTER);
    let tail = wait_for_exit(&mut session);
    assert!(
        !tail.contains("What name should other sessions see"),
        "Esc at the mesh question still asked the setup questions:\n{tail}"
    );
    assert_eq!(read_config(&install), written, "Esc changed config.yaml");
    assert!(!backup_path(&install).exists(), "Esc left config.yaml.bak");
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

/// Ctrl+C at the mesh question aborts the run without the pointer, and the config the
/// wizard wrote stays on disk.
#[test]
fn ctrl_c_at_the_mesh_question_aborts_and_the_written_config_stays() {
    let install = Probe::fresh("coyote-mesh-first-run", "ctrl-c");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    let written = read_config(&install);
    keys(&mut session, CTRL_C);
    let tail = wait_for_exit(&mut session);
    let tail = support::pty::strip_escapes(tail.as_bytes());
    assert!(
        !tail.contains("You can set up the mesh any time"),
        "Ctrl+C at the mesh question printed the No pointer:\n{tail}"
    );
    assert!(
        !tail.contains("What name should other sessions see"),
        "Ctrl+C at the mesh question went on into the setup:\n{tail}"
    );
    assert_eq!(
        read_config(&install),
        written,
        "Ctrl+C lost the written config"
    );
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

/// A cancel inside the setup behaves as `.mesh setup` does: "Nothing was changed.",
/// and the first run still ends cleanly with the wizard's file in place.
#[test]
fn esc_inside_the_setup_changes_nothing_and_the_first_run_ends() {
    let install = Probe::fresh("coyote-mesh-first-run", "esc-inside");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    let written = read_config(&install);
    enter(&mut session);
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, ESC);
    wait_for_text(&mut session, NOTHING_CHANGED);
    wait_for_exit(&mut session);
    let status = session.get_process().status().ok();
    assert_eq!(
        read_config(&install),
        written,
        "Esc inside the setup wrote config.yaml"
    );
    assert!(
        !backup_path(&install).exists(),
        "Esc inside the setup left a backup"
    );
    assert_eq!(stubs.calls(), "", "a service tool ran: {status:?}");
}

/// A setup that fails at the write prints "The mesh setup did not finish: {error}" and
/// the pointer, and the first run still ends successfully with its config kept.
#[test]
fn a_failed_setup_write_prints_did_not_finish_and_the_pointer_and_the_run_continues() {
    use std::os::unix::fs::PermissionsExt;
    let port = silent_relay();
    let install = Probe::fresh("coyote-mesh-first-run", "fail");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    let written = read_config(&install);
    enter(&mut session);
    walk_setup_to_the_confirm(&mut session, port);
    fs::set_permissions(&install.config_dir, fs::Permissions::from_mode(0o555)).unwrap();
    keys(&mut session, "y");
    enter(&mut session);
    let failed = wait_for_text(&mut session, DID_NOT_FINISH);
    let after = wait_for_text(&mut session, POINTER);
    let tail = session.expect(Eof).expect("coyote exits after the wizard");
    let tail = String::from_utf8_lossy(tail.before()).into_owned();
    let status = session.get_process().wait();
    fs::set_permissions(&install.config_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        !failed.contains("Wrote the mesh settings"),
        "a refused write was reported as written:\n{failed}"
    );
    let error_text = after
        .split("You can set up the mesh any time")
        .next()
        .unwrap_or_default();
    assert!(
        error_text
            .lines()
            .next()
            .is_some_and(|line| !line.trim().is_empty()),
        "the did-not-finish line carries no error text:\n{failed}{after}"
    );
    assert_eq!(
        read_config(&install),
        written,
        "the failed setup changed config.yaml"
    );
    assert!(
        !tail.to_lowercase().contains("error:"),
        "the first run ended with an error after the mesh setup failed:\n{tail}"
    );
    assert!(
        matches!(
            status,
            Ok(expectrl::process::unix::WaitStatus::Exited(_, 0))
        ),
        "the first run did not end successfully after the mesh setup failed: {status:?}"
    );
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

/// Yes with a mesh service that does not answer: the block is written and nothing is
/// installed, no service tool runs.
#[test]
fn yes_with_no_mesh_service_answering_installs_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let install = Probe::fresh("coyote-mesh-first-run", "closed");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    enter(&mut session);
    walk_setup_to_the_confirm(&mut session, port);
    keys(&mut session, "y");
    enter(&mut session);
    wait_for_text(&mut session, WROTE);
    let tail = wait_for_exit(&mut session);
    assert!(
        !tail.contains("Install the mesh service now?"),
        "a local-port mesh service got the install offer:\n{tail}"
    );
    assert!(mesh_block(&read_config(&install)).contains(&format!("port: {port}")));
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

/// A plain first run (no --add-client), in the REPL and in the TUI, asks the mesh
/// question before the UI starts; No prints the pointer and startup goes on.
#[test]
fn a_plain_first_run_asks_the_mesh_question_before_the_repl_and_the_tui() {
    for ui in ["--repl", "--tui"] {
        let install = Probe::fresh("coyote-mesh-first-run", &format!("plain{ui}"));
        let stubs = stub_tools(&install);
        let mut session = spawn_repl(first_run_with(&install, &stubs, &[ui]));
        let asked = answer_the_wizard(&mut session, &install);
        assert!(asked.contains(HELP_LINE), "{ui}: no help line:\n{asked}");
        keys(&mut session, "n");
        enter(&mut session);
        wait_for_text(&mut session, POINTER);
        thread::sleep(Duration::from_secs(3));
        let state = session.get_process().status();
        kill_and_reap(&mut session);
        assert!(
            matches!(state, Ok(expectrl::process::unix::WaitStatus::StillAlive)),
            "{ui}: startup did not go on after the pointer: {state:?}"
        );
        assert_eq!(stubs.calls(), "", "{ui}: a service tool ran");
    }
}

/// Inside a sandbox the first-run wizard is unchanged: no mesh question, no line. A
/// sandbox refuses --add-client, so this is a plain `--repl` first run.
#[test]
fn the_sandbox_first_run_asks_no_mesh_question() {
    let install = Probe::fresh("coyote-mesh-first-run", "sandbox");
    let stubs = stub_tools(&install);
    let mut cmd = first_run_with(&install, &stubs, &["--repl"]);
    cmd.env("IS_SANDBOX", "1");
    let mut session = spawn_repl(cmd);
    wait_settled(&mut session, Q_CREATE);
    enter(&mut session);
    wait_settled(&mut session, Q_PROVIDER);
    enter(&mut session);
    wait_settled(&mut session, r"Use OAuth authentication instead\?");
    keys(&mut session, "y");
    enter(&mut session);
    wait_settled(&mut session, Q_MODEL);
    enter(&mut session);
    wait_settled(&mut session, Q_PREFIX);
    enter(&mut session);
    let mut seen = Vec::new();
    session.set_expect_timeout(Some(Duration::from_millis(1500)));
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        match session.expect(expectrl::Regex(r"(?s).+")) {
            Ok(read) => {
                support::pty::answer_cursor_queries(&mut session, read.as_bytes());
                seen.extend_from_slice(read.as_bytes());
            }
            Err(_) => break,
        }
    }
    let tail = support::pty::utf8_text(&seen);
    kill_and_reap(&mut session);
    assert!(
        config_path(&install).exists(),
        "the sandbox wizard wrote no config"
    );
    for unwanted in [
        "Set up the mesh now",
        HELP_LINE,
        "You can set up the mesh any time",
    ] {
        assert!(
            !tail.contains(unwanted),
            "the sandbox first run printed {unwanted:?}:\n{tail}"
        );
    }
    assert_eq!(stubs.calls(), "", "a service tool ran");
}

/// Without a terminal the first run refuses before writing anything: no config, no mesh
/// question, no pointer.
#[test]
fn a_non_terminal_first_run_refuses_before_writing() {
    use std::process::Stdio;
    for args in [&["--add-client"][..], &["hello"][..]] {
        let install = Probe::fresh("coyote-mesh-first-run", "notty");
        let stubs = stub_tools(&install);
        let out = first_run_with(&install, &stubs, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "{args:?}: a non-terminal first run succeeded:\n{text}"
        );
        assert!(
            !config_path(&install).exists(),
            "{args:?}: a non-terminal first run wrote config.yaml"
        );
        for unwanted in [
            "Set up the mesh now",
            HELP_LINE,
            "You can set up the mesh any time",
        ] {
            assert!(
                !text.contains(unwanted),
                "{args:?}: printed {unwanted:?}:\n{text}"
            );
        }
        assert_eq!(stubs.calls(), "", "{args:?}: a service tool ran");
    }
}

/// Yes (the default) at the mesh question walks the `.mesh setup` questions and writes
/// the `mesh:` block, keeping the wizard's file as config.yaml.bak.
#[test]
fn yes_at_the_mesh_question_walks_mesh_setup_and_writes_the_mesh_block() {
    let port = silent_relay();
    let install = Probe::fresh("coyote-mesh-first-run", "yes");
    let stubs = stub_tools(&install);
    let mut session = first_run(&install, &stubs);

    answer_the_wizard(&mut session, &install);
    let wizard_file = read_config(&install);
    enter(&mut session);
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Alpha");
    enter(&mut session);
    ask(&mut session, Q_PERSON, TEXT_READY);
    enter(&mut session);
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "local TCP port");
    ask(&mut session, Q_PORT, TEXT_READY);
    keys(&mut session, &port.to_string());
    enter(&mut session);
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "No");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    ask(&mut session, Q_WIDER, MENU_READY);
    pick(&mut session, "only this network");
    let table = ask(&mut session, Q_CONFIRM, CONFIRM_READY);
    assert!(
        table.contains("Alpha"),
        "the confirm table lacks Alpha:\n{table}"
    );
    keys(&mut session, "y");
    enter(&mut session);
    wait_for_text(&mut session, WROTE);
    let tail = wait_for_exit(&mut session);

    assert!(
        !tail.contains("Install the mesh service now?"),
        "a running mesh service still got the install offer:\n{tail}"
    );
    let written = read_config(&install);
    let block = mesh_block(&written);
    for want in [
        "display_name: Alpha".to_string(),
        format!("port: {port}"),
        "brief: manual".to_string(),
    ] {
        assert!(
            block.contains(&want),
            "the mesh block lacks {want:?}:\n{block}"
        );
    }
    assert_eq!(
        fs::read_to_string(backup_path(&install)).unwrap(),
        wizard_file,
        "config.yaml.bak is not the file the wizard wrote"
    );
    assert_eq!(stubs.calls(), "", "a service tool ran");
}
