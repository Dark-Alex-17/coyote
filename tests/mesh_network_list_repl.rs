//! Black-box coverage of `.mesh network list` and `.mesh network remove`, through the
//! real `coyote` binary in a pty:
//!
//! - list: a config Coyote added nothing to prints the empty-state line; one with added
//!   entries prints the table with each entry's address, how long it is kept and its
//!   state, then the discovery line. With no mesh service answering every state is "not
//!   known" and the footer says so; with the stand-in rnsd the entries are connected.
//! - remove `--yes` of the last entry: the block and its marker line are gone,
//!   `discover_interfaces = No`, the old file is kept as `config.bak`, and the
//!   relay-script service is restarted.
//! - remove of a name Coyote did not add changes nothing and runs no service tool.
//! - remove while the relay-script service reads another config is refused before writing.
//!
//! Isolation as in `mesh_network_find_repl.rs`: the proxy variables point at a closed
//! loopback port, `launchctl`, `systemctl`, `id` and `powershell.exe` are logging stubs
//! first on `PATH`, the rnsd config lives under a temp `HOME`, and the interface list
//! comes from a python3 stand-in for rnsd's RPC listener. The tests that need the
//! stand-in are skipped with a note when no python3 is installed.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use expectrl::{Eof, Expect, Regex};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    EXPECT_TIMEOUT, Probe, Target, answer_cursor_queries, spawn_repl, strip_escapes, wait_for,
    wait_for_text,
};

const SESSION_PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*net(\x1b\[[0-9;]*m)*\)";
const RPC_KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NO_ANSWER: &str =
    "The mesh service did not answer, so Coyote cannot tell which entries are connected.";

/// rnsd's RPC as RNS 1.6 serves it: one request per connection, msgpack both ways.
const FAKE_RNSD: &str = r#"
import sys, struct, re
from multiprocessing.connection import Listener
import os
port, key, config = int(sys.argv[1]), bytes.fromhex(sys.argv[2]), sys.argv[3]
served = sys.argv[4] if len(sys.argv) > 4 else None
def pk(v):
    if isinstance(v, bool): return b'\xc3' if v else b'\xc2'
    if isinstance(v, int): return b'\xcf' + struct.pack('>Q', v)
    if isinstance(v, str):
        b = v.encode(); return b'\xdb' + struct.pack('>I', len(b)) + b
    if isinstance(v, list): return b'\xdd' + struct.pack('>I', len(v)) + b''.join(pk(x) for x in v)
    if isinstance(v, dict): return b'\xdf' + struct.pack('>I', len(v)) + b''.join(pk(k) + pk(x) for k, x in v.items())
    return b'\xc0'
def stat(name, short, kind, up=True):
    return {"name": name, "short_name": short, "type": kind, "status": up, "rxb": 0, "txb": 0}
listener = Listener(('127.0.0.1', port), authkey=key)
while True:
    try:
        conn = listener.accept()
        conn.recv_bytes()
        text = open(config).read()
        ifs = [stat("Shared Instance[%d]" % port, "Shared Instance", "LocalServerInterface")]
        if served and os.path.exists(served):
            for line in open(served).read().splitlines():
                name, up = line.rsplit(' ', 1)
                ifs.append(stat("TCPInterface[%s]" % name, name, "TCPClientInterface", up == "up"))
        else:
            for block in re.split(r'(?m)^\s*\[\[', text)[1:]:
                name = block.split(']]', 1)[0]
                ifs.append(stat("TCPInterface[%s]" % name, name, "TCPClientInterface"))
        conn.send_bytes(pk({"interfaces": ifs, "rxb": 0, "txb": 0}))
        conn.close()
    except Exception as e:
        print("fake rnsd:", e, file=sys.stderr, flush=True)
"#;

/// `[[Coyote: Hub]]`, used only until the mesh service finds others.
const HUB: &str = "  # Added by Coyote (managed entry)\n  [[Coyote: Hub]]\n    \
                   type = TCPClientInterface\n    enabled = Yes\n    \
                   target_host = hub.example.org\n    target_port = 4242\n    \
                   bootstrap_only = Yes\n";
/// `[[Coyote: Keep]]`, kept for good.
const KEEP: &str = "  # Added by Coyote (managed entry)\n  [[Coyote: Keep]]\n    \
                    type = TCPClientInterface\n    enabled = Yes\n    \
                    target_host = keep.example.net\n    target_port = 4965\n";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn silent_listener() -> u16 {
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

/// What the relay-script service stubs report.
enum Service {
    Absent,
    Running(PathBuf),
}

struct Install {
    probe: Probe,
    control_port: u16,
    mesh_on: bool,
    rnsd: Option<Child>,
}

impl Drop for Install {
    fn drop(&mut self) {
        if let Some(mut child) = self.rnsd.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Install {
    /// An rnsd config with discovery on and `blocks` under `[interfaces]`.
    fn new(label: &str, blocks: &[&str]) -> Self {
        Self::with_mesh(label, blocks, false)
    }

    /// As `new`, with `mesh.enabled` set to `mesh_on` (the node joins through a silent
    /// loopback relay).
    fn with_mesh(label: &str, blocks: &[&str], mesh_on: bool) -> Self {
        let shared_port = silent_listener();
        let control_port = free_port();
        let probe = Probe::fresh("coyote-mesh-network-list", label);
        DryRunConfig::default()
            .vault_password_file(&probe.vault_pass())
            .setting("function_calling_support: true")
            .append(&format!(
                "save_session: false\n\
                 mesh:\n\
                 \x20 enabled: {mesh_on}\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {shared_port}}}\n"
            ))
            .write(&probe.config_dir);
        let install = Self {
            probe,
            control_port,
            mesh_on,
            rnsd: None,
        };
        fs::create_dir_all(install.rns_dir()).unwrap();
        fs::write(
            install.rns_config(),
            format!(
                "# rnsd config written by the test\n\
                 [reticulum]\n\
                 \x20 enable_transport = Yes\n\
                 \x20 share_instance = Yes\n\
                 \x20 shared_instance_type = tcp\n\
                 \x20 shared_instance_port = {shared_port}\n\
                 \x20 instance_control_port = {control_port}\n\
                 \x20 rpc_key = {RPC_KEY_HEX}\n\
                 \x20 discover_interfaces = Yes\n\
                 \x20 autoconnect_discovered_interfaces = 3\n\
                 \n\
                 [logging]\n\
                 \x20 loglevel = 2\n\
                 \n\
                 [interfaces]\n\
                 \x20 # a comment the edit must keep\n\
                 {}",
                blocks.concat()
            ),
        )
        .unwrap();
        install.write_stubs();
        install.set_service(Service::Absent);
        install
    }

    fn rns_dir(&self) -> PathBuf {
        self.probe.home_dir.join(".reticulum")
    }

    fn rns_config(&self) -> PathBuf {
        self.rns_dir().join("config")
    }

    fn rns_backup(&self) -> PathBuf {
        self.rns_dir().join("config.bak")
    }

    fn read_rns(&self) -> String {
        fs::read_to_string(self.rns_config()).unwrap()
    }

    fn stub_dir(&self) -> PathBuf {
        self.probe.temp_root.join("stub-bin")
    }

    fn tool_log(&self) -> PathBuf {
        self.probe.temp_root.join("tools.log")
    }

    fn tools_run(&self) -> String {
        fs::read_to_string(self.tool_log()).unwrap_or_default()
    }

    /// Scripts what `launchctl print` and `systemctl --user show` report for the
    /// relay-script service.
    fn set_service(&self, service: Service) {
        let unit = self.probe.temp_root.join("coyote-rnsd.service");
        let (printed, shown) = match &service {
            Service::Absent => (
                String::new(),
                "ActiveState=inactive\nFragmentPath=\n".to_string(),
            ),
            Service::Running(dir) => {
                fs::write(
                    &unit,
                    format!(
                        "[Service]\nExecStart=/usr/local/bin/rnsd --config \"{}\"\n",
                        dir.display()
                    ),
                )
                .unwrap();
                (
                    format!(
                        "gui/501/com.coyote.rnsd = {{\n\tactive count = 1\n\tstate = running\n\targuments = {{\n\t\t/usr/local/bin/rnsd\n\t\t--config\n\t\t{}\n\t}}\n}}\n",
                        dir.display()
                    ),
                    format!("ActiveState=active\nFragmentPath={}\n", unit.display()),
                )
            }
        };
        fs::write(self.probe.temp_root.join("launchd-print"), printed).unwrap();
        fs::write(self.probe.temp_root.join("systemd-show"), shown).unwrap();
    }

    fn write_stubs(&self) {
        let dir = self.stub_dir();
        fs::create_dir_all(&dir).unwrap();
        let log = self.tool_log().display().to_string();
        let print = self
            .probe
            .temp_root
            .join("launchd-print")
            .display()
            .to_string();
        let show = self
            .probe
            .temp_root
            .join("systemd-show")
            .display()
            .to_string();
        let launchctl = format!(
            "#!/bin/sh\necho \"launchctl $*\" >> '{log}'\n\
             case \"$1\" in\n\
             print) if [ -s '{print}' ]; then cat '{print}'; exit 0; else echo 'Could not find service' >&2; exit 113; fi;;\n\
             kickstart) exit 0;;\n\
             *) exit 1;;\n\
             esac\n"
        );
        let systemctl = format!(
            "#!/bin/sh\necho \"systemctl $*\" >> '{log}'\n\
             case \"$2\" in\n\
             show) cat '{show}'; exit 0;;\n\
             restart) exit 0;;\n\
             *) exit 1;;\n\
             esac\n"
        );
        let id = format!("#!/bin/sh\necho \"id $*\" >> '{log}'\necho 501\n");
        let powershell = format!(
            "#!/bin/sh\necho \"powershell.exe $*\" >> '{log}'\necho 'a test stub' >&2\nexit 1\n"
        );
        for (name, body) in [
            ("launchctl", launchctl),
            ("systemctl", systemctl),
            ("id", id),
            ("powershell.exe", powershell),
        ] {
            let path = dir.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn command(&self) -> Command {
        let mut cmd = coyote_command(&self.probe.dirs());
        let closed = format!("http://127.0.0.1:{}", free_port());
        let path = format!(
            "{}:{}",
            self.stub_dir().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("XDG_CACHE_HOME", &self.probe.temp_root)
            .env("XDG_CONFIG_HOME", self.probe.home_dir.join(".config"))
            .env("TERM", "xterm-256color")
            .env("PATH", path)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("IS_SANDBOX")
            .env_remove("NO_COLOR")
            .current_dir(&self.probe.home_dir);
        for var in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            cmd.env(var, &closed);
        }
        cmd
    }

    fn start(&self) -> Target {
        let mut cmd = self.command();
        cmd.args(["--repl", "--session", "net"]);
        let mut session = spawn_repl(cmd);
        if self.mesh_on {
            wait_for_text(&mut session, r"Joined the mesh as you / net");
        }
        wait_for(&mut session, SESSION_PROMPT);
        settle(&mut session);
        session
    }

    /// Starts the stand-in rnsd serving exactly `served` (name, online) as its interface
    /// list instead of the config's blocks. `None` when no python3 is installed.
    fn start_rnsd_serving(&mut self, served: &[(&str, bool)]) -> Option<()> {
        let file = self.probe.temp_root.join("served");
        let body: String = served
            .iter()
            .map(|(name, up)| format!("{name} {}\n", if *up { "up" } else { "down" }))
            .collect();
        fs::write(&file, body).unwrap();
        self.spawn_rnsd(Some(file))
    }

    /// Starts the stand-in rnsd RPC listener on this install's control port, listing the
    /// `[[...]]` blocks of the config as online. `None` when no python3 is installed.
    fn start_rnsd(&mut self) -> Option<()> {
        self.spawn_rnsd(None)
    }

    fn spawn_rnsd(&mut self, served: Option<PathBuf>) -> Option<()> {
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|status| status.success())?;
        let mut rnsd = Command::new("python3");
        rnsd.args(["-c", FAKE_RNSD])
            .arg(self.control_port.to_string())
            .arg(RPC_KEY_HEX)
            .arg(self.rns_config());
        if let Some(file) = served {
            rnsd.arg(file);
        }
        let child = rnsd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the stand-in rnsd");
        self.rnsd = Some(child);
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", self.control_port)).is_ok() {
                return Some(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "the stand-in rnsd did not listen on {} in 30 s",
            self.control_port
        );
    }
}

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

fn exit_clean(session: &mut Target) {
    session.send(".exit\r").expect("leave the REPL");
    session.expect(Eof).expect("the REPL exits after .exit");
    let _ = session.get_process().wait();
}

/// Runs `line`, waits for `pattern`, and returns everything shown until the REPL is quiet.
fn run(session: &mut Target, line: &str, pattern: &str) -> String {
    session.send(format!("{line}\r")).unwrap();
    let head = wait_for_text(session, pattern);
    format!("{head}{}", settle(session))
}

fn restarted(tools: &str) -> bool {
    tools.contains("launchctl kickstart -k gui/501/com.coyote.rnsd")
        || tools.contains("systemctl --user restart coyote-rnsd")
}

/// The table row of `shown` naming `name`, its cells split on the table's separators.
fn row<'a>(shown: &'a str, name: &str) -> Vec<&'a str> {
    const SEPARATORS: [char; 3] = ['|', '\u{2502}', '\u{2506}'];
    let line = shown
        .lines()
        .find(|line| line.split(SEPARATORS).any(|cell| cell.trim() == name))
        .unwrap_or_else(|| panic!("no row for {name:?}:\n{shown}"));
    line.split(SEPARATORS)
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .collect()
}

#[test]
fn list_without_added_entries_says_so_and_names_find() {
    let install = Install::new("list-empty", &[]);
    let mut session = install.start();

    let shown = run(
        &mut session,
        ".mesh network list",
        r"`\.mesh network find` adds one\.",
    );
    exit_clean(&mut session);

    let want = format!(
        "Coyote has not added a public entry to the mesh service config at {}. `.mesh network find` adds one.",
        install.rns_config().display()
    );
    assert!(shown.contains(&want), "no empty-state line:\n{shown}");
    assert_eq!(install.tools_run(), "", "list ran a service tool");
}

#[test]
fn list_shows_each_added_entry_and_its_state() {
    let mut install = Install::new("list-entries", &[HUB, KEEP]);
    let mut session = install.start();
    let unanswered = run(
        &mut session,
        ".mesh network list",
        r"cannot tell which entries",
    );
    exit_clean(&mut session);

    assert!(
        unanswered.contains(&format!(
            "Public entries Coyote added to the mesh service config at {}:",
            install.rns_config().display()
        )),
        "{unanswered}"
    );
    assert_eq!(
        row(&unanswered, "Hub"),
        [
            "Hub",
            "hub.example.org:4242",
            "until others are found",
            "not known"
        ]
    );
    assert_eq!(
        row(&unanswered, "Keep"),
        ["Keep", "keep.example.net:4965", "for good", "not known"]
    );
    assert!(unanswered.contains("discovery: on"), "{unanswered}");
    assert!(unanswered.contains(NO_ANSWER), "{unanswered}");

    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }
    let mut session = install.start();
    let answered = run(&mut session, ".mesh network list", r"discovery: on");
    exit_clean(&mut session);

    assert_eq!(row(&answered, "Hub")[3], "connected", "{answered}");
    assert_eq!(row(&answered, "Keep")[3], "connected", "{answered}");
    assert!(!answered.contains(NO_ANSWER), "{answered}");
    assert_eq!(install.tools_run(), "", "list ran a service tool");
}

#[test]
fn remove_yes_of_the_last_entry_sets_pre_existing_discovery_off_and_restarts_the_service() {
    let mut install = Install::new("remove-last", &[HUB]);
    install.set_service(Service::Running(install.rns_dir()));
    let before = install.read_rns();
    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }
    let mut session = install.start();

    let shown = run(
        &mut session,
        ".mesh network remove hub --yes",
        r"'Hub' is gone\.",
    );
    exit_clean(&mut session);

    let written = install.read_rns();
    assert!(!written.contains("Coyote: Hub"), "{written}");
    assert!(!written.contains("Added by Coyote"), "{written}");
    assert!(
        written.contains("discover_interfaces = No"),
        "discovery was not turned off:\n{written}"
    );
    assert!(
        written.contains("autoconnect_discovered_interfaces = 3"),
        "{written}"
    );
    assert!(
        written.contains("# a comment the edit must keep"),
        "{written}"
    );
    assert_eq!(fs::read_to_string(install.rns_backup()).unwrap(), before);
    for want in [
        "remove  Hub  hub.example.org:4242".to_string(),
        "set     discover_interfaces = no  (now: Yes)".to_string(),
        format!("Wrote the change to {}", install.rns_config().display()),
    ] {
        assert!(shown.contains(&want), "lacks {want:?}:\n{shown}");
    }
    assert!(
        restarted(&install.tools_run()),
        "the service was not restarted:\n{}\n{shown}",
        install.tools_run()
    );
}

#[test]
fn remove_of_a_name_coyote_did_not_add_changes_nothing() {
    let install = Install::new("remove-missing", &[HUB]);
    let before = install.read_rns();
    let mut session = install.start();

    let shown = run(
        &mut session,
        ".mesh network remove Nope --yes",
        r"shows the ones it added\.",
    );
    exit_clean(&mut session);

    assert!(
        shown.contains(
            "Nothing was changed: Coyote added no public entry named 'Nope'. `.mesh network list` shows the ones it added."
        ),
        "{shown}"
    );
    assert_eq!(install.read_rns(), before);
    assert!(!install.rns_backup().exists());
    assert_eq!(install.tools_run(), "", "a service tool ran");
}

#[test]
fn remove_while_the_service_reads_another_config_is_refused_before_writing() {
    let install = Install::new("remove-other", &[HUB, KEEP]);
    let other = install.probe.temp_root.join("other-rns");
    fs::create_dir_all(&other).unwrap();
    install.set_service(Service::Running(other.clone()));
    let before = install.read_rns();
    let mut session = install.start();

    let shown = run(
        &mut session,
        ".mesh network remove Hub --yes",
        r"starts the mesh service with the config in",
    );
    exit_clean(&mut session);

    assert_eq!(
        install.read_rns(),
        before,
        "a change was written for a service reading another config:\n{shown}"
    );
    assert!(!install.rns_backup().exists());
    assert!(
        shown.contains("Nothing was changed: the `")
            && shown.contains(&other.display().to_string()),
        "expected the refusal naming the config the service reads instead:\n{shown}"
    );
    assert!(
        !shown.contains("Coyote will change the mesh service"),
        "the preview came before the refusal:\n{shown}"
    );
    assert!(!restarted(&install.tools_run()));
}

/// `[[Coyote: New]]`, kept for good, not yet loaded by the service.
const NEW: &str = "  # Added by Coyote (managed entry)\n  [[Coyote: New]]\n    \
                   type = TCPClientInterface\n    enabled = Yes\n    \
                   target_host = new.example.com\n    target_port = 4000\n";
/// A block the user wrote by hand; Coyote must neither list nor remove it.
const MINE: &str = "  [[Mine]]\n    type = TCPClientInterface\n    enabled = Yes\n    \
                    target_host = mine.example.com\n    target_port = 4001\n";
const Q_LAST: &str = r"is the last public entry Coyote added\. Turn discovery off too, so the mesh service stops finding others\?";
const Q_WRITE: &str = r"Write this change\?";
const Q_RESTART: &str = r"Restart the mesh service now\?";
const READY: &str = r"y/N|Y/n";

fn answer(session: &mut Target, question: &str, key: &str) -> String {
    let head = wait_for_text(session, question);
    let tail = wait_for_text(session, READY);
    session.send(key).unwrap();
    thread::sleep(Duration::from_millis(200));
    session.send("\r").unwrap();
    thread::sleep(Duration::from_millis(200));
    strip_escapes(format!("{head}{tail}").as_bytes())
}

fn back_at_prompt(session: &mut Target) -> String {
    let text = strip_escapes(&wait_for(session, SESSION_PROMPT));
    format!("{text}{}", settle(session))
}

/// A live interface list: an online entry is connected, an offline one is not, one the
/// service has not loaded waits for a restart and the footer explains it; a hand-written
/// block is not listed.
#[test]
fn list_shows_connected_not_connected_and_waits_for_a_restart() {
    let mut install = Install::new("list-states", &[HUB, KEEP, NEW, MINE]);
    if install
        .start_rnsd_serving(&[
            ("Coyote: Hub", true),
            ("Coyote: Keep", false),
            ("Mine", true),
        ])
        .is_none()
    {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }
    let mut session = install.start();
    let shown = run(&mut session, ".mesh network list", r"discovery: on");
    exit_clean(&mut session);

    assert_eq!(row(&shown, "Hub")[3], "connected", "{shown}");
    assert_eq!(row(&shown, "Keep")[3], "not connected", "{shown}");
    assert_eq!(
        row(&shown, "New"),
        [
            "New",
            "new.example.com:4000",
            "for good",
            "waits for a restart"
        ],
        "{shown}"
    );
    assert!(
        shown.contains(
            "An entry that waits for a restart is loaded when the mesh service restarts."
        ),
        "{shown}"
    );
    assert!(
        !shown.contains("mine.example.com"),
        "a hand-written block was listed:\n{shown}"
    );
    assert!(!shown.contains(NO_ANSWER), "{shown}");
}

/// No name prints the usage and changes nothing.
#[test]
fn remove_without_a_name_prints_usage() {
    let install = Install::new("remove-usage", &[HUB]);
    let before = install.read_rns();
    let mut session = install.start();
    let shown = run(&mut session, ".mesh network remove", r"<name>");
    exit_clean(&mut session);
    assert!(
        shown.contains(".mesh network remove <name> [--yes]"),
        "no usage:\n{shown}"
    );
    assert_eq!(install.read_rns(), before);
    assert!(!install.rns_backup().exists());
    assert_eq!(install.tools_run(), "");
}

/// Not the last entry: no discovery question, the preview names only the removal, and
/// No at "Write this change?" changes nothing.
#[test]
fn remove_of_one_of_two_entries_asks_no_discovery_question_and_no_changes_nothing() {
    let install = Install::new("remove-decline", &[HUB, KEEP]);
    install.set_service(Service::Running(install.rns_dir()));
    let before = install.read_rns();
    let mut session = install.start();
    session.send(".mesh network remove keep\r").unwrap();
    let shown = answer(&mut session, Q_WRITE, "n");
    let after = back_at_prompt(&mut session);
    exit_clean(&mut session);

    assert!(
        !regex_is(&shown, Q_LAST),
        "asked the discovery question:\n{shown}"
    );
    for want in [
        format!(
            "Coyote will change the mesh service (rnsd) config at {}:",
            install.rns_config().display()
        ),
        "remove  Keep  keep.example.net:4965".to_string(),
        "The old file is kept as config.bak.".to_string(),
    ] {
        assert!(shown.contains(&want), "lacks {want:?}:\n{shown}");
    }
    assert!(!shown.contains("discover_interfaces"), "{shown}");
    assert!(after.contains("Nothing was changed."), "{after}");
    assert_eq!(install.read_rns(), before);
    assert!(!install.rns_backup().exists());
    assert!(!restarted(&install.tools_run()));
}

/// Declining to turn discovery off removes the last entry and leaves discovery on; the
/// restart is then a separate question, and No there does not restart.
#[test]
fn remove_last_entry_declining_discovery_off_keeps_discovery_and_asks_restart_separately() {
    let install = Install::new("remove-last-keep-discovery", &[HUB, MINE]);
    install.set_service(Service::Running(install.rns_dir()));
    let mut session = install.start();
    session.send(".mesh network remove HUB\r").unwrap();
    let mut shown = answer(&mut session, Q_LAST, "n");
    assert!(
        shown.contains("'Hub' is the last public entry Coyote added. Turn discovery off too, so the mesh service stops finding others?"),
        "{shown}"
    );
    assert!(
        shown.contains("Y/n"),
        "the discovery question does not default to yes:\n{shown}"
    );
    shown.push_str(&answer(&mut session, Q_WRITE, "y"));
    assert!(
        !restarted(&install.tools_run()),
        "restarted before the restart question"
    );
    shown.push_str(&answer(&mut session, Q_RESTART, "n"));
    shown.push_str(&back_at_prompt(&mut session));
    exit_clean(&mut session);

    assert!(
        shown.contains("remove  Hub  hub.example.org:4242"),
        "{shown}"
    );
    assert!(!shown.contains("set     discover_interfaces"), "{shown}");
    let written = install.read_rns();
    assert!(!written.contains("Coyote: Hub"), "{written}");
    assert!(
        written.contains("[[Mine]]"),
        "the hand-written block was touched:\n{written}"
    );
    assert!(written.contains("discover_interfaces = Yes"), "{written}");
    assert!(install.rns_backup().exists());
    assert!(
        !restarted(&install.tools_run()),
        "No at the restart question restarted"
    );
}

/// Discovery already off: removing the last entry asks no discovery question.
#[test]
fn remove_last_entry_with_discovery_off_asks_no_discovery_question() {
    let install = Install::new("remove-disc-off", &[HUB]);
    let text = install
        .read_rns()
        .replace("discover_interfaces = Yes", "discover_interfaces = No");
    fs::write(install.rns_config(), text).unwrap();
    let mut session = install.start();
    session.send(".mesh network remove Hub\r").unwrap();
    let shown = answer(&mut session, Q_WRITE, "n");
    back_at_prompt(&mut session);
    exit_clean(&mut session);
    assert!(
        !regex_is(&shown, Q_LAST),
        "asked the discovery question:\n{shown}"
    );
    assert!(!shown.contains("set     discover_interfaces"), "{shown}");
}

/// A config Coyote cannot write: nothing written, the manual text names the block, the
/// discovery setting and the restart step.
#[test]
fn remove_from_an_unwritable_config_prints_the_change_to_make_by_hand() {
    let install = Install::new("remove-manual", &[HUB]);
    let before = install.read_rns();
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o555)).unwrap();
    let mut session = install.start();
    let shown = run(
        &mut session,
        ".mesh network remove Hub --yes",
        r"restart the mesh service",
    );
    exit_clean(&mut session);
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(install.read_rns(), before);
    for want in [
        format!("Coyote cannot write {} (", install.rns_config().display()),
        "To make the change yourself, delete the block [[Coyote: Hub]] under [interfaces] and the comment line above it".to_string(),
        "and set this under [reticulum]:".to_string(),
        "  discover_interfaces = no".to_string(),
        "After you make the change, restart the mesh service".to_string(),
    ] {
        assert!(shown.contains(&want), "lacks {want:?}:\n{shown}");
    }
}

/// Group help lists list and remove with the approved rows.
#[test]
fn network_help_lists_list_and_remove() {
    let install = Install::new("help", &[]);
    let mut session = install.start();
    let group = run(&mut session, ".mesh network help", r"remove");
    exit_clean(&mut session);
    for want in [
        "Show the public entries Coyote added and whether each is connected",
        "Remove a public entry Coyote added, then restart the mesh service",
        "The mesh service has a working connection to the entry right now.",
    ] {
        assert!(group.contains(want), "lacks {want:?}:\n{group}");
    }
}

fn regex_is(text: &str, pattern: &str) -> bool {
    fancy_regex::Regex::new(pattern)
        .unwrap()
        .is_match(text)
        .unwrap_or(false)
}

fn doctor_and_overview(install: &Install) -> (String, String) {
    let mut session = install.start();
    let doctor = run(&mut session, ".mesh doctor", r"Summary: ");
    let overview = run(&mut session, ".mesh", r"wider network: ");
    exit_clean(&mut session);
    (doctor, overview)
}

fn check_line<'a>(doctor: &'a str, name: &str) -> &'a str {
    doctor
        .lines()
        .find(|l| l.contains(name) && (l.contains("pass") || l.contains("warn")))
        .unwrap_or_else(|| panic!("no {name:?} check:\n{doctor}"))
}

#[test]
fn doctor_and_overview_with_none_added_say_only_this_network() {
    let mut install = Install::with_mesh("dr-none", &[], true);
    if install.start_rnsd().is_none() {
        return;
    }
    let (doctor, overview) = doctor_and_overview(&install);
    let line = check_line(&doctor, "wider network");
    assert!(line.trim_start().starts_with("pass"), "{doctor}");
    assert!(
        line.contains("only this network; Coyote has not added a public entry"),
        "{doctor}"
    );
    assert!(
        doctor
            .contains("next step: run `.mesh network find` to reach sessions beyond this network"),
        "{doctor}"
    );
    assert!(
        overview.contains("wider network: only this network"),
        "{overview}"
    );
}

#[test]
fn doctor_and_overview_with_an_online_entry_say_connected_through_it() {
    let mut install = Install::with_mesh("dr-on", &[HUB, KEEP], true);
    if install
        .start_rnsd_serving(&[("Coyote: Hub", true), ("Coyote: Keep", false)])
        .is_none()
    {
        return;
    }
    let (doctor, overview) = doctor_and_overview(&install);
    let line = check_line(&doctor, "wider network");
    assert!(line.trim_start().starts_with("pass"), "{doctor}");
    assert!(line.contains("connected through 'Hub'"), "{doctor}");
    assert!(!line.contains("Keep"), "{doctor}");
    assert!(
        overview.contains("wider network: connected through 'Hub'"),
        "{overview}"
    );
}

#[test]
fn doctor_and_overview_with_entries_but_none_online_warn() {
    let mut install = Install::with_mesh("dr-down", &[HUB, KEEP], true);
    if install
        .start_rnsd_serving(&[("Coyote: Hub", false), ("Discovered", true)])
        .is_none()
    {
        return;
    }
    let (doctor, overview) = doctor_and_overview(&install);
    let line = check_line(&doctor, "wider network");
    assert!(line.trim_start().starts_with("warn"), "{doctor}");
    assert!(
        line.contains("2 public entries added, none connected"),
        "{doctor}"
    );
    assert!(
        doctor.contains("next step: `.mesh network list` shows each one; an entry may be down or a firewall may block it"),
        "{doctor}"
    );
    assert!(
        overview.contains("wider network: not connected (2 public entries added)"),
        "{overview}"
    );
}

#[test]
fn doctor_and_overview_with_a_silent_service_say_not_known() {
    let install = Install::with_mesh("dr-silent", &[HUB], true);
    let (doctor, overview) = doctor_and_overview(&install);
    let line = check_line(&doctor, "wider network");
    assert!(line.trim_start().starts_with("warn"), "{doctor}");
    assert!(
        line.contains("the mesh service did not answer, so Coyote cannot tell"),
        "{doctor}"
    );
    assert!(overview.contains("wider network: not known"), "{overview}");
}

#[test]
fn overview_with_the_mesh_off_has_no_wider_network_line() {
    let install = Install::new("ov-off", &[HUB]);
    let mut session = install.start();
    let overview = run(&mut session, ".mesh", r"\.mesh on");
    exit_clean(&mut session);
    assert!(!overview.contains("wider network:"), "{overview}");
}
