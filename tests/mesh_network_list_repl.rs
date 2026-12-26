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
port, key, config = int(sys.argv[1]), bytes.fromhex(sys.argv[2]), sys.argv[3]
def pk(v):
    if isinstance(v, bool): return b'\xc3' if v else b'\xc2'
    if isinstance(v, int): return b'\xcf' + struct.pack('>Q', v)
    if isinstance(v, str):
        b = v.encode(); return b'\xdb' + struct.pack('>I', len(b)) + b
    if isinstance(v, list): return b'\xdd' + struct.pack('>I', len(v)) + b''.join(pk(x) for x in v)
    if isinstance(v, dict): return b'\xdf' + struct.pack('>I', len(v)) + b''.join(pk(k) + pk(x) for k, x in v.items())
    return b'\xc0'
def stat(name, short, kind):
    return {"name": name, "short_name": short, "type": kind, "status": True, "rxb": 0, "txb": 0}
listener = Listener(('127.0.0.1', port), authkey=key)
while True:
    try:
        conn = listener.accept()
        conn.recv_bytes()
        text = open(config).read()
        ifs = [stat("Shared Instance[%d]" % port, "Shared Instance", "LocalServerInterface")]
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
        let shared_port = silent_listener();
        let control_port = free_port();
        let probe = Probe::fresh("coyote-mesh-network-list", label);
        DryRunConfig::default()
            .vault_password_file(&probe.vault_pass())
            .setting("function_calling_support: true")
            .append(&format!(
                "save_session: false\n\
                 mesh:\n\
                 \x20 enabled: false\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {shared_port}}}\n"
            ))
            .write(&probe.config_dir);
        let install = Self {
            probe,
            control_port,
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
        wait_for(&mut session, SESSION_PROMPT);
        settle(&mut session);
        session
    }

    /// Starts the stand-in rnsd RPC listener on this install's control port, listing the
    /// `[[...]]` blocks of the config as online. `None` when no python3 is installed.
    fn start_rnsd(&mut self) -> Option<()> {
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|status| status.success())?;
        let child = Command::new("python3")
            .args(["-c", FAKE_RNSD])
            .arg(self.control_port.to_string())
            .arg(RPC_KEY_HEX)
            .arg(self.rns_config())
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
fn remove_yes_of_the_last_entry_turns_discovery_off_and_restarts_the_service() {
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
        "no other_config_refusal:\n{shown}"
    );
    assert!(
        !shown.contains("Coyote will change the mesh service"),
        "the preview came before the refusal:\n{shown}"
    );
    assert!(!restarted(&install.tools_run()));
}
