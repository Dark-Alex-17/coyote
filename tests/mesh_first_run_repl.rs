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
//!
//! Each run is `coyote --add-client` with no config file, which runs the same wizard as a
//! plain first run and exits when it is done, so no REPL starts and nothing dials a
//! model. The wizard is answered with the local vault, OpenAI with OAuth (no key to
//! type) and the default model and prefix.
//!
//! No live mesh service is needed: the mesh service the Yes run picks is a local port
//! owned by a loopback listener this test holds silent, so no install is offered. Stub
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
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&install.home_dir)
        .arg("--add-client");
    spawn_repl(cmd)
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
