//! Black-box coverage of `.mesh setup`, through the real `coyote` binary in a pty:
//!
//! - The wizard asks, in order: the display name, the person name, the mesh service,
//!   whether to join at startup, the brief, the mailbox server, and whether to reach
//!   sessions beyond this network.
//! - "One with its own name" asks for "The name the mesh service runs under:".
//! - The confirm defaults to No. Yes writes the `mesh:` block of config.yaml, keeps
//!   every other key, and keeps the old file as config.yaml.bak.
//! - Esc at any question, or No at the confirm, prints "Nothing was changed." and
//!   leaves config.yaml byte for byte as it was, with no config.yaml.bak.
//! - Run again with the same answers, it prints "The mesh settings already match;
//!   config.yaml was not changed." and writes nothing.
//! - A free-text answer that is set is offered as Keep "<value>" / Type a new one /
//!   None; None takes the key out, Type a new one replaces it.
//! - `.mesh help` lists the verb; `--help` and a stray argument print the usage.
//! - The configured local port is offered as Keep "port <port>".
//! - With no mesh service running, the default one gets the offer to install it, which
//!   defaults to No; a named one gets the steps by hand and no offer. Yes is answered
//!   only with stub `bash`, `systemctl`, `launchctl` and `powershell` first on PATH, so
//!   the relay script never runs: the stub `bash` logs what it was handed and exits the
//!   way the test asks.
//!
//! Not covered here: with no terminal the wizard prints the usage only. No black-box
//! path reaches that: `--repl` refuses a non-terminal stdin and macros refuse literal
//! `.mesh` steps at load, so the unit test in `src/repl/mesh/setup.rs` is its only
//! coverage.
//!
//! No live mesh service is needed: the configured local port belongs to a loopback
//! listener this test owns, held silent. Every wait is bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

use expectrl::{Eof, Expect, Regex};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    EXPECT_TIMEOUT, Probe, Target, answer_cursor_queries, spawn_repl, strip_escapes, wait_for,
    wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*setup(\x1b\[[0-9;]*m)*\)";
const MENU_READY: &str = r"type to filter";
const TEXT_READY: &str = r"Now:";
const DOWN: &str = "\x1b[B";
const ESC: &str = "\x1b";

const Q_DISPLAY: &str = r"What name should other sessions see for this installation\?";
const Q_PERSON: &str = r"Your own name, shown with it \(optional\):";
const Q_SERVICE: &str = r"Which mesh service on this machine should Coyote use\?";
const Q_SERVICE_NAME: &str = r"The name the mesh service runs under:";
const Q_JOIN: &str = r"Join the mesh whenever Coyote starts\?";
const Q_BRIEF: &str = r"What should your envoy tell trusted people who ask about this session\?";
const Q_MAILBOX: &str = r"Add a mailbox server, where messages wait while you are away\?";
const Q_WIDER: &str = r"Reach sessions beyond this network\?";
const Q_CONFIRM: &str = r"Write these settings to config\.yaml\?";
const Q_INSTALL: &str = r"Install the mesh service now\?";
const CONFIRM_READY: &str = r"y/N";

const NOTHING_CHANGED: &str = r"Nothing was changed\.";
const ALREADY_MATCH: &str = r"The mesh settings already match; config\.yaml was not changed\.";
const SUMMARY: &str = "Answer a few questions and write the `mesh:` block of config.yaml";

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

fn fresh_install(label: &str) -> Probe {
    fresh_install_on_port(label, silent_relay())
}

/// A port nothing listens on: bound, read, and released.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn fresh_install_on_port(label: &str, port: u16) -> Probe {
    let install = Probe::fresh("coyote-mesh-setup", label);
    DryRunConfig::default()
        .vault_password_file(&install.vault_pass())
        .setting("function_calling_support: true")
        .append(&format!(
            "save_session: false\n\
             mesh:\n\
             \x20 enabled: false\n\
             \x20 announce: false\n\
             \x20 rnsd: {{port: {}}}\n",
            port
        ))
        .write(&install.config_dir);
    install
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

fn command(install: &Probe) -> Command {
    let mut cmd = coyote_command(&install.dirs());
    cmd.env("XDG_CACHE_HOME", &install.temp_root)
        .env("TERM", "xterm-256color")
        .env_remove("IS_SANDBOX")
        .env_remove("NO_COLOR")
        .current_dir(&install.home_dir);
    cmd
}

/// Drains what the REPL prints while it settles at its prompt, answering every cursor
/// position query, so the next line typed is not mixed into a repaint. Returns the
/// escape-stripped text drained.
fn settle(session: &mut Target) -> String {
    let mut seen = Vec::new();
    session.set_expect_timeout(Some(Duration::from_millis(1200)));
    while let Ok(read) = session.expect(Regex(r"(?s).+")) {
        answer_cursor_queries(session, read.as_bytes());
        seen.extend_from_slice(read.as_bytes());
    }
    session.set_expect_timeout(Some(EXPECT_TIMEOUT));
    strip_escapes(&seen)
}

fn start(install: &Probe) -> Target {
    let mut cmd = command(install);
    cmd.args(["--repl", "--session", "setup"]);
    let mut session = spawn_repl(cmd);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    session
}

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    let _ = session.get_process().wait();
}

/// Waits for the question `question` and for its input to be ready (`ready`), and
/// returns the text shown from the question through the ready marker.
fn ask(session: &mut Target, question: &str, ready: &str) -> String {
    let head = wait_for_text(session, question);
    let body = wait_for_text(session, ready);
    format!("{head}{body}")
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

/// Sends `.mesh setup` and walks every question, answering a fresh config the way the
/// first-run test does: display "Alpha", person "Pat", a named mesh service "work",
/// join at startup, brief manual, the mailbox list kept, this network only. Returns the
/// text shown at the confirm (the before/after table).
fn walk_fresh_answers(session: &mut Target) -> String {
    keys(session, ".mesh setup\r");
    ask(session, Q_DISPLAY, TEXT_READY);
    keys(session, "Alpha");
    enter(session);
    ask(session, Q_PERSON, TEXT_READY);
    keys(session, "Pat");
    enter(session);
    let service = ask(session, Q_SERVICE, MENU_READY);
    for option in [
        "Keep \"port ",
        "The default one",
        "One with its own name",
        "One listening on a local TCP port",
    ] {
        assert!(
            service.contains(option),
            "the mesh-service menu lacks {option:?}:\n{service}"
        );
    }
    for _ in 0..2 {
        keys(session, DOWN);
    }
    enter(session);
    ask(session, Q_SERVICE_NAME, TEXT_READY);
    keys(session, "work");
    enter(session);
    ask(session, Q_JOIN, MENU_READY);
    pick(session, "Yes");
    ask(session, Q_BRIEF, MENU_READY);
    pick(session, "manual");
    ask(session, Q_MAILBOX, MENU_READY);
    pick(session, "Keep the list");
    ask(session, Q_WIDER, MENU_READY);
    pick(session, "only this network");
    ask(session, Q_CONFIRM, CONFIRM_READY)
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

/// The `rns==<version>` the bundled relay script installs, which Coyote's own texts
/// name; tests/scripts_pins.rs keeps the two equal.
fn rns_spec() -> String {
    let script =
        fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/mesh-relay.sh"))
            .unwrap();
    script
        .lines()
        .find_map(|line| line.strip_prefix("DEFAULT_RNS_SPEC=\""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("scripts/mesh-relay.sh sets no DEFAULT_RNS_SPEC=\"...\"")
        .to_string()
}

/// Yes at the confirm writes the `mesh:` block, keeps every other key and the old file
/// as config.yaml.bak; a second run with the same answers says the settings already
/// match and writes nothing.
#[test]
fn yes_writes_the_mesh_block_with_a_backup_and_the_same_answers_again_change_nothing() {
    let install = fresh_install("yes");
    let original = read_config(&install);
    let mut session = start(&install);

    let table = walk_fresh_answers(&mut session);
    for row in [
        "mesh.display_name",
        "mesh.person_name",
        "mesh.enabled",
        "mesh.brief",
        "Alpha",
        "Pat",
        "work",
        "manual",
    ] {
        assert!(
            table.contains(row),
            "the confirm table lacks {row:?}:\n{table}"
        );
    }
    keys(&mut session, "y");
    enter(&mut session);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    settle(&mut session);
    assert!(
        !after.contains("Nothing was changed"),
        "Yes at the confirm still printed `Nothing was changed.`:\n{after}"
    );

    let written = read_config(&install);
    let block = mesh_block(&written);
    let mut failures = Vec::new();
    for want in [
        "display_name: Alpha",
        "person_name: Pat",
        "work",
        "enabled: true",
        "brief: manual",
        "announce: false",
    ] {
        if !block.contains(want) {
            failures.push(format!("the mesh block lacks {want:?}"));
        }
    }
    for kept in [
        "model: dryrun:dry-model",
        "dry_run: true",
        "save_session: false",
        "name: dryrun",
        "max_input_tokens: 100000",
    ] {
        if !written.contains(kept) {
            failures.push(format!("a key outside the mesh block was lost: {kept:?}"));
        }
    }
    match fs::read_to_string(backup_path(&install)) {
        Ok(backup) if backup == original => {}
        Ok(backup) => failures.push(format!("config.yaml.bak is not the old file:\n{backup}")),
        Err(err) => failures.push(format!("no config.yaml.bak: {err}")),
    }
    assert!(
        failures.is_empty(),
        "{}\n\n--- config.yaml ---\n{written}\n--- output ---\n{after}",
        failures.join("\n")
    );

    // The same answers again: every set value is offered as Keep.
    keys(&mut session, ".mesh setup\r");
    let display = ask(&mut session, Q_DISPLAY, MENU_READY);
    for option in ["Keep \"Alpha\"", "Type a new one", "None"] {
        assert!(
            display.contains(option),
            "the display-name menu lacks {option:?}:\n{display}"
        );
    }
    pick(&mut session, "Keep");
    let person = ask(&mut session, Q_PERSON, MENU_READY);
    assert!(person.contains("Keep \"Pat\""), "{person}");
    pick(&mut session, "Keep");
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "Keep");
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "Yes");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    ask(&mut session, Q_WIDER, MENU_READY);
    pick(&mut session, "only this network");
    let again = wait_for_text(&mut session, ALREADY_MATCH);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    assert!(
        !again.contains("Write these settings"),
        "the same answers still asked to write:\n{again}"
    );
    assert_eq!(
        read_config(&install),
        written,
        "the same answers rewrote config.yaml"
    );
    assert_eq!(
        fs::read_to_string(backup_path(&install)).unwrap(),
        original,
        "the same answers replaced config.yaml.bak"
    );
    exit_clean(&mut session);
}

/// Esc at the first question, Esc at a menu mid-way, and No (the default) at the
/// confirm each print "Nothing was changed." and leave config.yaml as it was.
#[test]
fn esc_mid_way_and_no_at_the_confirm_change_nothing() {
    let install = fresh_install("esc-no");
    let original = read_config(&install);
    let mut session = start(&install);

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, ESC);
    wait_for_text(&mut session, NOTHING_CHANGED);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    assert_eq!(
        read_config(&install),
        original,
        "Esc at the first question wrote config.yaml"
    );

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Alpha");
    enter(&mut session);
    ask(&mut session, Q_PERSON, TEXT_READY);
    enter(&mut session);
    ask(&mut session, Q_SERVICE, MENU_READY);
    keys(&mut session, ESC);
    let esc = wait_for_text(&mut session, NOTHING_CHANGED);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    assert!(!esc.contains("Write these settings"), "{esc}");
    assert_eq!(
        read_config(&install),
        original,
        "Esc mid-way wrote config.yaml"
    );

    walk_fresh_answers(&mut session);
    enter(&mut session);
    let no = wait_for_text(&mut session, NOTHING_CHANGED);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    assert!(
        no.contains("No"),
        "Enter at the confirm did not answer No:\n{no}"
    );
    assert_eq!(
        read_config(&install),
        original,
        "No at the confirm wrote config.yaml"
    );
    assert!(
        !backup_path(&install).exists(),
        "a run that changed nothing left config.yaml.bak"
    );
    exit_clean(&mut session);
}

/// With a display name and a person name set, "Type a new one" replaces the display
/// name and "None" takes the person name out; the mesh keys not asked about stay.
#[test]
fn type_a_new_one_replaces_and_none_takes_the_key_out() {
    let install = fresh_install("replace-none");
    let mut session = start(&install);
    walk_fresh_answers(&mut session);
    keys(&mut session, "y");
    enter(&mut session);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    let first = read_config(&install);
    assert!(first.contains("display_name: Alpha"), "{first}");

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, MENU_READY);
    pick(&mut session, "Type a new one");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Beta");
    enter(&mut session);
    ask(&mut session, Q_PERSON, MENU_READY);
    pick(&mut session, "None");
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "Keep");
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "Yes");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    ask(&mut session, Q_WIDER, MENU_READY);
    pick(&mut session, "only this network");
    let table = ask(&mut session, Q_CONFIRM, CONFIRM_READY);
    assert!(table.contains("Beta"), "{table}");
    keys(&mut session, "y");
    enter(&mut session);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);
    exit_clean(&mut session);

    let written = read_config(&install);
    let block = mesh_block(&written);
    assert!(block.contains("display_name: Beta"), "{written}");
    assert!(!block.contains("Alpha"), "{written}");
    assert!(
        !block.contains("person_name"),
        "None left the person name:\n{written}"
    );
    assert!(block.contains("brief: manual"), "{written}");
    assert!(block.contains("announce: false"), "{written}");
}

/// `.mesh help` lists the verb with its summary; `--help` prints the usage; a stray
/// argument is refused with the usage and nothing is asked.
#[test]
fn help_lists_setup_and_a_stray_argument_asks_nothing() {
    let install = fresh_install("help");
    let original = read_config(&install);
    let mut session = start(&install);

    keys(&mut session, ".mesh help\r");
    let help = settle(&mut session);
    let row = help
        .lines()
        .find(|l| l.contains(".mesh setup"))
        .unwrap_or_default()
        .to_string();
    assert!(
        row.contains(SUMMARY),
        "the `.mesh setup` row: {row:?}\n{help}"
    );

    keys(&mut session, ".mesh setup --help\r");
    let usage = settle(&mut session);
    assert!(usage.contains("Usage: .mesh setup"), "{usage}");
    assert!(usage.contains(SUMMARY), "{usage}");
    assert!(
        !usage.contains("What name should"),
        "`--help` asked:\n{usage}"
    );

    keys(&mut session, ".mesh setup extra\r");
    let stray = settle(&mut session);
    assert!(stray.contains("Usage: .mesh setup"), "{stray}");
    assert!(
        !stray.contains("What name should"),
        "a stray argument asked:\n{stray}"
    );
    exit_clean(&mut session);
    assert_eq!(read_config(&install), original);
}

/// With the named mesh service not running, the wizard still writes the block and then
/// prints the steps to install a mesh service by hand, with no offer to install one.
/// Skipped where a mesh service answers at the default endpoint, which the named one
/// shares off Linux.
#[test]
fn a_named_mesh_service_not_running_gets_the_steps_by_hand_after_the_write() {
    if default_service_may_answer() {
        eprintln!("skipped: something answers where the default mesh service listens");
        return;
    }
    let install = fresh_install_on_port("no-service", closed_port());
    let mut session = start(&install);
    walk_fresh_answers(&mut session);
    keys(&mut session, "y");
    enter(&mut session);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    let tail = settle(&mut session);
    let shown = format!("{after}{tail}");
    exit_clean(&mut session);

    let uv_install = format!("uv tool install {}", rns_spec());
    for want in [
        "The mesh service Coyote is set to use (work) is not running.",
        uv_install.as_str(),
    ] {
        assert!(
            shown.contains(want),
            "{want:?} was not shown with the named mesh service not running:\n{shown}"
        );
    }
    assert!(
        !shown.contains("Install the mesh service now?"),
        "a named mesh service got the offer to install the default one:\n{shown}"
    );
    assert!(
        !shown.contains("Nothing was changed"),
        "Yes at the confirm still printed `Nothing was changed.`:\n{shown}"
    );
    let written = read_config(&install);
    assert!(
        mesh_block(&written).contains("display_name: Alpha"),
        "the block was not written:\n{written}"
    );
}

/// Whether something may answer where the default mesh service listens: anything but a
/// refused or missing endpoint, which is what makes the wizard offer the install.
fn default_service_may_answer() -> bool {
    #[cfg(target_os = "linux")]
    let dialed = {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixStream};
        SocketAddr::from_abstract_name(b"rns/default")
            .and_then(|addr| UnixStream::connect_addr(&addr))
            .map(drop)
    };
    #[cfg(not(target_os = "linux"))]
    let dialed = std::net::TcpStream::connect_timeout(
        &"127.0.0.1:37428".parse().unwrap(),
        Duration::from_secs(2),
    )
    .map(drop);
    !matches!(dialed, Err(err) if matches!(err.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound))
}

/// With the default mesh service not running, the wizard writes the block, then offers to
/// install it; Enter answers No, and the decline prints the one-line install and the steps
/// by hand. Skipped where a mesh service already answers, since there is no offer then.
#[test]
fn the_default_mesh_service_not_running_gets_the_offer_and_enter_declines_it() {
    if default_service_may_answer() {
        eprintln!("skipped: something answers where the default mesh service listens");
        return;
    }
    let install = fresh_install_on_port("offer-decline", closed_port());
    let mut session = start(&install);

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Alpha");
    enter(&mut session);
    ask(&mut session, Q_PERSON, TEXT_READY);
    enter(&mut session);
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "The default one");
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "No");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    ask(&mut session, Q_WIDER, MENU_READY);
    pick(&mut session, "only this network");
    ask(&mut session, Q_CONFIRM, CONFIRM_READY);
    keys(&mut session, "y");
    enter(&mut session);
    let offer = ask(&mut session, Q_INSTALL, CONFIRM_READY);
    assert!(
        offer.contains("Coyote can install it now with the relay script"),
        "the install question came without the offer:\n{offer}"
    );
    enter(&mut session);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    let tail = settle(&mut session);
    let shown = format!("{after}{tail}");
    exit_clean(&mut session);

    let uv_install = format!("uv tool install {}", rns_spec());
    for want in [
        "The mesh service was not installed.",
        "scripts/mesh-relay.sh | bash",
        "To install the mesh service yourself:",
        uv_install.as_str(),
    ] {
        assert!(
            shown.contains(want),
            "Enter at the install question did not print {want:?}:\n{shown}"
        );
    }
    assert!(
        !shown.contains("Installing the mesh service"),
        "Enter at the install question ran the relay script:\n{shown}"
    );
    let written = read_config(&install);
    assert!(
        mesh_block(&written).contains("display_name: Alpha"),
        "the block was not written:\n{written}"
    );
}

/// "Reach sessions beyond this network?" defaults to No; Yes ends the wizard with a
/// next-step line naming `.mesh network find` and does not run it.
#[test]
fn reaching_beyond_this_network_names_network_find_and_does_not_run_it() {
    let install = fresh_install("wider");
    let mut session = start(&install);

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Alpha");
    enter(&mut session);
    ask(&mut session, Q_PERSON, TEXT_READY);
    enter(&mut session);
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "Keep");
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "No");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    let wider = ask(&mut session, Q_WIDER, MENU_READY);
    let options: Vec<&str> = wider
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("only this network") || l.contains("through a public entry"))
        .collect();
    assert!(
        options
            .first()
            .is_some_and(|l| l.starts_with('>') && l.contains("No, only this network")),
        "the wider-network question does not default to No:\n{wider}"
    );
    assert!(
        wider.contains("Yes, through a public entry"),
        "the wider-network question lacks Yes:\n{wider}"
    );
    assert!(
        !wider.contains("Now:"),
        "the wider-network question shows a Now: line:\n{wider}"
    );
    pick(&mut session, "through a public entry");
    ask(&mut session, Q_CONFIRM, CONFIRM_READY);
    keys(&mut session, "y");
    enter(&mut session);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    let tail = settle(&mut session);
    let shown = format!("{after}{tail}");
    exit_clean(&mut session);

    let at = shown
        .find("To reach sessions beyond this network, run:")
        .unwrap_or_else(|| panic!("no next-step line for the wider network:\n{shown}"));
    assert!(
        shown[at..].contains(".mesh network find"),
        "the next step does not name `.mesh network find`:\n{shown}"
    );
    assert!(
        !shown.contains("How do you want to choose")
            && !shown.contains("Looking up public entries"),
        "the wizard ran the find flow inline:\n{shown}"
    );
}

/// How the stub `bash` ends.
#[derive(Clone, Copy)]
enum StubEnd {
    Exit(i32),
    Signal,
}

/// A dir holding the stub tools, and the dir they log into.
struct Stubs {
    bin: PathBuf,
    log: PathBuf,
}

fn stub_tools(install: &Probe) -> Stubs {
    use std::os::unix::fs::PermissionsExt;
    let bin = install.temp_root.join("stub-bin");
    let log = install.temp_root.join("stub-log");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&log).unwrap();
    let bash = "#!/bin/sh\n\
        echo \"bash $*\" >> \"$STUB_LOG/calls\"\n\
        if [ -f \"$1\" ]; then\n\
          cp \"$1\" \"$STUB_LOG/script\"\n\
          dirname \"$1\" > \"$STUB_LOG/dir\"\n\
          ls -ld \"$(dirname \"$1\")\" > \"$STUB_LOG/dir-mode\"\n\
        fi\n\
        echo '[coyote-mesh] stub relay script ran'\n\
        if [ \"$STUB_END\" = signal ]; then kill -9 $$; fi\n\
        exit \"$STUB_END\"\n";
    let other = "#!/bin/sh\necho \"$(basename \"$0\") $*\" >> \"$STUB_LOG/calls\"\nexit 1\n";
    for (name, body) in [
        ("bash", bash),
        ("systemctl", other),
        ("launchctl", other),
        ("powershell", other),
        ("powershell.exe", other),
    ] {
        let path = bin.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Stubs { bin, log }
}

/// Collapses every run of whitespace to one space, so a line the REPL wraps still
/// matches its sentence.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs `.mesh setup` on a fresh install picking the default mesh service, answers y to
/// the install offer with the stub `bash` ending as `end`, and returns what was shown
/// after the offer, the stubs, and the install.
fn accept_the_offer(label: &str, end: StubEnd) -> (String, Stubs, Probe) {
    let install = fresh_install_on_port(label, closed_port());
    let stubs = stub_tools(&install);
    let path = format!(
        "{}:{}",
        stubs.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = command(&install);
    cmd.env("PATH", path)
        .env("STUB_LOG", &stubs.log)
        .env(
            "STUB_END",
            match end {
                StubEnd::Exit(code) => code.to_string(),
                StubEnd::Signal => "signal".to_string(),
            },
        )
        .args(["--repl", "--session", "setup"]);
    let mut session = spawn_repl(cmd);
    wait_for(&mut session, SESSION_PROMPT);
    settle(&mut session);

    keys(&mut session, ".mesh setup\r");
    ask(&mut session, Q_DISPLAY, TEXT_READY);
    keys(&mut session, "Alpha");
    enter(&mut session);
    ask(&mut session, Q_PERSON, TEXT_READY);
    enter(&mut session);
    ask(&mut session, Q_SERVICE, MENU_READY);
    pick(&mut session, "The default one");
    ask(&mut session, Q_JOIN, MENU_READY);
    pick(&mut session, "No");
    ask(&mut session, Q_BRIEF, MENU_READY);
    pick(&mut session, "manual");
    ask(&mut session, Q_MAILBOX, MENU_READY);
    pick(&mut session, "Keep the list");
    ask(&mut session, Q_WIDER, MENU_READY);
    pick(&mut session, "only this network");
    ask(&mut session, Q_CONFIRM, CONFIRM_READY);
    keys(&mut session, "y");
    enter(&mut session);
    let offer = strip_escapes(ask(&mut session, Q_INSTALL, CONFIRM_READY).as_bytes());
    assert!(
        flat(&offer).contains(&format!(
            "The mesh service (`rnsd`) is not running on this machine. Coyote can install it now with the relay script that ships with this version of Coyote. The script installs {}",
            rns_spec()
        )),
        "the install question came without the worded offer:\n{offer}"
    );
    keys(&mut session, "y");
    enter(&mut session);
    let after = strip_escapes(&wait_for(&mut session, SESSION_PROMPT));
    let tail = settle(&mut session);
    exit_clean(&mut session);
    (format!("{after}{tail}"), stubs, install)
}

/// Asserts the relay script ran once, from an owner-only temp dir under TMPDIR holding
/// the bundled script byte for byte, and that the dir is gone afterwards.
fn assert_ran_the_bundled_script_privately(stubs: &Stubs, install: &Probe, shown: &str) {
    let calls = fs::read_to_string(stubs.log.join("calls")).unwrap_or_default();
    let relay_runs: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("bash ") && l.ends_with("mesh-relay.sh"))
        .collect();
    assert_eq!(
        relay_runs.len(),
        1,
        "the relay script did not run exactly once:\n{calls}\n--- shown ---\n{shown}"
    );
    let bundled =
        fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/mesh-relay.sh"))
            .unwrap();
    let ran = fs::read_to_string(stubs.log.join("script")).unwrap();
    assert!(
        ran == bundled,
        "the script run is not the bundled scripts/mesh-relay.sh"
    );
    let dir = PathBuf::from(fs::read_to_string(stubs.log.join("dir")).unwrap().trim());
    assert!(
        dir.starts_with(&install.temp_root),
        "the script ran from {dir:?}, outside TMPDIR {:?}",
        install.temp_root
    );
    let mode = fs::read_to_string(stubs.log.join("dir-mode")).unwrap();
    assert!(
        mode.starts_with("drwx------"),
        "the script dir is not owner-only: {mode}"
    );
    assert!(!dir.exists(), "the script dir {dir:?} was left behind");
}

fn assert_manual_steps(shown: &str) {
    let flat = flat(shown);
    let spec = rns_spec();
    for want in [
        "To install the mesh service yourself:".to_string(),
        "curl -LsSf https://astral.sh/uv/install.sh | sh".to_string(),
        format!("uv tool install {spec}"),
        format!("pipx install {spec}"),
        "nohup rnsd -s >/dev/null 2>&1 &".to_string(),
        "https://reticulum.network/manual/gettingstartedfast.html".to_string(),
    ] {
        assert!(
            flat.contains(&want),
            "the steps by hand lack {want:?}:\n{shown}"
        );
    }
}

/// Yes at the offer with a relay script that exits 3: the progress line, the script's
/// own line, the worded failure with the exit code, then the steps by hand; no check.
#[test]
fn yes_with_a_failing_relay_script_prints_the_exit_code_and_the_steps() {
    if default_service_may_answer() {
        eprintln!("skipped: something answers where the default mesh service listens");
        return;
    }
    let (shown, stubs, install) = accept_the_offer("offer-fail", StubEnd::Exit(3));
    let text = flat(&shown);
    for want in [
        "Installing the mesh service. This can take a few minutes; the relay script's own lines follow.",
        "[coyote-mesh] stub relay script ran",
        "The relay script stopped before the mesh service was installed (exit code 3); its lines above say why.",
    ] {
        assert!(
            text.contains(want),
            "yes with a failing script lacks {want:?}:\n{shown}"
        );
    }
    assert!(
        !text.contains("Checking that the mesh service answers"),
        "a failed script was still checked:\n{shown}"
    );
    assert_manual_steps(&shown);
    assert_ran_the_bundled_script_privately(&stubs, &install, &shown);
    assert!(mesh_block(&read_config(&install)).contains("display_name: Alpha"));
}

/// Yes at the offer with a relay script a signal stops: the approved signal wording.
#[test]
fn yes_with_a_relay_script_stopped_by_a_signal_says_so() {
    if default_service_may_answer() {
        eprintln!("skipped: something answers where the default mesh service listens");
        return;
    }
    let (shown, stubs, install) = accept_the_offer("offer-signal", StubEnd::Signal);
    assert!(
        flat(&shown).contains(
            "The relay script stopped before the mesh service was installed (stopped by a signal); its lines above say why."
        ),
        "a script stopped by a signal was not reported as such:\n{shown}"
    );
    assert_manual_steps(&shown);
    assert_ran_the_bundled_script_privately(&stubs, &install, &shown);
}

/// Yes at the offer with a relay script that exits 0 but leaves no service: the check
/// runs and reports that no service runs through the label, then the steps by hand.
#[test]
fn yes_with_a_relay_script_that_sets_up_no_service_reports_the_detection() {
    if default_service_may_answer() {
        eprintln!("skipped: something answers where the default mesh service listens");
        return;
    }
    let (shown, stubs, install) = accept_the_offer("offer-none", StubEnd::Exit(0));
    let text = flat(&shown);
    let label = if cfg!(target_os = "macos") {
        "the `com.coyote.rnsd` launchd agent"
    } else {
        "the `coyote-rnsd` systemd user service"
    };
    for want in [
        "Installing the mesh service.".to_string(),
        "Checking that the mesh service answers".to_string(),
        format!(
            "The relay script finished, but Coyote found no mesh service running through {label}."
        ),
    ] {
        assert!(
            text.contains(&want),
            "yes with no service set up lacks {want:?}:\n{shown}"
        );
    }
    assert!(
        !text.contains("The mesh service is installed and running"),
        "no service was set up, yet success was reported:\n{shown}"
    );
    assert_manual_steps(&shown);
    assert_ran_the_bundled_script_privately(&stubs, &install, &shown);
}

/// What `.mesh config show` prints for the running session.
fn session_settings(session: &mut Target) -> String {
    keys(session, ".mesh config show\r");
    // The rows run enabled, announce, display_name, about, share_session_name,
    // person_name, brief, ..., knock_retention_hours.
    let shown = wait_for_text(session, "knock_retention_hours");
    settle(session);
    shown
}

/// A write that config.yaml's dir refuses leaves the running session's mesh settings
/// as they were; a write that lands hands the new settings to the running session, so
/// `.mesh config show` reads them without a restart.
#[test]
fn a_refused_write_leaves_the_session_settings_and_a_landed_write_updates_them() {
    use std::os::unix::fs::PermissionsExt;
    let install = fresh_install("session-sync");
    let original = read_config(&install);
    let mut session = start(&install);

    let before = session_settings(&mut session);
    assert!(
        before.contains("display_name") && !before.contains("Alpha"),
        "a fresh session already shows Alpha:\n{before}"
    );

    fs::set_permissions(&install.config_dir, fs::Permissions::from_mode(0o555)).unwrap();
    walk_fresh_answers(&mut session);
    keys(&mut session, "y");
    enter(&mut session);
    let refused = wait_for_text(&mut session, "Permission denied");
    settle(&mut session);
    fs::set_permissions(&install.config_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !refused.contains("Wrote the mesh settings"),
        "a read-only config dir still reported a write:\n{refused}"
    );
    assert_eq!(
        read_config(&install),
        original,
        "the refused write changed config.yaml"
    );
    let after_refused = session_settings(&mut session);
    assert!(
        !after_refused.contains("Alpha") && !after_refused.contains("Pat"),
        "a refused write still changed the session's settings:\n{after_refused}"
    );

    walk_fresh_answers(&mut session);
    keys(&mut session, "y");
    enter(&mut session);
    wait_for_text(&mut session, r"Wrote the mesh settings to config\.yaml");
    settle(&mut session);
    assert!(mesh_block(&read_config(&install)).contains("display_name: Alpha"));
    let after_write = session_settings(&mut session);
    for want in ["Alpha", "Pat", "manual"] {
        assert!(
            after_write.contains(want),
            "after the write the session's settings lack {want:?}:\n{after_write}"
        );
    }
    exit_clean(&mut session);
}
