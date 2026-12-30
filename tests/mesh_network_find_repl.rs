//! Black-box coverage of `.mesh network find`, through the real `coyote` binary in a pty:
//!
//! - Help: `.mesh help` lists the `.mesh network` group; `.mesh network help` lists the
//!   group's commands and words; `.mesh network` alone runs find; `--help` prints the usage
//!   with `--keep` and `--yes`.
//! - The list: offline, the directory "did not answer", so the list shipped with Coyote is
//!   used and the text says so, naming the snapshot's date.
//! - The pick: "How do you want to choose?", then "Pick public entry {n} of up to 3" with
//!   "Done" after the first pick. Esc at any question prints "Nothing was changed.".
//! - The privacy notice (four points) and the preview come before "Write this change?",
//!   whose default is No; No changes nothing and leaves no `config.bak`.
//! - Yes writes each pick as its own block with `bootstrap_only = yes` (`--keep`: without
//!   it), sets `discover_interfaces = yes` and `autoconnect_discovered_interfaces = 3` in
//!   `[reticulum]`, keeps every other line, and keeps the old file as `config.bak`.
//! - The same pick again (file Unchanged) still reaches the restart step.
//! - The restart: no relay-script service prints the manual step; a stopped one is not
//!   started; one reading another config is refused before writing; a running one is
//!   restarted (`--yes` covers the restart question) and the interface list is checked.
//! - A Set-only change never claims "loaded the change"; it says it cannot check.
//! - A file Coyote cannot write prints the block and the settings to add by hand.
//! - A remove that turns discovery off deletes the discovery keys find inserted and sets
//!   `discover_interfaces = No` when the file had that key before find.
//!
//! Isolation: the directory is never reached (the proxy variables reqwest honours point
//! at a closed loopback port). The service manager is never run:
//! `launchctl`, `systemctl`, `id` and `powershell.exe` are stubs first on `PATH`,
//! scripted per test and logging every call. The rnsd config lives under a temp `HOME`.
//! The interface check talks to a stand-in rnsd RPC listener (python3's
//! `multiprocessing.connection`, the handshake rnsd itself uses, keyed by the config's
//! `rpc_key`) that lists the `[[...]]` blocks of the config as online interfaces; the
//! tests that need it are skipped with a note when no python3 is installed.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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
const MENU_READY: &str = r"type to filter";
const CONFIRM_READY: &str = r"y/N";
const ESC: &str = "\x1b";

const BUNDLED: &str = r"directory\.rns\.recipes did not answer \(";
const BUNDLED_TAIL: &str = r"so this is the list shipped with Coyote, from \d{4}-\d{2}-\d{2}\. Some entries may be offline\.";
const Q_HOW: &str = r"How do you want to choose\?";
const Q_PICK_1: &str = r"Pick public entry 1 of up to 3";
const Q_PICK_2: &str = r"Pick public entry 2 of up to 3";
const Q_WRITE: &str = r"Write this change\?";
const NOTHING_CHANGED: &str = r"Nothing was changed\.";
const NOTICE_HEAD: &str = "Before you add a public entry:";
const NOTICE: [&str; 4] = [
    "Everyone on the public network can see this session when it is seen online, its display name included.",
    "Strangers can send this session a request to be trusted. Only sessions you trust get in.",
    "This machine passes other people's traffic along on the public network.",
    "Messages stay end-to-end encrypted.",
];
const NO_SERVICE: &str = r"it found no service set up by the Coyote relay script";
const ENTRY: &str = "Washmesh";

#[cfg(target_os = "macos")]
const BACKBONE_TYPE: &str = "TCPClientInterface";
#[cfg(not(target_os = "macos"))]
const BACKBONE_TYPE: &str = "BackboneInterface";

const RPC_KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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
            host = re.search(r'(?m)^\s*target_host\s*=\s*(\S+)', block)
            tport = re.search(r'(?m)^\s*target_port\s*=\s*(\S+)', block)
            addr = "%s:%s" % (host.group(1) if host else "?", tport.group(1) if tport else "?")
            ifs.append(stat("TCPInterface[%s/%s]" % (name, addr), name, "TCPClientInterface"))
        conn.send_bytes(pk({"interfaces": ifs, "rxb": 0, "txb": 0}))
        conn.close()
    except Exception as e:
        print("fake rnsd:", e, file=sys.stderr, flush=True)
"#;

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
    Stopped(PathBuf),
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
        // The unwritable-config test leaves the dir read-only; cleanup needs it back.
        let _ = fs::set_permissions(self.rns_dir(), fs::Permissions::from_mode(0o700));
    }
}

impl Install {
    fn new(label: &str, service: Service) -> Self {
        let shared_port = silent_listener();
        let control_port = free_port();
        let probe = Probe::fresh("coyote-mesh-network", label);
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
                 \n\
                 # a comment the edit must keep\n\
                 [logging]\n\
                 \x20 loglevel = 2\n\
                 \n\
                 [interfaces]\n\
                 \x20 # no interface here on purpose\n"
            ),
        )
        .unwrap();
        install.write_stubs();
        install.set_service(service);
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
            Service::Running(dir) | Service::Stopped(dir) => {
                let running = matches!(service, Service::Running(_));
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
                        "gui/501/com.coyote.rnsd = {{\n\tactive count = 1\n\tstate = {}\n\targuments = {{\n\t\t/usr/local/bin/rnsd\n\t\t--config\n\t\t{}\n\t}}\n}}\n",
                        if running { "running" } else { "not running" },
                        dir.display()
                    ),
                    format!(
                        "ActiveState={}\nFragmentPath={}\n",
                        if running { "active" } else { "inactive" },
                        unit.display()
                    ),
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

    /// Starts the stand-in rnsd RPC listener on this install's control port. `None` when
    /// no python3 is installed.
    fn start_rnsd(&mut self) -> Option<()> {
        let config = self.rns_config();
        self.start_rnsd_reading(&config)
    }

    /// Like `start_rnsd`, but the stand-in lists the `[[...]]` blocks of `config` as its
    /// online interfaces, so a test can have the file and the running service disagree.
    fn start_rnsd_reading(&mut self, config: &Path) -> Option<()> {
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
            .arg(config)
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

fn keys(session: &mut Target, text: &str) {
    session.send(text).unwrap();
    thread::sleep(Duration::from_millis(200));
}

fn enter(session: &mut Target) {
    keys(session, "\r");
}

fn pick(session: &mut Target, filter: &str) {
    keys(session, filter);
    enter(session);
}

fn ask(session: &mut Target, question: &str, ready: &str) -> String {
    let head = wait_for_text(session, question);
    let body = wait_for_text(session, ready);
    format!("{head}{body}")
}

/// Runs `line` and returns the text shown through the first question's menu.
fn open_find(session: &mut Target, line: &str) -> String {
    keys(session, &format!("{line}\r"));
    ask(session, Q_HOW, MENU_READY)
}

/// From the first question: "Let me pick 1 to 3", `ENTRY`, then Done. Returns the text
/// shown from the first pick question on.
fn pick_entry_then_done(session: &mut Target) -> String {
    pick(session, "pick 1 to 3");
    let first = ask(session, Q_PICK_1, MENU_READY);
    pick(session, ENTRY);
    let second = ask(session, Q_PICK_2, MENU_READY);
    assert!(
        second.contains("Done"),
        "the second pick does not offer Done:\n{second}"
    );
    pick(session, "Done");
    format!("{first}{second}")
}

/// Everything printed until the REPL is back at its prompt and quiet.
fn the_prompt(session: &mut Target) -> String {
    let text = strip_escapes(&wait_for(session, SESSION_PROMPT));
    format!("{text}{}", settle(session))
}

fn regex_like(text: &str, pattern: &str) -> bool {
    fancy_regex::Regex::new(pattern)
        .unwrap()
        .is_match(text)
        .unwrap_or(false)
}

fn restarted(tools: &str) -> bool {
    tools.contains("launchctl kickstart -k gui/501/com.coyote.rnsd")
        || tools.contains("systemctl --user restart coyote-rnsd")
}

fn assert_notice_then_preview(shown: &str, path: &Path) {
    let notice = shown
        .find(NOTICE_HEAD)
        .unwrap_or_else(|| panic!("no privacy notice:\n{shown}"));
    for point in NOTICE {
        assert!(
            shown.contains(point),
            "the notice lacks {point:?}:\n{shown}"
        );
    }
    let head = format!(
        "Coyote will change the mesh service (rnsd) config at {}:",
        path.display()
    );
    let preview = shown
        .find(&head)
        .unwrap_or_else(|| panic!("no preview naming {head:?}:\n{shown}"));
    assert!(
        notice < preview,
        "the notice came after the preview:\n{shown}"
    );
}

/// The `[[...]]` block of `config` whose header holds `name`, through the next header.
fn block_of(config: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = config.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_start().starts_with("[[") && l.contains(name))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .map_or(lines.len(), |n| start + 1 + n);
    Some(lines[start..end].join("\n"))
}

/// The value of `key` in `[reticulum]`.
fn setting(config: &str, key: &str) -> Option<String> {
    let mut in_reticulum = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_reticulum = trimmed == "[reticulum]";
            continue;
        }
        if in_reticulum
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// `.mesh help` lists the group; `.mesh network help` lists its command and words;
/// `--help` prints the usage with `--keep` and `--yes`; `.mesh network` alone runs find,
/// as the group help says (the group-default convention `.mesh invite` follows too).
#[test]
fn help_lists_network_find_and_its_flags() {
    let install = Install::new("help", Service::Absent);
    let before = install.read_rns();
    let mut session = install.start();

    keys(&mut session, ".mesh help\r");
    let help = settle(&mut session);
    let row = help
        .lines()
        .find(|l| l.contains(".mesh network "))
        .unwrap_or_default()
        .to_string();
    assert!(
        row.contains(
            "Find, list and remove public entries that connect this machine to sessions beyond this network"
        ),
        "the `.mesh network` row: {row:?}\n{help}"
    );

    keys(&mut session, ".mesh network find --help\r");
    let usage = settle(&mut session);
    for want in [
        ".mesh network find",
        "--keep",
        "--yes",
        "the picks are still asked",
    ] {
        assert!(usage.contains(want), "--help lacks {want:?}:\n{usage}");
    }
    assert!(
        !usage.contains("How do you want to choose"),
        "--help started the flow:\n{usage}"
    );

    keys(&mut session, ".mesh network help\r");
    let group = settle(&mut session);

    let bare = open_find(&mut session, ".mesh network");
    keys(&mut session, ESC);
    wait_for_text(&mut session, NOTHING_CHANGED);
    the_prompt(&mut session);
    exit_clean(&mut session);
    assert_eq!(install.read_rns(), before);
    assert_eq!(install.tools_run(), "", "help ran a service tool");
    assert!(regex_like(&bare, BUNDLED), "{bare}");
    let row = group
        .lines()
        .find(|l| l.contains(".mesh network find"))
        .unwrap_or_default()
        .to_string();
    assert!(
        !group.contains("How do you want to choose"),
        "`.mesh network help` started the find flow:\n{group}"
    );
    assert!(
        group.contains("`.mesh network` alone, or followed by flags, runs `.mesh network find`."),
        "the group help does not say what `.mesh network` alone does:\n{group}"
    );
    assert!(
        row.contains("Add 1 to 3 public entries to the mesh service config, then restart it"),
        "the `.mesh network find` row: {row:?}\n{group}"
    );
    for word in ["public entry", "kept for good"] {
        assert!(
            group.contains(word),
            "the words table lacks {word:?}:\n{group}"
        );
    }
}

/// Offline: the bundled list is used and says so. Esc at the first question, and Esc at
/// the pick, change nothing and run no service tool.
#[test]
fn offline_uses_the_bundled_list_and_esc_changes_nothing() {
    let install = Install::new("esc", Service::Absent);
    let before = install.read_rns();
    let mut session = install.start();

    let shown = open_find(&mut session, ".mesh network find");
    assert!(
        regex_like(&shown, BUNDLED) && regex_like(&shown, BUNDLED_TAIL),
        "the list does not say the bundled copy is used:\n{shown}"
    );
    for option in [
        "Pick for me: 2 entries run by different operators",
        "Let me pick 1 to 3",
    ] {
        assert!(
            shown.contains(option),
            "the first question lacks {option:?}:\n{shown}"
        );
    }
    keys(&mut session, ESC);
    wait_for_text(&mut session, NOTHING_CHANGED);
    the_prompt(&mut session);

    open_find(&mut session, ".mesh network find");
    pick(&mut session, "pick 1 to 3");
    ask(&mut session, Q_PICK_1, MENU_READY);
    keys(&mut session, ESC);
    let esc = wait_for_text(&mut session, NOTHING_CHANGED);
    the_prompt(&mut session);
    assert!(!esc.contains("Write this change"), "{esc}");
    exit_clean(&mut session);

    assert_eq!(install.read_rns(), before);
    assert!(!install.rns_backup().exists(), "Esc left config.bak");
    assert_eq!(install.tools_run(), "", "Esc ran a service tool");
}

/// "Pick for me" shows the notice and the preview before the confirm; Enter (No, the
/// default) changes nothing.
#[test]
fn pick_for_me_shows_notice_and_preview_and_no_changes_nothing() {
    let install = Install::new("no", Service::Absent);
    let before = install.read_rns();
    let mut session = install.start();

    open_find(&mut session, ".mesh network find");
    pick(&mut session, "Pick for me");
    let shown = ask(&mut session, Q_WRITE, CONFIRM_READY);
    assert_notice_then_preview(&shown, &install.rns_config());
    let adds: Vec<&str> = shown
        .lines()
        .filter(|l| l.trim_start().starts_with("add "))
        .collect();
    assert_eq!(
        adds.len(),
        2,
        "Pick for me did not preview 2 adds:\n{shown}"
    );
    for add in &adds {
        assert!(
            add.contains("used until the mesh service finds others"),
            "an add without the bootstrap wording: {add:?}\n{shown}"
        );
    }
    for set in [
        "discover_interfaces = yes",
        "autoconnect_discovered_interfaces = 3",
    ] {
        assert!(
            shown
                .lines()
                .any(|l| l.trim_start().starts_with("set") && l.contains(set)),
            "the preview lacks `set {set}`:\n{shown}"
        );
    }
    assert!(
        shown.contains("not set"),
        "the preview lacks the current value:\n{shown}"
    );
    assert!(
        shown.contains("config.bak"),
        "the preview does not name config.bak:\n{shown}"
    );

    enter(&mut session);
    let no = wait_for_text(&mut session, NOTHING_CHANGED);
    the_prompt(&mut session);
    exit_clean(&mut session);
    assert!(!no.contains("Wrote the change"), "{no}");
    assert_eq!(install.read_rns(), before);
    assert!(!install.rns_backup().exists(), "No left config.bak");
    assert!(!restarted(&install.tools_run()), "No ran a restart");
}

/// Yes writes the pick with `bootstrap_only = yes`, the two discovery settings and a
/// backup; with no relay-script service the restart step is printed, not run. The same
/// pick again leaves the file Unchanged and still reaches the restart step.
#[test]
fn yes_writes_bootstrap_entry_and_settings_and_the_same_pick_again_still_reaches_the_restart() {
    let install = Install::new("yes", Service::Absent);
    let before = install.read_rns();
    let mut session = install.start();

    open_find(&mut session, ".mesh network find");
    let mut shown = pick_entry_then_done(&mut session);
    shown.push_str(&ask(&mut session, Q_WRITE, CONFIRM_READY));
    assert_notice_then_preview(&shown, &install.rns_config());
    keys(&mut session, "y");
    enter(&mut session);
    let after = the_prompt(&mut session);

    let written = install.read_rns();
    let mut failures = Vec::new();
    if !after.contains(&format!(
        "Wrote the change to {}",
        install.rns_config().display()
    )) {
        failures.push("no `Wrote the change to {path}` line".to_string());
    }
    if !regex_like(&after, NO_SERVICE) {
        failures.push("no `found no service set up by the Coyote relay script` step".into());
    }
    if after.contains("Restart the mesh service now?") {
        failures.push("a restart question with no service to restart".into());
    }
    match block_of(&written, ENTRY) {
        Some(block) => {
            if !block.to_lowercase().contains("bootstrap_only = yes") {
                failures.push(format!("the block lacks bootstrap_only = yes:\n{block}"));
            }
            if !block.contains(BACKBONE_TYPE) {
                failures.push(format!("the block is not a {BACKBONE_TYPE}:\n{block}"));
            }
            if !block.contains("reticulum.washmesh.net") || !block.contains("7242") {
                failures.push(format!("the block lacks host/port:\n{block}"));
            }
        }
        None => failures.push("no block for the pick".into()),
    }
    if setting(&written, "discover_interfaces").map(|v| v.to_lowercase()) != Some("yes".into()) {
        failures.push("discover_interfaces is not yes".into());
    }
    if setting(&written, "autoconnect_discovered_interfaces").as_deref() != Some("3") {
        failures.push("autoconnect_discovered_interfaces is not 3".into());
    }
    if setting(&written, "enable_transport").as_deref() != Some("Yes") {
        failures.push("transport was turned off".into());
    }
    for kept in [
        "# rnsd config written by the test",
        "# a comment the edit must keep",
        "[logging]",
        "  # no interface here on purpose",
    ] {
        if !written.lines().any(|l| l == kept) {
            failures.push(format!("a line was lost: {kept:?}"));
        }
    }
    match fs::read_to_string(install.rns_backup()) {
        Ok(backup) if backup == before => {}
        Ok(backup) => failures.push(format!("config.bak is not the old file:\n{backup}")),
        Err(err) => failures.push(format!("no config.bak: {err}")),
    }
    if restarted(&install.tools_run()) {
        failures.push("a restart ran with no service identified".into());
    }
    assert!(
        failures.is_empty(),
        "{}\n--- config ---\n{written}\n--- output ---\n{after}",
        failures.join("\n")
    );

    // The same pick again: the file already has it and the settings.
    open_find(&mut session, ".mesh network find");
    pick_entry_then_done(&mut session);
    let mut again = the_prompt(&mut session);
    if again.contains("Write this change?") {
        keys(&mut session, "n");
        enter(&mut session);
        again.push_str(&the_prompt(&mut session));
    }
    exit_clean(&mut session);
    assert_eq!(
        install.read_rns(),
        written,
        "the same pick rewrote the file"
    );
    assert!(
        again.contains("already has") && again.contains("the discovery settings"),
        "the same pick does not say the file already has it:\n{again}"
    );
    assert!(
        regex_like(&again, NO_SERVICE),
        "the same pick (file unchanged) skipped the restart step:\n{again}"
    );
}

/// `--keep --yes` with a running relay-script service for this config: no write or
/// restart question, the entry is written without `bootstrap_only`, the service is
/// restarted, and the interface check reports the entry online.
#[test]
fn keep_yes_writes_a_permanent_entry_and_restarts_the_identified_service() {
    let mut install = Install::new("keep", Service::Absent);
    install.set_service(Service::Running(install.rns_dir()));
    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }
    let mut session = install.start();

    open_find(&mut session, ".mesh network find --keep --yes");
    let shown = format!(
        "{}{}",
        pick_entry_then_done(&mut session),
        the_prompt(&mut session)
    );
    exit_clean(&mut session);

    assert_notice_then_preview(&shown, &install.rns_config());
    assert!(
        shown.contains("kept for good"),
        "the preview lacks `kept for good`:\n{shown}"
    );
    assert!(
        !shown.contains("Write this change?"),
        "--yes still asked to write:\n{shown}"
    );
    assert!(
        !shown.contains("Restart the mesh service now?"),
        "--yes still asked to restart:\n{shown}"
    );
    let written = install.read_rns();
    let block = block_of(&written, ENTRY).unwrap_or_else(|| panic!("no block:\n{written}"));
    assert!(
        !block.contains("bootstrap_only"),
        "--keep wrote bootstrap_only:\n{block}"
    );
    let tools = install.tools_run();
    assert!(
        restarted(&tools),
        "the identified service was not restarted:\n{tools}\n{shown}"
    );
    assert!(
        shown.contains("The mesh service restarted and loaded the change:")
            && shown.contains("online"),
        "no `loaded the change: ... online` after the restart:\n{shown}"
    );
}

/// Runs `.mesh network find --yes` with `ENTRY` picked, then `.mesh network remove`
/// of it with `--yes`, which turns discovery off. Returns what the remove printed.
fn find_then_remove(install: &Install) -> String {
    let mut session = install.start();
    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    the_prompt(&mut session);
    assert!(
        block_of(&install.read_rns(), ENTRY).is_some(),
        "find did not write the entry:\n{}",
        install.read_rns()
    );
    keys(
        &mut session,
        &format!(".mesh network remove {ENTRY} --yes\r"),
    );
    let shown = the_prompt(&mut session);
    exit_clean(&mut session);
    shown
}

/// The discovery keys find inserted are deleted when the remove turns discovery off;
/// every other `[reticulum]` key and comment stays.
#[test]
fn find_then_remove_deletes_the_discovery_keys_coyote_inserted() {
    let install = Install::new("find-remove", Service::Absent);
    let before = install.read_rns();

    let shown = find_then_remove(&install);

    let written = install.read_rns();
    for want in [
        format!("remove  {ENTRY}  "),
        "remove  discover_interfaces = yes".to_string(),
        "remove  autoconnect_discovered_interfaces = 3".to_string(),
        format!("Wrote the change to {}", install.rns_config().display()),
    ] {
        assert!(shown.contains(&want), "lacks {want:?}:\n{shown}");
    }
    assert_eq!(setting(&written, "discover_interfaces"), None, "{written}");
    assert_eq!(
        setting(&written, "autoconnect_discovered_interfaces"),
        None,
        "{written}"
    );
    assert_eq!(written, before, "the remove did not restore the file");
    assert!(
        !restarted(&install.tools_run()),
        "a restart ran with no service identified"
    );
}

/// A discovery key the file had before find is set, not deleted, when the remove turns
/// discovery off; the one find inserted is deleted.
#[test]
fn remove_keeps_discovery_keys_that_were_there_before_find() {
    let install = Install::new("find-remove-kept", Service::Absent);
    let before = install.read_rns().replace(
        "  share_instance = Yes\n",
        "  share_instance = Yes\n  discover_interfaces = No\n",
    );
    fs::write(install.rns_config(), &before).unwrap();

    let shown = find_then_remove(&install);

    let written = install.read_rns();
    for want in [
        "set     discover_interfaces = no",
        "(now: Yes)",
        "remove  autoconnect_discovered_interfaces = 3",
    ] {
        assert!(shown.contains(want), "lacks {want:?}:\n{shown}");
    }
    assert_eq!(
        setting(&written, "discover_interfaces").as_deref(),
        Some("No"),
        "{written}"
    );
    assert_eq!(
        setting(&written, "autoconnect_discovered_interfaces"),
        None,
        "{written}"
    );
    assert_eq!(written, before, "the remove did not restore the file");
}

/// A Set-only change (the entry is there, the discovery settings are not): after the
/// restart the check must not claim "loaded the change"; it says it cannot check.
#[test]
fn set_only_change_does_not_claim_the_settings_were_loaded() {
    let mut install = Install::new("set-only", Service::Absent);
    {
        let mut session = install.start();
        open_find(&mut session, ".mesh network find --yes");
        pick_entry_then_done(&mut session);
        the_prompt(&mut session);
        exit_clean(&mut session);
    }
    let stripped: String = install
        .read_rns()
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with("discover_interfaces")
                && !t.starts_with("autoconnect_discovered_interfaces")
        })
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(block_of(&stripped, ENTRY).is_some(), "{stripped}");
    fs::write(install.rns_config(), &stripped).unwrap();
    install.set_service(Service::Running(install.rns_dir()));
    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }

    let mut session = install.start();
    open_find(&mut session, ".mesh network find --yes");
    let shown = format!(
        "{}{}",
        pick_entry_then_done(&mut session),
        the_prompt(&mut session)
    );
    exit_clean(&mut session);

    let adds = shown
        .lines()
        .filter(|l| l.trim_start().starts_with("add "))
        .count();
    assert_eq!(adds, 0, "the preview adds an entry the file has:\n{shown}");
    assert!(
        restarted(&install.tools_run()),
        "the Set-only change was not restarted:\n{}\n{shown}",
        install.tools_run()
    );
    assert!(
        !shown.contains("loaded the change"),
        "a Set-only change claims `loaded the change` unchecked:\n{shown}"
    );
    assert!(
        shown.contains(
            "The mesh service restarted. Coyote cannot check the discovery settings from here."
        ),
        "a Set-only change lacks the not-checkable line:\n{shown}"
    );
}

/// A relay-script service that reads another config is refused before writing, with the
/// other_config_refusal line.
#[test]
fn a_service_reading_another_config_is_refused_before_writing() {
    let install = Install::new("other", Service::Absent);
    let other = install.probe.temp_root.join("other-rns");
    fs::create_dir_all(&other).unwrap();
    install.set_service(Service::Running(other.clone()));
    let before = install.read_rns();
    let mut session = install.start();

    keys(&mut session, ".mesh network find --yes\r");
    let mut shown = settle(&mut session);
    if shown.contains("How do you want to choose") {
        pick_entry_then_done(&mut session);
        shown.push_str(&the_prompt(&mut session));
    }
    exit_clean(&mut session);

    assert_eq!(
        install.read_rns(),
        before,
        "a change was written for a service reading another config:\n{shown}"
    );
    assert!(!install.rns_backup().exists());
    assert!(
        shown.contains("Nothing was changed: the `")
            && shown.contains("starts the mesh service with the config in")
            && shown.contains(&other.display().to_string()),
        "no other_config_refusal:\n{shown}"
    );
    assert!(!restarted(&install.tools_run()));
}

/// A relay-script service that is set up but stopped is not started; the manual step is
/// printed after the write.
#[test]
fn a_stopped_service_is_not_started() {
    let install = Install::new("stopped", Service::Absent);
    install.set_service(Service::Stopped(install.rns_dir()));
    let mut session = install.start();

    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    let shown = the_prompt(&mut session);
    exit_clean(&mut session);

    assert!(shown.contains("Wrote the change to"), "{shown}");
    assert!(
        shown.contains("is set up but not running"),
        "no `set up but not running` step:\n{shown}"
    );
    assert!(!shown.contains("Restart the mesh service now?"), "{shown}");
    assert!(
        !restarted(&install.tools_run()),
        "a stopped service was started:\n{}",
        install.tools_run()
    );
}

/// A config Coyote cannot write: nothing is written, and the block and the settings to
/// add by hand are printed, then the restart step.
#[test]
fn an_unwritable_config_prints_the_change_to_make_by_hand() {
    let install = Install::new("manual", Service::Absent);
    let before = install.read_rns();
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o555)).unwrap();
    let mut session = install.start();

    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    let shown = the_prompt(&mut session);
    exit_clean(&mut session);
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(install.read_rns(), before);
    for want in [
        format!("Coyote cannot write {}", install.rns_config().display()),
        "To make the change yourself, add this under [interfaces]:".to_string(),
        "and set these under [reticulum]:".to_string(),
        "discover_interfaces = yes".to_string(),
        "autoconnect_discovered_interfaces = 3".to_string(),
        "After you make the change, restart the mesh service".to_string(),
        "reticulum.washmesh.net".to_string(),
    ] {
        assert!(
            shown.contains(&want),
            "the manual text lacks {want:?}:\n{shown}"
        );
    }
}

const Q_RESTART: &str = r"Restart the mesh service now\?";

/// After find wrote the entry and the discovery keys, a remove into a config Coyote
/// cannot write prints the lines to delete under `[reticulum]` and writes nothing.
#[test]
fn remove_into_an_unwritable_config_prints_the_lines_to_delete() {
    let install = Install::new("find-remove-manual", Service::Absent);
    let mut session = install.start();
    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    the_prompt(&mut session);
    let found = install.read_rns();
    assert!(block_of(&found, ENTRY).is_some(), "{found}");
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o555)).unwrap();
    keys(
        &mut session,
        &format!(".mesh network remove {ENTRY} --yes\r"),
    );
    let shown = the_prompt(&mut session);
    exit_clean(&mut session);
    fs::set_permissions(install.rns_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(install.rns_config(), fs::Permissions::from_mode(0o600)).unwrap();

    eprintln!("--- remove\n{shown}");
    assert_eq!(install.read_rns(), found, "a read-only config was changed");
    for want in [
        "remove  discover_interfaces = yes",
        "remove  autoconnect_discovered_interfaces = 3",
        "and delete these lines under [reticulum]:",
    ] {
        assert!(shown.contains(want), "lacks {want:?}:\n{shown}");
    }
    let after = shown
        .split("and delete these lines under [reticulum]:")
        .nth(1)
        .unwrap_or("");
    for line in [
        "discover_interfaces = Yes",
        "autoconnect_discovered_interfaces = 3",
    ] {
        assert!(
            after
                .to_ascii_lowercase()
                .contains(&line.to_ascii_lowercase()),
            "the lines to delete lack {line:?}:\n{shown}"
        );
    }
    assert!(!shown.contains("set     discover_interfaces"), "{shown}");
}

/// A config with the entry and the discovery keys but no record of what Coyote wrote
/// (as an older build left it): the remove sets discovery off as before and deletes no
/// key.
#[test]
fn remove_without_a_record_keeps_todays_treatment() {
    let install = Install::new("find-remove-unrecorded", Service::Absent);
    let mut session = install.start();
    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    the_prompt(&mut session);
    exit_clean(&mut session);
    let record = install
        .probe
        .config_dir
        .join("mesh")
        .join("rnsd-writes.jsonl");
    assert!(
        record.exists(),
        "find wrote no record at {}",
        record.display()
    );
    fs::remove_file(&record).unwrap();

    let mut session = install.start();
    keys(
        &mut session,
        &format!(".mesh network remove {ENTRY} --yes\r"),
    );
    let shown = the_prompt(&mut session);
    exit_clean(&mut session);

    eprintln!("--- remove\n{shown}");
    let written = install.read_rns();
    assert!(block_of(&written, ENTRY).is_none(), "{written}");
    assert!(!shown.contains("remove  discover_interfaces"), "{shown}");
    assert!(
        !shown.contains("remove  autoconnect_discovered_interfaces"),
        "{shown}"
    );
    assert_eq!(
        setting(&written, "discover_interfaces").as_deref(),
        Some("No"),
        "{written}"
    );
    assert!(
        setting(&written, "autoconnect_discovered_interfaces").is_some(),
        "{written}"
    );
}
const RESTART_READY: &str = r"y/N|Y/n";

/// Writes `ENTRY` and the discovery settings with `--yes` while no service is set up, so
/// a later find with the same pick finds the file Unchanged.
fn write_entry_once(install: &Install) {
    let mut session = install.start();
    open_find(&mut session, ".mesh network find --yes");
    pick_entry_then_done(&mut session);
    the_prompt(&mut session);
    exit_clean(&mut session);
    assert!(block_of(&install.read_rns(), ENTRY).is_some());
}

/// When the file already has everything and every entry is already online, the line
/// is "Nothing changed: the mesh service already has {names}."
/// and no restart is offered or run.
#[test]
fn unchanged_and_every_entry_online_offers_no_restart() {
    let mut install = Install::new("all-online", Service::Absent);
    write_entry_once(&install);
    let written = install.read_rns();
    install.set_service(Service::Running(install.rns_dir()));
    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }

    let mut session = install.start();
    open_find(&mut session, ".mesh network find");
    let mut shown = pick_entry_then_done(&mut session);
    shown.push_str(&the_prompt(&mut session));
    exit_clean(&mut session);

    assert_eq!(
        install.read_rns(),
        written,
        "the file was rewritten:\n{shown}"
    );
    assert!(
        shown.contains("Nothing changed: the mesh service already has") && {
            let at = shown
                .find("Nothing changed: the mesh service already has")
                .unwrap();
            shown[at..].contains(ENTRY)
        },
        "no `Nothing changed: the mesh service already has {{names}}.` line:\n{shown}"
    );
    assert!(
        !shown.contains("Write this change?"),
        "asked to write an Unchanged file:\n{shown}"
    );
    assert!(
        !shown.contains("Restart the mesh service now?"),
        "offered a restart although every entry is online:\n{shown}"
    );
    assert!(
        !restarted(&install.tools_run()),
        "restarted although every entry is online:\n{}",
        install.tools_run()
    );
}

/// The file already has the entry and the settings, but the running service has not
/// loaded them, so the restart is still offered, as its
/// own question (no `--yes`). No at that question restarts nothing and changes nothing.
#[test]
fn unchanged_but_not_loaded_still_offers_a_separate_restart_question() {
    let mut install = Install::new("not-loaded", Service::Absent);
    let snapshot = install.probe.temp_root.join("running-config");
    fs::write(&snapshot, install.read_rns()).unwrap();
    write_entry_once(&install);
    let written = install.read_rns();
    install.set_service(Service::Running(install.rns_dir()));
    if install.start_rnsd_reading(&snapshot).is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }

    let mut session = install.start();
    open_find(&mut session, ".mesh network find");
    let mut shown = pick_entry_then_done(&mut session);
    shown.push_str(&ask(&mut session, Q_RESTART, RESTART_READY));
    keys(&mut session, "n");
    enter(&mut session);
    shown.push_str(&the_prompt(&mut session));
    exit_clean(&mut session);

    assert_eq!(
        install.read_rns(),
        written,
        "the file was rewritten:\n{shown}"
    );
    assert!(
        shown.contains("already has") && shown.contains("and the discovery settings."),
        "no `{{path}} already has {{names}} and the discovery settings.` line:\n{shown}"
    );
    assert!(
        !shown.contains("Nothing changed: the mesh service already has"),
        "claims the service already has an entry it does not list online:\n{shown}"
    );
    assert!(
        !restarted(&install.tools_run()),
        "No at the restart question still restarted:\n{}",
        install.tools_run()
    );
}

/// Without `--yes`, the write and the restart are two questions; Yes to both writes,
/// restarts the identified service, and the check finds the entry online.
#[test]
fn without_yes_the_write_and_the_restart_are_separate_questions() {
    let mut install = Install::new("two-questions", Service::Absent);
    install.set_service(Service::Running(install.rns_dir()));
    if install.start_rnsd().is_none() {
        eprintln!("skipped: no python3 for the stand-in rnsd");
        return;
    }

    let mut session = install.start();
    open_find(&mut session, ".mesh network find");
    let mut shown = pick_entry_then_done(&mut session);
    shown.push_str(&ask(&mut session, Q_WRITE, CONFIRM_READY));
    assert!(
        !shown.contains("Restart the mesh service now?"),
        "the restart was asked before the write:\n{shown}"
    );
    keys(&mut session, "y");
    enter(&mut session);
    shown.push_str(&ask(&mut session, Q_RESTART, RESTART_READY));
    assert!(
        !restarted(&install.tools_run()),
        "restarted before the restart question was answered"
    );
    keys(&mut session, "y");
    enter(&mut session);
    shown.push_str(&the_prompt(&mut session));
    exit_clean(&mut session);

    assert!(
        shown.contains(&format!(
            "Wrote the change to {}",
            install.rns_config().display()
        )),
        "{shown}"
    );
    assert!(
        restarted(&install.tools_run()),
        "Yes at the restart question did not restart:\n{}\n{shown}",
        install.tools_run()
    );
    assert!(
        shown.contains("The mesh service restarted and loaded the change:")
            && shown.contains("online"),
        "no `loaded the change: ... online` after the restart:\n{shown}"
    );
}
