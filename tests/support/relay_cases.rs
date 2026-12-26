//! The relay script's scenarios as plain data: what a throwaway HOME holds before the
//! run, which flags the run gets, and what it must exit with, print and leave on disk.
//! The bash executor in `tests/mesh_relay_script.rs` turns a row into one run of
//! `scripts/mesh-relay.sh`. The pwsh executor in `tests/mesh_relay_ps1_script.rs` runs
//! the rows whose `flags_ps1` is mapped against `scripts/mesh-relay.ps1`, holding them
//! to the same expectations except where the row's `ps1` says the ps1 differs.
//!
//! Flags, env values, seeded file contents and link targets, stand-in bodies, expected
//! output may carry tokens the executor fills in for the run: `{home}` the throwaway
//! HOME, `{config}` the Reticulum config at `seed_at`, `{bin_dir}` the HOME's `bin`,
//! `{tools}` the HOME's `tools`, `{repo}` the checkout the script runs from and `{uid}`
//! the user id. The paths in `absent_paths` and `unchanged_files` are HOME-relative and
//! carry no tokens.
//!
//! Both executors also hold the configs the scripts write to the image's template,
//! rendered here the way the container's entrypoint renders it, through the shared
//! checks at the end of this file.
//! The file also holds the source-scanning helpers both executors use to check that
//! every row is run by the test it names.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use super::{repo, script};

/// The end of every refusal of a config that cannot serve Coyote.
macro_rules! would_not_serve_tail {
    () => {
        " so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again."
    };
}

/// Why a row whose stand-ins on PATH are POSIX sh scripts has no ps1 flags.
macro_rules! sh_stand_ins {
    () => {
        "puts POSIX sh stand-ins on PATH"
    };
}

/// The opening of the launchd-like `launchctl` stand-ins and their `print` arm: 0 while
/// the agent is loaded, and once a `bootout` has started an unload, 0 for as many more
/// probes as `$HOME/launchd.unloading` counts down, then 1.
macro_rules! launchctl_print_arm {
    () => {
        r#"case "$1" in
  print)
    if [ -f "$HOME/launchd.unloading" ]; then
      left=$(($(cat "$HOME/launchd.unloading") - 1))
      if [ "$left" -le 0 ]; then
        rm -f "$HOME/launchd.unloading" "$HOME/launchd.loaded"
        exit 1
      fi
      echo "$left" > "$HOME/launchd.unloading"
      exit 0
    fi
    [ -f "$HOME/launchd.loaded" ] && exit 0
    exit 1 ;;
"#
    };
}

/// A `bootout` arm that starts an unload `print` reports finished three probes later.
macro_rules! launchctl_bootout_arm {
    () => {
        r#"  bootout) echo 3 > "$HOME/launchd.unloading"; exit 0 ;;
"#
    };
}

/// A `bootstrap` arm that fails with an I/O error while the agent is loaded, as launchd
/// does, and otherwise keeps the plist it loaded in `$HOME/launchd.loaded`.
macro_rules! launchd_bootstrap_arm {
    () => {
        r#"  bootstrap)
    if [ -f "$HOME/launchd.loaded" ]; then
      echo 'Bootstrap failed: 5: Input/output error' >&2
      exit 5
    fi
    cp "$3" "$HOME/launchd.loaded"; exit 0 ;;
"#
    };
}

/// What a HOME whose PATH was shimmed holds before the script writes anything.
pub const SHIM_ENTRIES: [&str; 3] = ["shim", "shim/launchctl", "shim/uname"];

/// A hand-written config that can serve Coyote sessions: transport on and an enabled
/// listener on 4242 (rnsd leaves a stanza without `enabled` down), with no header of the
/// script's own, so the script proceeds without writing to it.
pub const SERVES_COYOTE: &str = "[reticulum]\nenable_transport = True\n\n[interfaces]\n  [[Loop]]\n    type = TCPServerInterface\n    enabled = Yes\n    listen_ip = 127.0.0.1\n    listen_port = 4242\n";

/// A config like the one an older Reticulum install leaves behind: transport off, no
/// listener on 4242, an AutoInterface and a run of `TCPClientInterface` stanzas. Three of
/// the enabled ones dial public hosts (a name, a routable address, 172.32/16 just past the
/// RFC1918 block); the disabled one, the one without an `enabled` key, `localhost`,
/// loopback, the three RFC1918 ranges, CGNAT, IPv4 link-local and the IPv6 ULA and
/// link-local ranges do not count.
pub const STALE_CONFIG: &str = "[reticulum]\n  enable_transport = no\n  share_instance = Yes\n\n[logging]\n  loglevel = 4\n\n[interfaces]\n  [[Default Interface]]\n    type = AutoInterface\n    enabled = Yes\n\n  [[RNS Testnet Dublin]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = dublin.connect.reticulum.network\n    target_port = 4965\n\n  [[Routable]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 203.0.113.7\n    target_port = 4242\n\n  [[Past RFC1918]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 172.32.0.5\n    target_port = 4242\n\n  [[Switched Off]]\n    type = TCPClientInterface\n    enabled = no\n    target_host = 198.51.100.1\n    target_port = 4242\n\n  [[Never Switched On]]\n    type = TCPClientInterface\n    target_host = 198.51.100.2\n    target_port = 4242\n\n  [[Home]]\n    type = TCPClientInterface\n    interface_enabled = True\n    target_host = 192.168.1.20\n    target_port = 4242\n\n  [[Office]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 10.1.2.3\n    target_port = 4242\n\n  [[Docker]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 172.20.0.5\n    target_port = 4242\n\n  [[Here]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = localhost\n    target_port = 4242\n\n  [[Loopback]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 127.0.0.1\n    target_port = 4243\n\n  [[Carrier NAT]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 100.64.0.1\n    target_port = 4242\n\n  [[Carrier NAT Top]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 100.127.255.254\n    target_port = 4242\n\n  [[IPv4 Link Local]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 169.254.10.20\n    target_port = 4242\n\n  [[IPv6 ULA]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = fd00:1234::5\n    target_port = 4242\n\n  [[IPv6 Link Local]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = fe80::1\n    target_port = 4242\n";

/// The note a run prints for the three public hosts `STALE_CONFIG` dials.
pub const PUBLIC_DIALS_NOTE: &str = "Note: this config also connects to 3 public relays; they see your sessions online, with mesh.display_name when it is set.";

/// The line a `--relay` run ends with, pointing at the config key that pins a team's
/// optional propagation node.
pub const PROPAGATION_NODE_POINTER: &str = "[coyote-mesh] A mailbox server is optional. If your team uses one, add its session address (not the relay host:port) to mesh.propagation_nodes in config.yaml; .mesh config show lists the mailbox servers seen, with their addresses.\n";

/// The line a macOS run prints after bootstrapping the agent.
pub const FIREWALL_POINTER: &str = "If macOS asks whether Python may accept incoming connections, allow it, or sessions on the local network cannot find each other (the mesh service logs 'No multicast echoes received'); System Settings > Network > Firewall > Options. Nodes using only the loopback relay are unaffected.";

/// A `launchctl` that behaves like launchd: `print` answers 0 while the agent is loaded,
/// `bootstrap` fails with an I/O error while it is, and `bootout` only starts an unload
/// that `print` reports finished after a few more probes. `bootstrap` keeps the plist it
/// loaded.
pub const LAUNCHCTL_LIKE_LAUNCHD: &str = concat!(
    launchctl_print_arm!(),
    launchctl_bootout_arm!(),
    launchd_bootstrap_arm!(),
    "esac\nexit 1"
);

/// Like `LAUNCHCTL_LIKE_LAUNCHD`, except `bootstrap` always fails, as launchd does when
/// the gui domain refuses the plist: the unload goes through and nothing gets loaded.
pub const LAUNCHCTL_WHOSE_BOOTSTRAP_FAILS_AFTER_THE_UNLOAD: &str = concat!(
    launchctl_print_arm!(),
    launchctl_bootout_arm!(),
    r#"  bootstrap)
    echo 'Bootstrap failed: 125: Domain does not support specified action' >&2
    exit 125 ;;
esac
exit 1"#
);

/// Like `LAUNCHCTL_LIKE_LAUNCHD`, with the number of `print` probes an unload takes read
/// from `$HOME/unload.after` so a test can place the unload exactly at the poll's bound,
/// and a `bootout` that reports the unload as still in progress (launchd's status 36)
/// while `$HOME/bootout.slow` exists.
pub const LAUNCHCTL_UNLOADING_AFTER: &str = concat!(
    launchctl_print_arm!(),
    r#"  bootout)
    cat "$HOME/unload.after" > "$HOME/launchd.unloading"
    if [ -f "$HOME/bootout.slow" ]; then
      echo 'Boot-out failed: 36: Operation now in progress' >&2
      exit 36
    fi
    exit 0 ;;
"#,
    launchd_bootstrap_arm!(),
    "esac\nexit 1"
);

/// A `launchctl` whose agent never unloads: `print` always finds it.
const LAUNCHCTL_NEVER_UNLOADS: &str =
    "case \"$1\" in\n  print) exit 0 ;;\n  bootout) exit 0 ;;\nesac\nexit 1";

/// The head of `STALE_CONFIG` through its `[interfaces]` line, so a row can swap it for
/// `SERVES_COYOTE` and keep the stale config's interfaces. It must stay an exact prefix
/// of `STALE_CONFIG`; `ConfigText::render` panics when it is not found.
const STALE_HEAD: &str = "[reticulum]\n  enable_transport = no\n  share_instance = Yes\n\n[logging]\n  loglevel = 4\n\n[interfaces]\n";

const NO_LISTENER: &str = concat!(
    "Your mesh service config at {config} has no [[Coyote Sessions]] stanza on 127.0.0.1:4242,",
    would_not_serve_tail!()
);

const TRANSPORT_OFF: &str = concat!(
    "Your mesh service config at {config} has enable_transport off,",
    would_not_serve_tail!()
);

const UNIX_OS: &str = "answers `uname -s` with a Unix OS; the ps1 runs on Windows only";
const SH_STAND_INS_FOR_UNIX_CONFIG_DIR: &str = concat!(
    sh_stand_ins!(),
    ", a `uname -s` that answers a Unix OS among them, and expects that OS's default coyote config dir; the ps1 runs on Windows only, where that default is %APPDATA%\\coyote"
);
const SH_STAND_INS: &str = sh_stand_ins!();
const SH_SEEDS: &str = "seeds POSIX sh scripts as the rnsd and the venv python the run calls";
const UNIT_OR_PLIST: &str =
    "checks the systemd unit or launchd plist; the ps1 registers a Scheduled Task instead";
const BINDER: &str = "PowerShell's parameter binder rejects this before the script runs";

/// One scenario. Every field is plain data with no Unix-only type, so the table builds
/// on every platform.
pub struct RelayCase {
    /// The `#[test]` fn that runs this row.
    pub test: &'static str,
    /// Unique across the table, and the label of the row's HOME, so kebab-case unless
    /// the row needs a HOME whose path holds a space.
    pub name: &'static str,
    /// The Reticulum config written at `seed_at` before the run.
    pub seed_config: Option<ConfigText>,
    /// Where the config is seeded; `{config}` names this path even when nothing is seeded.
    pub seed_at: ConfigAt,
    /// Further files written before the run, as (HOME-relative path, contents).
    pub seed_files: &'static [(&'static str, &'static str)],
    /// Like `seed_files`, written executable (0755). The content carries its own `#!`
    /// line and any logging of its calls, unlike a `Fake` body, which `Tools::fake` wraps
    /// in both.
    pub seed_scripts: &'static [(&'static str, &'static str)],
    /// Symlinks made before the run, after the files, as (HOME-relative link, target).
    pub seed_links: &'static [(&'static str, &'static str)],
    /// Seed a stand-in `rnsd` in the HOME's `bin`, so the script reuses it.
    pub seed_rnsd: bool,
    pub tools: ToolPath,
    /// Host tools linked into the HOME's `tools` by name; the run fails when one is not
    /// on the test process's PATH. For a row that builds its own PATH through `env`.
    pub host_tool_links: &'static [&'static str],
    /// HOME-relative dirs put on PATH after the `ToolPath::Only` tools.
    pub path_after_tools: &'static [&'static str],
    /// Set for the run, after the HOME, XDG and BIN_DIR variables.
    pub env: &'static [(&'static str, &'static str)],
    pub env_remove: &'static [&'static str],
    /// Earlier runs in the same HOME, each of which must exit 0.
    pub before: &'static [&'static [&'static str]],
    /// An earlier run may instead exit 3 the way `readiness_may_time_out` allows.
    pub before_may_time_out: bool,
    /// Pieces every earlier run's stdout must hold. They describe the earlier runs, so
    /// they do not count as an expectation of the row's own run.
    pub before_stdout_substrings: &'static [&'static str],
    pub flags_sh: &'static [&'static str],
    /// The PowerShell spelling of `flags_sh`.
    pub flags_ps1: Ps1Flags,
    /// Where the ps1 run's outcome differs from the expectations below; `None` holds it
    /// to them as they stand.
    pub ps1: Option<Ps1Expect>,
    /// When the tests run as root, pass the flag that allows it.
    pub allow_root_when_root: bool,
    pub exit: i32,
    /// The run may instead exit 3 because nothing opened 127.0.0.1:4242 within the 1 s
    /// the row's `COYOTE_MESH_READY_TIMEOUT` allows: whether 4242 answers depends on the
    /// host, and the step under test is decided before the wait.
    pub readiness_may_time_out: bool,
    pub stdout_substrings: &'static [&'static str],
    pub stdout_absent: &'static [&'static str],
    /// (needle, how many times stdout holds it).
    pub stdout_counts: &'static [(&'static str, usize)],
    /// Pieces stdout must end with, joined; empty leaves the end unchecked.
    pub stdout_tail: &'static [&'static str],
    pub stdout_empty: bool,
    pub stderr_substrings: &'static [&'static str],
    pub stderr_absent: &'static [&'static str],
    pub stderr_equals: Option<&'static str>,
    pub stderr_empty: bool,
    /// HOME-relative files whose bytes and modification time the run (after `before`)
    /// must leave alone.
    pub unchanged_files: &'static [&'static str],
    /// HOME-relative paths that must not exist after the run.
    pub absent_paths: &'static [&'static str],
    pub entries: Entries,
}

impl RelayCase {
    /// Whether the row states anything about stdout, stderr or the HOME beyond the exit
    /// code.
    pub fn states_an_outcome(&self) -> bool {
        !self.stdout_substrings.is_empty()
            || !self.stdout_absent.is_empty()
            || !self.stdout_counts.is_empty()
            || !self.stdout_tail.is_empty()
            || self.stdout_empty
            || !self.stderr_substrings.is_empty()
            || !self.stderr_absent.is_empty()
            || self.stderr_equals.is_some()
            || self.stderr_empty
            || !self.unchanged_files.is_empty()
            || !self.absent_paths.is_empty()
            || !matches!(self.entries, Entries::Unchecked)
    }
}

/// The rows that state nothing beyond the exit code because every check of their
/// outcome lives in the body of the test that runs them.
pub const RESIDUAL_CHECK_ROWS: &[&str] = &[
    "heartbeat-comment",
    "heartbeat-comment-dry",
    "relay",
    "relay-replaced",
    "firewall-linux",
    "remote-listener",
];

/// A config text: `base`, each `(from, to)` in `edits` replaced everywhere in turn, then
/// `append` added. Rendering panics on an edit whose `from` is not in the text, so a
/// drifted edit cannot seed the unedited config.
#[derive(Clone, Copy)]
pub struct ConfigText {
    pub base: &'static str,
    pub edits: &'static [(&'static str, &'static str)],
    pub append: &'static str,
}

impl ConfigText {
    pub fn render(&self) -> String {
        let mut text = self.base.to_string();
        for (from, to) in self.edits {
            assert!(
                text.contains(from),
                "config edit {from:?} matches nothing in {text:?}"
            );
            text = text.replace(from, to);
        }
        text.push_str(self.append);
        text
    }
}

#[derive(Clone, Copy)]
pub enum ConfigAt {
    /// `~/.reticulum/config`.
    UserHome,
    /// `~/.config/reticulum/config`, which rnsd prefers when it exists.
    UserConfig,
    /// A stand-in for `/etc/reticulum/config` inside the HOME; the row points the script
    /// at its directory through `COYOTE_MESH_ETC_RETICULUM`.
    System,
}

impl ConfigAt {
    /// The HOME-relative path, `/`-separated.
    pub fn relative(self) -> &'static str {
        match self {
            ConfigAt::UserHome => ".reticulum/config",
            ConfigAt::UserConfig => ".config/reticulum/config",
            ConfigAt::System => "etc-reticulum/config",
        }
    }
}

/// The PATH the run sees.
#[derive(Clone, Copy)]
pub enum ToolPath {
    /// The test process's own PATH.
    Inherited,
    /// A shim dir whose `uname -s` answers `os` and whose `launchctl` reports nothing
    /// loaded, ahead of the test process's PATH.
    Shimmed { os: &'static str },
    /// Only the coreutils the script needs, a `uname -s` answering `os` when given, and
    /// stand-ins that log each call to `<home>/calls.log` (created empty before the run).
    Only {
        os: Option<&'static str>,
        fakes: &'static [Fake],
    },
}

/// A stand-in tool: a POSIX sh script that logs its call, then runs `body`.
#[derive(Clone, Copy)]
pub struct Fake {
    pub name: &'static str,
    pub body: &'static str,
}

/// The PowerShell spelling of `flags_sh`, or why the row has none.
#[derive(Clone, Copy)]
pub enum Ps1Flags {
    Mapped(&'static [&'static str]),
    NotSupported { reason: &'static str },
}

/// What the ps1 says where the bash script says something else. A swap `(bash, ps1)`
/// replaces every expected piece equal to `bash` with `ps1`; the pwsh executor panics on
/// a swap whose `bash` piece the row does not expect, so a drifted swap cannot pass.
/// `before_stdout_substrings` takes no swaps, so its needles use wording both scripts
/// print.
#[derive(Clone, Copy)]
pub struct Ps1Expect {
    /// The ps1's exit code, where it is not `exit`.
    pub exit: Option<i32>,
    /// Swaps in the stdout pieces: substrings, absent, counted and tail.
    pub stdout_swaps: &'static [(&'static str, &'static str)],
    /// Swaps in the stderr pieces: substrings, absent and the whole of `stderr_equals`.
    pub stderr_swaps: &'static [(&'static str, &'static str)],
}

/// What the HOME holds after the run.
#[derive(Clone, Copy)]
pub enum Entries {
    Unchecked,
    /// Exactly these HOME-relative entries, sorted.
    Exactly(&'static [&'static str]),
    /// The same entries as just before the run.
    Unchanged,
}

/// A row that seeds nothing, passes no flags and expects exit 0; rows fill in the rest
/// and take these defaults with `..BLANK`.
pub const BLANK: RelayCase = RelayCase {
    test: "",
    name: "",
    seed_config: None,
    seed_at: ConfigAt::UserHome,
    seed_files: &[],
    seed_scripts: &[],
    seed_links: &[],
    seed_rnsd: false,
    tools: ToolPath::Inherited,
    host_tool_links: &[],
    path_after_tools: &[],
    env: &[],
    env_remove: &[],
    before: &[],
    before_may_time_out: false,
    before_stdout_substrings: &[],
    flags_sh: &[],
    flags_ps1: Ps1Flags::Mapped(&[]),
    ps1: None,
    allow_root_when_root: true,
    exit: 0,
    readiness_may_time_out: false,
    stdout_substrings: &[],
    stdout_absent: &[],
    stdout_counts: &[],
    stdout_tail: &[],
    stdout_empty: false,
    stderr_substrings: &[],
    stderr_absent: &[],
    stderr_equals: None,
    stderr_empty: false,
    unchanged_files: &[],
    absent_paths: &[],
    entries: Entries::Unchecked,
};

const SERVES: ConfigText = ConfigText {
    base: SERVES_COYOTE,
    edits: &[],
    append: "",
};

const NOT_ON_WINDOWS: Ps1Flags = Ps1Flags::NotSupported { reason: UNIX_OS };

const STALE_FAKES: &[Fake] = &[
    Fake {
        name: "systemctl",
        body: "exit 0",
    },
    Fake {
        name: "journalctl",
        body: "exit 0",
    },
    Fake {
        name: "launchctl",
        body: "exit 1",
    },
];

const SYSTEMCTL_UP: &[Fake] = &[Fake {
    name: "systemctl",
    body: "exit 0",
}];

const PYTHON3_OK: &[Fake] = &[Fake {
    name: "python3",
    body: "exit 0",
}];

const PLIST: &str = "Library/LaunchAgents/com.coyote.rnsd.plist";
const STALE_PLIST: &str = "<plist>stale</plist>\n";
const UNIT: &str = ".config/systemd/user/coyote-rnsd.service";
const STALE_UNIT: &str = "[Unit]\nDescription=stale\n";
const RNS_VENV: &str = ".config/coyote/mesh/rns-venv";
const RC_FILES: &[&str] = &[".bashrc", ".profile", ".zshrc", ".bash_profile"];
const READY_WITHIN_1S: &[(&str, &str)] = &[("COYOTE_MESH_READY_TIMEOUT", "1")];
const OLDER_RNSD: &str = "#!/bin/sh\necho 'rnsd 1.3.5'\n";
/// A python whose version probe fails the way a 3.8 interpreter does.
const PYTHON_TOO_OLD: &str = "#!/bin/sh\ncase \"$*\" in *version_info*) exit 1;; esac\nexit 0\n";
const NOT_FOR_PS1_STAND_INS: Ps1Flags = Ps1Flags::NotSupported {
    reason: SH_STAND_INS,
};

/// A `python3` that passes the version probe, creates a venv on `-m venv` and drops an
/// `rnsd` into it on `-m pip install`. The copy placed at `<venv>/bin/python` serves the
/// pip step, so the body keys on the subcommand, never on which copy is running.
const PYTHON3_MAKING_A_VENV: &str = r#"case "$1 $2" in
  "-c "*) exit 0 ;;
  "-m venv") d="$3"; mkdir -p "$d/bin"; cp "$0" "$d/bin/python"; chmod 755 "$d/bin/python"; exit 0 ;;
  "-m pip") printf '#!/bin/sh\necho rnsd 9.9.9\n' > "$(dirname "$0")/rnsd"; chmod 755 "$(dirname "$0")/rnsd"; exit 0 ;;
esac
exit 1"#;

/// A `pipx` whose `install` puts an rnsd in `~/.local/bin`, the dir its `environment`
/// names.
const PIPX_INSTALLING: &str = r#"case "$1" in
  environment) echo "{home}/.local/bin"; exit 0 ;;
  install) mkdir -p "{home}/.local/bin"; printf '#!/bin/sh\necho rnsd 1.6.2\n' > "{home}/.local/bin/rnsd"; chmod 755 "{home}/.local/bin/rnsd"; exit 0 ;;
esac
exit 1"#;

/// A `uv` whose tool tree holds the 1.3.5 rnsd `UV_OWNED` seeds and whose `tool install`
/// bumps it to 1.6.2.
const UV_OWNING_AN_OLDER_RNSD: &str = r#"case "$1 $2" in
  "tool install") printf '#!/bin/sh\necho rnsd 1.6.2\n' > "{home}/.local/share/uv/tools/rns/bin/rnsd"; exit 0 ;;
  "tool list") echo 'rns v1.3.5'; exit 0 ;;
  "tool dir") echo "{home}/.local/bin"; exit 0 ;;
esac
exit 1"#;

/// A `pipx` whose `list` names the 1.3.5 rnsd `PIPX_OWNED` seeds and whose
/// `install --force` bumps it to 1.6.2.
const PIPX_OWNING_AN_OLDER_RNSD: &str = r#"case "$1 $2" in
  "install --force") printf '#!/bin/sh\necho rnsd 1.6.2\n' > "{home}/.local/share/pipx/venvs/rns/bin/rnsd"; exit 0 ;;
  "list ") echo '   package rns 1.3.5, installed using Python 3.12.3'; echo '    - rnsd'; exit 0 ;;
  "environment --value") echo "{home}/.local/bin"; exit 0 ;;
esac
exit 1"#;

/// The venv's own `python`, which logs its call and whose `-m pip install` bumps the
/// venv's 1.3.5 rnsd to 1.6.2.
const VENV_PYTHON_UPGRADING: &str = r#"#!/bin/sh
printf '%s\n' "python $*" >> "{home}/calls.log"
case "$1 $2 $3" in
  "-m pip install") printf '#!/bin/sh\necho rnsd 1.6.2\n' > "{home}/.config/coyote/mesh/rns-venv/bin/rnsd"; exit 0 ;;
esac
exit 1
"#;

const UV_OWNED_FAKES: &[Fake] = &[Fake {
    name: "uv",
    body: UV_OWNING_AN_OLDER_RNSD,
}];

const PIPX_OWNED_FAKES: &[Fake] = &[Fake {
    name: "pipx",
    body: PIPX_OWNING_AN_OLDER_RNSD,
}];

const SYSTEMCTL_WITHOUT_A_BUS: &[Fake] = &[Fake {
    name: "systemctl",
    body: "exit 1",
}];

const LAUNCHD_LIKE_FAKES: &[Fake] = &[Fake {
    name: "launchctl",
    body: LAUNCHCTL_LIKE_LAUNCHD,
}];

const RNSD_ON_PATH_FAKES: &[Fake] = &[
    Fake {
        name: "uv",
        body: "exit 0",
    },
    Fake {
        name: "rnsd",
        body: "echo 'rnsd 1.6.2'",
    },
];

const NEWER_RNSD_FAKES: &[Fake] = &[
    Fake {
        name: "uv",
        body: "exit 0",
    },
    Fake {
        name: "rnsd",
        body: "echo 'rnsd 1.7.0'",
    },
];

const DRY_RUN_PLAN: &str = "the_dry_run_prints_the_whole_plan_and_creates_nothing";
pub const HEARTBEAT: &str =
    "the_written_config_carries_the_heartbeat_comment_and_leaves_the_announce_rate_alone";
const EXISTING: &str =
    "an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener";
const CANNOT_SERVE: &str =
    "a_config_that_cannot_serve_coyote_stops_with_exit_2_before_any_service_step";
const ONE_GAP: &str = "a_config_missing_one_of_the_listener_or_transport_names_only_that_gap";
const SERVES_VARIANTS: &str =
    "a_config_rnsd_reads_as_the_same_listener_and_transport_serves_coyote";
const PUBLIC_DIALS: &str =
    "a_config_that_serves_coyote_proceeds_and_counts_the_public_nodes_it_dials";
const RELAY_FOREIGN: &str =
    "relay_on_a_foreign_config_writes_nothing_and_names_the_path_and_the_restart";
const USAGE: &str = "usage_errors_exit_1_on_stderr_and_touch_nothing_while_help_exits_0";
const REUSE: &str = "a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only";
pub const RELAY_LANDS: &str =
    "a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around";
const BIN_DIR: &str =
    "the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd";
const NO_PYTHON: &str =
    "without_uv_pipx_or_a_new_enough_python_it_exits_2_before_touching_the_home";
const LAUNCHD_DRY: &str =
    "a_darwin_dry_run_plans_a_launch_agent_logging_to_the_library_and_writes_nothing";
const ROOT: &str = "root_is_a_usage_error_unless_allowed";
const PLIST_PARSES: &str = "the_darwin_plist_parses_and_carries_the_launch_agent_contract";
const UNSUPPORTED_OS: &str = "an_unsupported_os_exits_2_on_stderr_and_writes_nothing";
const VENV_DIR: &str = "the_venv_follows_coyote_config_dir_then_xdg_then_the_per_os_default";
const STALE_LAUNCHD_DRY: &str =
    "a_darwin_dry_run_over_a_stale_plist_and_a_loaded_agent_announces_the_reload";
const NEVER_UNLOADS: &str =
    "a_darwin_reload_whose_agent_never_unloads_exits_3_without_bootstrapping";
const BOOTSTRAP_FAILS: &str =
    "a_darwin_bootstrap_that_fails_after_the_unload_exits_3_with_the_manual_remedy";
const AWKWARD: &str = "awkward_bin_dir_characters_survive_the_unit_and_the_plist";
const FIREWALL: &str = "the_firewall_warning_follows_an_enabled_autointerface_and_the_os";
const XDG_CONFIG: &str =
    "a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it";
const ETC_CONFIG: &str = "a_system_config_under_etc_reticulum_is_print_only_and_skips_the_service";
const SHARED_KEYS: &str = "the_shared_instance_keys_land_in_the_reticulum_section";
const REMOTE_LISTENER: &str = "a_listener_advertised_to_other_hosts_is_not_bound_to_loopback_only";
const LINUX_DRY: &str =
    "the_linux_dry_run_plans_a_user_unit_with_the_absolute_rnsd_and_writes_nothing";
const VENV: &str = "without_uv_or_pipx_a_venv_lands_under_the_config_dir_behind_an_exec_shim";
const PIPX: &str =
    "pipx_is_the_second_rung_its_ensurepath_is_only_printed_and_a_failing_uv_exits_2";
const NO_BUS: &str =
    "without_a_user_bus_the_unit_is_written_the_enable_command_printed_and_nothing_waited_for";
const RNSD_ON_PATH: &str = "an_rnsd_on_path_is_linked_into_bin_dir_and_no_installer_runs";
const STALE_UNIT_DRY: &str =
    "a_linux_dry_run_over_a_stale_unit_and_an_active_service_announces_the_restart";
const STALE_INACTIVE: &str = "a_stale_unit_whose_service_is_inactive_is_enabled_and_not_restarted";
const RESTART_FAILS: &str =
    "a_restart_that_fails_after_the_daemon_reload_exits_3_with_the_manual_remedy";
const STALE_UNLOADED: &str =
    "a_darwin_stale_plist_whose_agent_is_not_loaded_is_bootstrapped_without_a_bootout";
const BOOTOUT_IN_PROGRESS: &str =
    "a_darwin_bootout_that_reports_the_unload_still_in_progress_does_not_abort_the_reload";
const LAUNCHD_DRY_UNCHANGED: &str =
    "a_darwin_dry_run_over_a_loaded_agent_with_an_unchanged_plist_plans_no_reload";
const SPACE: &str =
    "a_home_with_a_space_reloads_the_changed_plist_as_one_argument_and_quotes_it_in_the_plan";
const UV_UPGRADE: &str = "an_older_rnsd_owned_by_uv_is_upgraded_through_uv_and_keep_rnsd_skips_it";
const PIPX_UPGRADE: &str =
    "an_older_rnsd_owned_by_pipx_is_upgraded_through_pipx_and_keep_rnsd_skips_it";
const VENV_UPGRADE: &str =
    "an_older_rnsd_behind_the_scripts_own_venv_shim_is_upgraded_through_pip_and_keep_rnsd_skips_it";
const UNKNOWN_OWNER: &str =
    "an_older_rnsd_of_unknown_owner_is_kept_with_a_warning_and_a_newer_one_earns_one_line";

const STALE_CONFIG_ROW: RelayCase = RelayCase {
    test: CANNOT_SERVE,
    seed_rnsd: true,
    seed_config: Some(ConfigText {
        base: STALE_CONFIG,
        edits: &[],
        append: "",
    }),
    seed_at: ConfigAt::UserConfig,
    flags_ps1: NOT_ON_WINDOWS,
    exit: 2,
    stderr_equals: Some(concat!(
        "[coyote-mesh] Error: Your mesh service config at {config} has no [[Coyote Sessions]] stanza on 127.0.0.1:4242 and enable_transport is off,",
        would_not_serve_tail!(),
        "\n"
    )),
    stdout_substrings: &[
        "{config} already exists, not touched",
        "[[Coyote Sessions]]",
        "enable_transport = True",
    ],
    stdout_counts: &[(PUBLIC_DIALS_NOTE, 1)],
    stdout_absent: &[
        "Waiting for the mesh service",
        "the mesh service did not open",
        "does not name the config file",
        "does not set enable_transport",
        "Would write",
        "Next:",
    ],
    absent_paths: &[".config/systemd", "Library"],
    unchanged_files: &[".config/reticulum/config"],
    ..BLANK
};

const ONE_GAP_ROW: RelayCase = RelayCase {
    test: ONE_GAP,
    seed_rnsd: true,
    flags_sh: &["--no-service"],
    flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
    exit: 2,
    stderr_absent: &[" and enable_transport is off"],
    stdout_absent: &["Note: this config also connects to"],
    unchanged_files: &[".reticulum/config"],
    ..BLANK
};

const SERVES_VARIANT_ROW: RelayCase = RelayCase {
    test: SERVES_VARIANTS,
    seed_rnsd: true,
    flags_sh: &["--no-service"],
    flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
    stdout_substrings: &["Next: start coyote and run `.mesh on`"],
    unchanged_files: &[".reticulum/config"],
    ..BLANK
};

const RELAY_FOREIGN_ROW: RelayCase = RelayCase {
    test: RELAY_FOREIGN,
    seed_rnsd: true,
    seed_config: Some(SERVES),
    flags_sh: &["--no-service", "--relay", "192.168.0.84:4244"],
    flags_ps1: NOT_ON_WINDOWS,
    stdout_substrings: &["target_host = 192.168.0.84", "[[Team Relay]]"],
    stdout_absent: &["Next: start coyote", "Added [[Team Relay]]"],
    unchanged_files: &[".reticulum/config"],
    ..BLANK
};

const USAGE_ROW: RelayCase = RelayCase {
    test: USAGE,
    exit: 1,
    stderr_substrings: &["[coyote-mesh] Error:"],
    stdout_empty: true,
    entries: Entries::Exactly(&[]),
    ..BLANK
};

const BIN_DIR_ROW: RelayCase = RelayCase {
    test: BIN_DIR,
    entries: Entries::Exactly(&[]),
    ..BLANK
};

const VENV_DIR_ROW: RelayCase = RelayCase {
    test: VENV_DIR,
    flags_sh: &["--no-service", "--dry-run"],
    flags_ps1: Ps1Flags::NotSupported {
        reason: SH_STAND_INS,
    },
    absent_paths: &[".config", "Library"],
    ..BLANK
};

const FIREWALL_ROW: RelayCase = RelayCase {
    test: FIREWALL,
    seed_rnsd: true,
    seed_config: Some(ConfigText {
        append: "  [[LAN]]\n    type = AutoInterface\n    enabled = Yes\n",
        ..SERVES
    }),
    flags_sh: &["--no-service"],
    flags_ps1: NOT_ON_WINDOWS,
    ..BLANK
};

const XDG_CONFIG_ROW: RelayCase = RelayCase {
    test: XDG_CONFIG,
    seed_rnsd: true,
    seed_config: Some(SERVES),
    seed_at: ConfigAt::UserConfig,
    flags_sh: &["--dry-run"],
    flags_ps1: Ps1Flags::NotSupported {
        reason: UNIT_OR_PLIST,
    },
    absent_paths: &[".reticulum"],
    ..BLANK
};

const NO_SERVICE: &[&str] = &["--no-service"];
const NO_SERVICE_DRY_RUN: &[&str] = &["--no-service", "--dry-run"];
const VENV_DRY_RUN: &[&str] = &["--no-service", "--dry-run", "--version", "0.9.6"];
const VENV_INSTALL: &[&str] = &["--no-service", "--version", "0.9.6"];

const VENV_ROW: RelayCase = RelayCase {
    test: VENV,
    tools: ToolPath::Only {
        os: None,
        fakes: &[Fake {
            name: "python3",
            body: PYTHON3_MAKING_A_VENV,
        }],
    },
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

const PIPX_ROW: RelayCase = RelayCase {
    test: PIPX,
    tools: ToolPath::Only {
        os: None,
        fakes: &[Fake {
            name: "pipx",
            body: PIPX_INSTALLING,
        }],
    },
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

const UV_FAILS_ROW: RelayCase = RelayCase {
    test: PIPX,
    tools: ToolPath::Only {
        os: None,
        fakes: &[
            Fake {
                name: "pipx",
                body: "exit 1",
            },
            Fake {
                name: "uv",
                body: "exit 1",
            },
        ],
    },
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

const NO_BUS_ROW: RelayCase = RelayCase {
    test: NO_BUS,
    seed_rnsd: true,
    tools: ToolPath::Only {
        os: Some("Linux"),
        fakes: SYSTEMCTL_WITHOUT_A_BUS,
    },
    flags_ps1: NOT_ON_WINDOWS,
    ..BLANK
};

const RNSD_ON_PATH_ROW: RelayCase = RelayCase {
    test: RNSD_ON_PATH,
    tools: ToolPath::Only {
        os: None,
        fakes: RNSD_ON_PATH_FAKES,
    },
    flags_sh: NO_SERVICE,
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

const STALE_UNIT_ROW: RelayCase = RelayCase {
    seed_rnsd: true,
    seed_files: &[(UNIT, STALE_UNIT)],
    flags_ps1: NOT_ON_WINDOWS,
    ..BLANK
};

const STALE_INACTIVE_ROW: RelayCase = RelayCase {
    test: STALE_INACTIVE,
    tools: ToolPath::Only {
        os: Some("Linux"),
        fakes: &[Fake {
            name: "systemctl",
            body: "case \"$*\" in *is-active*) exit 3 ;; esac\nexit 0",
        }],
    },
    ..STALE_UNIT_ROW
};

const SPACE_ROW: RelayCase = RelayCase {
    test: SPACE,
    seed_rnsd: true,
    seed_files: &[(PLIST, STALE_PLIST), ("launchd.loaded", "old\n")],
    tools: ToolPath::Only {
        os: Some("Darwin"),
        fakes: LAUNCHD_LIKE_FAKES,
    },
    flags_ps1: NOT_ON_WINDOWS,
    ..BLANK
};

/// A 1.3.5 rnsd under uv's tool tree, linked from `~/.local/bin`, which is on PATH.
const UV_OWNED: RelayCase = RelayCase {
    test: UV_UPGRADE,
    seed_scripts: &[(".local/share/uv/tools/rns/bin/rnsd", OLDER_RNSD)],
    seed_links: &[(
        ".local/bin/rnsd",
        "{home}/.local/share/uv/tools/rns/bin/rnsd",
    )],
    tools: ToolPath::Only {
        os: None,
        fakes: UV_OWNED_FAKES,
    },
    path_after_tools: &[".local/bin"],
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

/// A 1.3.5 rnsd under pipx's venv tree, linked from `~/.local/bin`, which is on PATH.
const PIPX_OWNED: RelayCase = RelayCase {
    test: PIPX_UPGRADE,
    seed_scripts: &[(".local/share/pipx/venvs/rns/bin/rnsd", OLDER_RNSD)],
    seed_links: &[(
        ".local/bin/rnsd",
        "{home}/.local/share/pipx/venvs/rns/bin/rnsd",
    )],
    tools: ToolPath::Only {
        os: None,
        fakes: PIPX_OWNED_FAKES,
    },
    path_after_tools: &[".local/bin"],
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

/// A 1.3.5 rnsd in the script's own venv behind `BIN_DIR/rnsd` written exactly as
/// `write_shim` writes it. PATH carries neither uv nor pipx, so only the shim can name
/// the owner.
const VENV_OWNED: RelayCase = RelayCase {
    test: VENV_UPGRADE,
    seed_scripts: &[
        (".config/coyote/mesh/rns-venv/bin/rnsd", OLDER_RNSD),
        (
            ".config/coyote/mesh/rns-venv/bin/python",
            VENV_PYTHON_UPGRADING,
        ),
        (
            "bin/rnsd",
            "#!/bin/sh\nexec \"{home}/.config/coyote/mesh/rns-venv/bin/rnsd\" \"$@\"\n",
        ),
    ],
    tools: ToolPath::Only {
        os: None,
        fakes: &[],
    },
    flags_ps1: Ps1Flags::NotSupported { reason: SH_SEEDS },
    ..BLANK
};

const UNKNOWN_OWNER_ROW: RelayCase = RelayCase {
    test: UNKNOWN_OWNER,
    flags_ps1: NOT_FOR_PS1_STAND_INS,
    ..BLANK
};

pub const CASES: &[RelayCase] = &[
    RelayCase {
        test: DRY_RUN_PLAN,
        name: "dry-run",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        ps1: Some(Ps1Expect {
            exit: None,
            stdout_swaps: &[(
                "Service: skipped (--no-service)",
                "Service: skipped (-NoService)",
            )],
            stderr_swaps: &[],
        }),
        stderr_empty: true,
        stdout_substrings: &[
            "[reticulum]",
            "enable_transport = True",
            "[logging]",
            "loglevel = 4",
            "share_instance = Yes",
            "shared_instance_port = 37428",
            "instance_name = default",
            "[[Coyote Local]]",
            "type = AutoInterface",
            "[[Coyote Sessions]]",
            "type = TCPServerInterface",
            "listen_ip = 127.0.0.1",
            "listen_port = 4242",
            "ingress_control = No",
            "Service: skipped (--no-service)",
            "Firewall:",
            "Matching coyote config: nothing to add; Coyote uses this mesh service by default (set mesh.rnsd only for a non-default mesh service or port).",
            ".mesh on",
        ],
        stdout_absent: &["[[Team Relay]]"],
        entries: Entries::Exactly(&[]),
        ..BLANK
    },
    RelayCase {
        test: DRY_RUN_PLAN,
        name: "dry-run-relay",
        flags_sh: &["--no-service", "--dry-run", "--relay", "relay.example:4242"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "relay.example:4242"]),
        stdout_substrings: &[
            "[[Team Relay]]",
            "type = TCPClientInterface",
            "target_host = relay.example",
            "target_port = 4242",
        ],
        entries: Entries::Exactly(&[]),
        ..BLANK
    },
    RelayCase {
        test: HEARTBEAT,
        name: "heartbeat-comment",
        seed_rnsd: true,
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        ..BLANK
    },
    RelayCase {
        test: HEARTBEAT,
        name: "heartbeat-comment-dry",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        ..BLANK
    },
    RelayCase {
        test: EXISTING,
        name: "existing-shared-keys",
        seed_rnsd: true,
        seed_config: Some(ConfigText {
            base: "[reticulum]\nenable_transport = True\n\n[interfaces]\n",
            edits: &[],
            append: "",
        }),
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        exit: 2,
        stderr_substrings: &[NO_LISTENER],
        stdout_substrings: &["already exists, not touched"],
        unchanged_files: &[".reticulum/config"],
        ..BLANK
    },
    RelayCase {
        name: "stale-config-linux",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: STALE_FAKES,
        },
        ..STALE_CONFIG_ROW
    },
    RelayCase {
        name: "stale-config-linux-dry-run",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: STALE_FAKES,
        },
        flags_sh: &["--dry-run"],
        ..STALE_CONFIG_ROW
    },
    RelayCase {
        name: "stale-config-darwin",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: STALE_FAKES,
        },
        ..STALE_CONFIG_ROW
    },
    RelayCase {
        name: "stale-config-darwin-dry-run",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: STALE_FAKES,
        },
        flags_sh: &["--dry-run"],
        ..STALE_CONFIG_ROW
    },
    RelayCase {
        name: "stale-one-gap-transport-off",
        seed_config: Some(ConfigText {
            edits: &[("enable_transport = True", "enable_transport = False")],
            ..SERVES
        }),
        stderr_substrings: &[TRANSPORT_OFF],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-other-port",
        seed_config: Some(ConfigText {
            edits: &[("listen_port = 4242", "listen_port = 4965")],
            ..SERVES
        }),
        stderr_substrings: &[NO_LISTENER],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-switched-off",
        seed_config: Some(ConfigText {
            edits: &[("enabled = Yes", "enabled = No")],
            ..SERVES
        }),
        stderr_substrings: &[NO_LISTENER],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-never-switched-on",
        seed_config: Some(ConfigText {
            edits: &[("    enabled = Yes\n", "")],
            ..SERVES
        }),
        stderr_substrings: &[NO_LISTENER],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-lan-address",
        seed_config: Some(ConfigText {
            edits: &[("listen_ip = 127.0.0.1", "listen_ip = 192.168.1.5")],
            ..SERVES
        }),
        stderr_substrings: &[NO_LISTENER],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-device",
        seed_config: Some(ConfigText {
            edits: &[("listen_ip = 127.0.0.1", "device = eth0")],
            ..SERVES
        }),
        stderr_substrings: &[NO_LISTENER],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-transport-under-logging",
        seed_config: Some(ConfigText {
            edits: &[(
                "enable_transport = True",
                "share_instance = Yes\n\n[logging]\nenable_transport = True",
            )],
            ..SERVES
        }),
        stderr_substrings: &[TRANSPORT_OFF],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "stale-one-gap-transport-under-an-interface",
        seed_config: Some(ConfigText {
            edits: &[("enable_transport = True\n", "")],
            append: "    enable_transport = True\n",
            ..SERVES
        }),
        stderr_substrings: &[TRANSPORT_OFF],
        ..ONE_GAP_ROW
    },
    RelayCase {
        name: "serves-variant-port",
        seed_config: Some(ConfigText {
            edits: &[("listen_port = 4242", "port = 4242")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-port-beats-listen-port",
        seed_config: Some(ConfigText {
            edits: &[("listen_port = 4242", "listen_port = 4965\n    port = 4242")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-transport-on",
        seed_config: Some(ConfigText {
            edits: &[("enable_transport = True", "enable_transport = On")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-transport-1",
        seed_config: Some(ConfigText {
            edits: &[("enable_transport = True", "enable_transport = 1 # relay")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-interface-enabled",
        seed_config: Some(ConfigText {
            edits: &[("enabled = Yes", "interface_enabled = TRUE")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-enabled-on",
        seed_config: Some(ConfigText {
            edits: &[("enabled = Yes", "enabled = on")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-any-address",
        seed_config: Some(ConfigText {
            edits: &[("listen_ip = 127.0.0.1", "listen_ip = 0.0.0.0")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        name: "serves-variant-no-listen-ip",
        seed_config: Some(ConfigText {
            edits: &[("    listen_ip = 127.0.0.1\n", "")],
            ..SERVES
        }),
        ..SERVES_VARIANT_ROW
    },
    RelayCase {
        test: PUBLIC_DIALS,
        name: "public-dials",
        seed_rnsd: true,
        seed_config: Some(ConfigText {
            base: STALE_CONFIG,
            edits: &[(STALE_HEAD, SERVES_COYOTE)],
            append: "",
        }),
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_counts: &[(PUBLIC_DIALS_NOTE, 1)],
        stdout_substrings: &["Next: start coyote and run `.mesh on`"],
        unchanged_files: &[".reticulum/config"],
        ..BLANK
    },
    RelayCase {
        test: PUBLIC_DIALS,
        name: "public-dials-one",
        seed_rnsd: true,
        seed_config: Some(ConfigText {
            append: "  [[Routable]]\n    type = TCPClientInterface\n    enabled = yes\n    target_host = 203.0.113.7\n    target_port = 4242\n",
            ..SERVES
        }),
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_substrings: &[
            "Note: this config also connects to 1 public relay; they see your sessions online, with mesh.display_name when it is set.",
        ],
        ..BLANK
    },
    RelayCase {
        test: PUBLIC_DIALS,
        name: "public-dials-none",
        seed_rnsd: true,
        seed_config: Some(SERVES),
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_absent: &["Note: this config also connects to"],
        ..BLANK
    },
    RelayCase {
        name: "relay-foreign-linux",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: &[],
        },
        stdout_tail: &[
            "[coyote-mesh] Next: add the [[Team Relay]] stanza above to {config}, then systemctl --user restart coyote-rnsd\n",
            PROPAGATION_NODE_POINTER,
        ],
        ..RELAY_FOREIGN_ROW
    },
    RelayCase {
        name: "relay-foreign-darwin",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[],
        },
        stdout_tail: &[
            "[coyote-mesh] Next: add the [[Team Relay]] stanza above to {config}, then launchctl kickstart -k gui/{uid}/com.coyote.rnsd\n",
            PROPAGATION_NODE_POINTER,
        ],
        ..RELAY_FOREIGN_ROW
    },
    RelayCase {
        test: RELAY_FOREIGN,
        name: "relay-own-dry",
        seed_rnsd: true,
        before: &[&["--no-service"]],
        flags_sh: &["--no-service", "--dry-run", "--relay", "192.168.0.84:4244"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "192.168.0.84:4244"]),
        stdout_substrings: &["Would add [[Team Relay]] -> 192.168.0.84:4244 to {config}"],
        unchanged_files: &[".reticulum/config"],
        ..BLANK
    },
    RelayCase {
        name: "usage-bogus",
        flags_sh: &["--no-service", "--dry-run", "--bogus"],
        flags_ps1: Ps1Flags::NotSupported { reason: BINDER },
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-stray",
        flags_sh: &["--no-service", "--dry-run", "stray"],
        flags_ps1: Ps1Flags::NotSupported {
            reason: "PowerShell binds a bare word to a positional parameter",
        },
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-without-value",
        flags_sh: &["--no-service", "--dry-run", "--relay"],
        flags_ps1: Ps1Flags::NotSupported { reason: BINDER },
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-nonsense",
        flags_sh: &["--no-service", "--dry-run", "--relay", "nonsense"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "nonsense"]),
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-without-port",
        flags_sh: &["--no-service", "--dry-run", "--relay", "host:"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "host:"]),
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-without-host",
        flags_sh: &["--no-service", "--dry-run", "--relay", ":4242"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", ":4242"]),
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-port-too-big",
        flags_sh: &["--no-service", "--dry-run", "--relay", "host:99999"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "host:99999"]),
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-relay-port-not-a-number",
        flags_sh: &["--no-service", "--dry-run", "--relay", "host:abc"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-Relay", "host:abc"]),
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-version-without-value",
        flags_sh: &["--no-service", "--dry-run", "--version"],
        flags_ps1: Ps1Flags::NotSupported { reason: BINDER },
        ..USAGE_ROW
    },
    RelayCase {
        name: "usage-bin-dir-without-value",
        flags_sh: &["--no-service", "--dry-run", "--bin-dir"],
        flags_ps1: Ps1Flags::NotSupported { reason: BINDER },
        ..USAGE_ROW
    },
    RelayCase {
        test: USAGE,
        name: "usage-help",
        flags_sh: &["--help"],
        flags_ps1: Ps1Flags::Mapped(&["-Help"]),
        ps1: Some(Ps1Expect {
            exit: None,
            stdout_swaps: &[
                ("--relay", "-Relay"),
                ("--version", "-Version"),
                ("--bin-dir", "-BinDir"),
                ("--no-service", "-NoService"),
                ("--keep-rnsd", "-KeepRnsd"),
                ("--dry-run", "-DryRun"),
                ("--allow-root", "-AllowRoot"),
                ("--help", "-Help"),
            ],
            stderr_swaps: &[],
        }),
        stderr_empty: true,
        stdout_substrings: &[
            "--relay",
            "--version",
            "--bin-dir",
            "--no-service",
            "--keep-rnsd",
            "--dry-run",
            "--allow-root",
            "--help",
        ],
        ..BLANK
    },
    RelayCase {
        test: REUSE,
        name: "reuse",
        seed_rnsd: true,
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_substrings: &["Mesh service already installed", "Wrote {config}"],
        stdout_absent: &["Installing"],
        ..BLANK
    },
    RelayCase {
        test: REUSE,
        name: "reuse-again",
        seed_rnsd: true,
        before: &[&["--no-service"]],
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_substrings: &[
            "[coyote-mesh] {config} is the one this script wrote (already there); not touched\n",
        ],
        stdout_absent: &[
            "already exists, not touched",
            "Make sure it carries these settings and stanzas",
            "[[Coyote Sessions]]",
        ],
        unchanged_files: &[".reticulum/config"],
        ..BLANK
    },
    RelayCase {
        test: RELAY_LANDS,
        name: "relay",
        seed_rnsd: true,
        flags_sh: &["--no-service", "--relay", "relay.example:4242"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-Relay", "relay.example:4242"]),
        ..BLANK
    },
    RelayCase {
        test: RELAY_LANDS,
        name: "relay-replaced",
        seed_rnsd: true,
        before: &[&["--no-service", "--relay", "relay.example:4242"]],
        flags_sh: &["--no-service", "--relay", "other.example:5000"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-Relay", "other.example:5000"]),
        ..BLANK
    },
    RelayCase {
        test: RELAY_LANDS,
        name: "relay-existing",
        seed_rnsd: true,
        seed_config: Some(ConfigText {
            base: "custom\n",
            edits: &[],
            append: "",
        }),
        flags_sh: &["--no-service", "--relay", "relay.example:4242"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-Relay", "relay.example:4242"]),
        exit: 2,
        stdout_substrings: &["[[Team Relay]]", "[[Coyote Sessions]]"],
        unchanged_files: &[".reticulum/config"],
        ..BLANK
    },
    RelayCase {
        name: "bin-dir",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        stdout_substrings: &["BIN_DIR: {bin_dir}"],
        ..BIN_DIR_ROW
    },
    RelayCase {
        name: "bin-dir-flag",
        flags_sh: &["--no-service", "--dry-run", "--bin-dir", "{home}/elsewhere"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-BinDir", "{home}/elsewhere"]),
        stdout_substrings: &["BIN_DIR: {home}/elsewhere"],
        ..BIN_DIR_ROW
    },
    RelayCase {
        name: "bin-dir-relative",
        flags_sh: &["--no-service", "--dry-run", "--bin-dir", "./rel/bin"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun", "-BinDir", "./rel/bin"]),
        stdout_substrings: &["BIN_DIR: {repo}/rel/bin"],
        ..BIN_DIR_ROW
    },
    RelayCase {
        test: NO_PYTHON,
        name: "no-python",
        seed_scripts: &[
            ("tools/python3", PYTHON_TOO_OLD),
            ("tools/python", PYTHON_TOO_OLD),
        ],
        host_tool_links: &["uname", "id", "mktemp", "sh"],
        env: &[("PATH", "{tools}")],
        flags_sh: NO_SERVICE,
        flags_ps1: NOT_FOR_PS1_STAND_INS,
        exit: 2,
        stderr_substrings: &["python3 >= 3.9"],
        absent_paths: &[".reticulum", ".config"],
        entries: Entries::Exactly(&[
            "tools",
            "tools/id",
            "tools/mktemp",
            "tools/python",
            "tools/python3",
            "tools/sh",
            "tools/uname",
        ]),
        ..BLANK
    },
    RelayCase {
        test: LAUNCHD_DRY,
        name: "launchd",
        tools: ToolPath::Shimmed { os: "Darwin" },
        flags_sh: &["--dry-run"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "OS: darwin",
            "<key>Label</key>",
            "<string>com.coyote.rnsd</string>",
            "<string>{bin_dir}/rnsd</string>",
            "<key>RunAtLoad</key>",
            "<key>KeepAlive</key>",
            "<key>EnvironmentVariables</key>",
            "<key>PYTHONUNBUFFERED</key>",
            "<key>StandardOutPath</key>",
            "<key>StandardErrorPath</key>",
            "{home}/Library/LaunchAgents/com.coyote.rnsd.plist",
            "launchctl bootstrap gui/",
        ],
        stdout_counts: &[("<string>{home}/Library/Logs/coyote-rnsd.log</string>", 2)],
        entries: Entries::Exactly(&SHIM_ENTRIES),
        ..BLANK
    },
    RelayCase {
        test: ROOT,
        name: "root",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::NotSupported {
            reason: "needs the tests to run elevated and expects the bash `--allow-root` wording; off Windows the pwsh executor answers the ps1's Administrator check as non-admin, and on Windows the ps1 names `-AllowRoot` instead",
        },
        allow_root_when_root: false,
        exit: 1,
        stderr_substrings: &["--allow-root"],
        stdout_empty: true,
        entries: Entries::Exactly(&[]),
        ..BLANK
    },
    RelayCase {
        test: PLIST_PARSES,
        name: "plist",
        tools: ToolPath::Shimmed { os: "Darwin" },
        flags_sh: &["--dry-run"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Would run: launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
            "Logs: {home}/Library/Logs/coyote-rnsd.log",
        ],
        ..BLANK
    },
    RelayCase {
        test: UNSUPPORTED_OS,
        name: "freebsd",
        tools: ToolPath::Shimmed { os: "FreeBSD" },
        flags_sh: &["--no-service"],
        flags_ps1: NOT_ON_WINDOWS,
        exit: 2,
        stderr_substrings: &["unsupported OS 'FreeBSD'", "Linux and macOS"],
        stdout_empty: true,
        entries: Entries::Exactly(&SHIM_ENTRIES),
        ..BLANK
    },
    RelayCase {
        name: "config-dir-explicit",
        tools: ToolPath::Only {
            os: None,
            fakes: PYTHON3_OK,
        },
        env: &[("COYOTE_CONFIG_DIR", "{home}/elsewhere/coyote-config")],
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/elsewhere/coyote-config/mesh/rns-venv\" && pip install \"rns==1.6.2\"",
        ],
        ..VENV_DIR_ROW
    },
    RelayCase {
        name: "config-dir-linux-default",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: PYTHON3_OK,
        },
        env_remove: &["XDG_CONFIG_HOME"],
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/.config/coyote/mesh/rns-venv\" && pip install \"rns==1.6.2\"",
        ],
        flags_ps1: Ps1Flags::NotSupported {
            reason: SH_STAND_INS_FOR_UNIX_CONFIG_DIR,
        },
        ..VENV_DIR_ROW
    },
    RelayCase {
        name: "config-dir-darwin-default",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: PYTHON3_OK,
        },
        env_remove: &["XDG_CONFIG_HOME"],
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/Library/Application Support/coyote/mesh/rns-venv\" && pip install \"rns==1.6.2\"",
        ],
        flags_ps1: Ps1Flags::NotSupported {
            reason: SH_STAND_INS_FOR_UNIX_CONFIG_DIR,
        },
        ..VENV_DIR_ROW
    },
    RelayCase {
        test: STALE_LAUNCHD_DRY,
        name: "stale-launchd",
        seed_rnsd: true,
        seed_files: &[(PLIST, STALE_PLIST)],
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[Fake {
                name: "launchctl",
                body: "case \"$1\" in print) exit 0 ;; esac\nexit 1",
            }],
        },
        flags_sh: &["--dry-run"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Would write {home}/Library/LaunchAgents/com.coyote.rnsd.plist:",
            "<string>com.coyote.rnsd</string>",
            "Would run: launchctl bootout gui/{uid}/com.coyote.rnsd",
            "Would wait for launchd to unload com.coyote.rnsd (up to 5 s)",
            "Would run: launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        stdout_absent: &["nothing to do", "not restarted"],
        entries: Entries::Unchanged,
        unchanged_files: &[PLIST],
        ..BLANK
    },
    RelayCase {
        test: NEVER_UNLOADS,
        name: "launchd-stuck",
        seed_rnsd: true,
        seed_files: &[(PLIST, STALE_PLIST)],
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[Fake {
                name: "launchctl",
                body: LAUNCHCTL_NEVER_UNLOADS,
            }],
        },
        flags_ps1: NOT_ON_WINDOWS,
        exit: 3,
        stderr_substrings: &[
            "launchd did not unload com.coyote.rnsd within 5 s; run: launchctl bootout gui/{uid}/com.coyote.rnsd, wait a moment, then launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        stdout_substrings: &["Restarting the mesh service agent so the new plist takes effect"],
        stdout_absent: &["Bootstrapped"],
        ..BLANK
    },
    RelayCase {
        test: BOOTSTRAP_FAILS,
        name: "launchd-bootstrap-fails",
        seed_rnsd: true,
        seed_files: &[(PLIST, STALE_PLIST), ("launchd.loaded", STALE_PLIST)],
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[Fake {
                name: "launchctl",
                body: LAUNCHCTL_WHOSE_BOOTSTRAP_FAILS_AFTER_THE_UNLOAD,
            }],
        },
        flags_ps1: NOT_ON_WINDOWS,
        exit: 3,
        stderr_substrings: &[
            "launchctl bootstrap failed and the mesh service agent is not loaded; run: launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        stderr_absent: &["did not unload"],
        stdout_substrings: &["Restarting the mesh service agent so the new plist takes effect"],
        stdout_absent: &["Bootstrapped", "The mesh service is listening"],
        absent_paths: &["launchd.loaded"],
        ..BLANK
    },
    RelayCase {
        test: AWKWARD,
        name: "awkward",
        tools: ToolPath::Shimmed { os: "Darwin" },
        flags_sh: &["--dry-run", "--bin-dir", "{home}/odd & \"bin\" <dir>"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &["<string>{home}/odd &amp; &quot;bin&quot; &lt;dir&gt;/rnsd</string>"],
        stdout_absent: &["<string>{home}/odd & \"bin\" <dir>/rnsd</string>"],
        ..BLANK
    },
    RelayCase {
        test: AWKWARD,
        name: "awkward-unit",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: &[
                Fake {
                    name: "systemctl",
                    body: "exit 0",
                },
                Fake {
                    name: "python3",
                    body: "exit 0",
                },
            ],
        },
        flags_sh: &["--dry-run", "--bin-dir", "{home}/odd & \"bin\" <dir>"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &["ExecStart=\"{home}/odd & \"bin\" <dir>/rnsd\""],
        ..BLANK
    },
    RelayCase {
        name: "firewall-disabled-autointerface",
        seed_config: Some(ConfigText {
            base: "[reticulum]\nenable_transport = True\n[interfaces]\n  [[LAN]]\n    type = AutoInterface\n    enabled = No\n  [[Loop]]\n    type = TCPServerInterface\n    enabled = Yes\n    listen_port = 4242\n",
            edits: &[],
            append: "",
        }),
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: &[],
        },
        stdout_absent: &["Firewall:"],
        ..FIREWALL_ROW
    },
    RelayCase {
        name: "firewall-linux",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: &[],
        },
        ..FIREWALL_ROW
    },
    RelayCase {
        name: "firewall-darwin",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[],
        },
        stdout_substrings: &["macOS will ask whether python/rnsd may accept incoming connections"],
        ..FIREWALL_ROW
    },
    RelayCase {
        name: "xdg-config",
        flags_sh: &["--no-service"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        stdout_substrings: &[
            "Config dir: the mesh service reads {home}/.config/reticulum because it already holds a config",
            "{config} already exists, not touched",
            "[[Coyote Sessions]]",
            "[[Coyote Local]]",
        ],
        unchanged_files: &[".config/reticulum/config"],
        ..XDG_CONFIG_ROW
    },
    RelayCase {
        name: "xdg-config-unit",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: SYSTEMCTL_UP,
        },
        stdout_substrings: &["ExecStart=\"{bin_dir}/rnsd\" --config \"{home}/.config/reticulum\""],
        ..XDG_CONFIG_ROW
    },
    RelayCase {
        name: "xdg-config-plist",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[
                Fake {
                    name: "systemctl",
                    body: "exit 0",
                },
                Fake {
                    name: "launchctl",
                    body: "exit 1",
                },
            ],
        },
        stdout_substrings: &[
            "<string>--config</string>\n    <string>{home}/.config/reticulum</string>",
        ],
        ..XDG_CONFIG_ROW
    },
    RelayCase {
        test: ETC_CONFIG,
        name: "etc-config",
        seed_rnsd: true,
        seed_config: Some(SERVES),
        seed_at: ConfigAt::System,
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: SYSTEMCTL_UP,
        },
        env: &[("COYOTE_MESH_ETC_RETICULUM", "{home}/etc-reticulum")],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Config dir: the mesh service reads {home}/etc-reticulum because it holds a config",
            "{config} already exists, not touched",
            "Service: skipped; the mesh service reads the system config",
            "Next: start coyote",
        ],
        stdout_absent: &["Waiting for the mesh service", "Wrote"],
        absent_paths: &[".config/systemd", ".reticulum"],
        unchanged_files: &["etc-reticulum/config"],
        ..BLANK
    },
    RelayCase {
        test: SHARED_KEYS,
        name: "shared-keys",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        entries: Entries::Exactly(&[]),
        ..BLANK
    },
    RelayCase {
        test: REMOTE_LISTENER,
        name: "remote-listener",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
        ..BLANK
    },
    RelayCase {
        test: LINUX_DRY,
        name: "systemd",
        seed_rnsd: true,
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: SYSTEMCTL_UP,
        },
        flags_sh: &["--dry-run"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "ExecStart=\"{bin_dir}/rnsd\"",
            "Environment=PYTHONUNBUFFERED=1",
            "Restart=on-failure",
            "RestartSec=5",
            "WantedBy=default.target",
            "enable-linger",
            "journalctl --user -u coyote-rnsd",
            "Would run: systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd",
            "{home}/.config/systemd/user/coyote-rnsd.service",
        ],
        stdout_absent: &["ExecStart=rnsd"],
        absent_paths: &[".config", ".reticulum"],
        ..BLANK
    },
    RelayCase {
        name: "venv-dry",
        flags_sh: VENV_DRY_RUN,
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/.config/coyote/mesh/rns-venv\" && pip install \"rns==0.9.6\"",
        ],
        absent_paths: &[RNS_VENV],
        ..VENV_ROW
    },
    RelayCase {
        name: "venv",
        before: &[VENV_DRY_RUN],
        flags_sh: VENV_INSTALL,
        stdout_substrings: &[
            "Mesh service ready:",
            "rnsd 9.9.9 at",
            "Note: {bin_dir} is not in PATH",
            "export PATH=\"{bin_dir}:$PATH\"",
        ],
        ..VENV_ROW
    },
    RelayCase {
        name: "venv-again",
        before: &[VENV_DRY_RUN, VENV_INSTALL],
        flags_sh: NO_SERVICE,
        stdout_substrings: &["Mesh service already installed"],
        unchanged_files: &["bin/rnsd"],
        ..VENV_ROW
    },
    RelayCase {
        name: "pipx-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &["Install: pipx install \"rns==1.6.2\""],
        ..PIPX_ROW
    },
    RelayCase {
        name: "pipx",
        before: &[NO_SERVICE_DRY_RUN],
        flags_sh: NO_SERVICE,
        stdout_substrings: &["'pipx ensurepath'", "Mesh service ready:"],
        absent_paths: RC_FILES,
        ..PIPX_ROW
    },
    RelayCase {
        name: "uv-fails-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &["Install: uv tool install --python 3.12 \"rns==1.6.2\""],
        ..UV_FAILS_ROW
    },
    RelayCase {
        name: "uv-fails",
        before: &[NO_SERVICE_DRY_RUN],
        flags_sh: NO_SERVICE,
        exit: 2,
        stderr_substrings: &["uv tool install failed"],
        stdout_absent: &["Wrote"],
        absent_paths: &[".reticulum/config", "bin"],
        ..UV_FAILS_ROW
    },
    RelayCase {
        name: "no-bus",
        stdout_substrings: &[
            "Wrote {home}/.config/systemd/user/coyote-rnsd.service",
            "No user session bus",
            "systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd",
            "enable-linger",
            "journalctl --user -u coyote-rnsd",
            "Firewall:",
        ],
        stdout_absent: &["Waiting for the mesh service"],
        ..NO_BUS_ROW
    },
    RelayCase {
        name: "no-bus-again",
        before: &[&[]],
        stdout_substrings: &[
            "{home}/.config/systemd/user/coyote-rnsd.service already present with this content",
            "{config} is the one this script wrote (already there); not touched",
        ],
        stdout_absent: &["Make sure it carries these settings and stanzas"],
        unchanged_files: &[UNIT],
        ..NO_BUS_ROW
    },
    RelayCase {
        name: "no-bus-dry",
        before: &[&[], &[]],
        flags_sh: &["--dry-run"],
        stdout_substrings: &[
            "already present with this content",
            "No user session bus here",
        ],
        entries: Entries::Unchanged,
        ..NO_BUS_ROW
    },
    RelayCase {
        name: "rnsd-on-path-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &["Install: reuse {tools}/rnsd (already works)"],
        absent_paths: &["bin"],
        ..RNSD_ON_PATH_ROW
    },
    RelayCase {
        name: "rnsd-on-path",
        before: &[NO_SERVICE_DRY_RUN],
        stdout_substrings: &[
            "Linked {bin_dir}/rnsd -> {tools}/rnsd",
            "Firewall: the mesh service listens for sessions on the local network",
        ],
        stdout_absent: &["Installing"],
        ..RNSD_ON_PATH_ROW
    },
    RelayCase {
        name: "rnsd-on-path-foreign-config",
        seed_config: Some(ConfigText {
            base: "[reticulum]\nenable_transport = True\n[interfaces]\n  [[Loop]]\n    type = TCPServerInterface\n    enabled = Yes\n    listen_ip = 127.0.0.1\n    listen_port = 4242\n",
            edits: &[],
            append: "",
        }),
        before: &[NO_SERVICE],
        stdout_substrings: &["already exists, not touched"],
        stdout_absent: &["Firewall:"],
        unchanged_files: &[".reticulum/config"],
        ..RNSD_ON_PATH_ROW
    },
    RelayCase {
        name: "rnsd-on-path-foreign-autointerface",
        seed_config: Some(ConfigText {
            append: "  [[LAN]]\n    type = AutoInterface\n",
            ..SERVES
        }),
        before: &[NO_SERVICE],
        stdout_substrings: &["Firewall: the mesh service listens for sessions"],
        unchanged_files: &[".reticulum/config"],
        ..RNSD_ON_PATH_ROW
    },
    RelayCase {
        test: STALE_UNIT_DRY,
        name: "stale-unit-dry",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: SYSTEMCTL_UP,
        },
        flags_sh: &["--dry-run"],
        stdout_substrings: &[
            "Would write {home}/.config/systemd/user/coyote-rnsd.service:",
            "Description=Reticulum daemon for Coyote mesh",
            "Would run: systemctl --user daemon-reload && systemctl --user restart coyote-rnsd",
        ],
        stdout_absent: &["nothing to do", "not restarted"],
        entries: Entries::Unchanged,
        unchanged_files: &[UNIT],
        ..STALE_UNIT_ROW
    },
    RelayCase {
        name: "stale-unit-inactive-dry",
        flags_sh: &["--dry-run"],
        stdout_substrings: &[
            "Would write {home}/.config/systemd/user/coyote-rnsd.service:",
            "Would run: systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd (unless already active)",
        ],
        stdout_absent: &["systemctl --user restart"],
        entries: Entries::Unchanged,
        unchanged_files: &[UNIT],
        ..STALE_INACTIVE_ROW
    },
    RelayCase {
        name: "stale-unit-inactive",
        before: &[&["--dry-run"]],
        env: READY_WITHIN_1S,
        readiness_may_time_out: true,
        stdout_substrings: &[
            "Wrote {home}/.config/systemd/user/coyote-rnsd.service",
            "Enabled and started coyote-rnsd",
        ],
        stdout_absent: &["Restarting coyote-rnsd"],
        ..STALE_INACTIVE_ROW
    },
    RelayCase {
        test: RESTART_FAILS,
        name: "restart-fails",
        tools: ToolPath::Only {
            os: Some("Linux"),
            fakes: &[Fake {
                name: "systemctl",
                body: "case \"$*\" in *restart*) exit 1 ;; esac\nexit 0",
            }],
        },
        exit: 3,
        stderr_substrings: &[
            "systemctl --user restart coyote-rnsd failed and the service may be stopped; check: systemctl --user status coyote-rnsd, then run: systemctl --user restart coyote-rnsd",
        ],
        stdout_substrings: &["Restarting coyote-rnsd so the new unit takes effect..."],
        stdout_absent: &["The mesh service is listening", "Enabled and started"],
        ..STALE_UNIT_ROW
    },
    RelayCase {
        test: STALE_UNLOADED,
        name: "launchd-stale-unloaded",
        seed_rnsd: true,
        seed_files: &[(PLIST, STALE_PLIST)],
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: LAUNCHD_LIKE_FAKES,
        },
        env: READY_WITHIN_1S,
        flags_ps1: NOT_ON_WINDOWS,
        readiness_may_time_out: true,
        stdout_substrings: &[
            "Wrote {home}/Library/LaunchAgents/com.coyote.rnsd.plist",
            "Bootstrapped com.coyote.rnsd",
            FIREWALL_POINTER,
        ],
        stdout_absent: &["Restarting the mesh service agent", "Would "],
        stderr_absent: &["Bootstrap failed"],
        ..BLANK
    },
    RelayCase {
        test: BOOTOUT_IN_PROGRESS,
        name: "launchd-bootout-in-progress",
        seed_rnsd: true,
        seed_files: &[
            (PLIST, STALE_PLIST),
            ("launchd.loaded", "old\n"),
            ("unload.after", "3\n"),
            ("bootout.slow", ""),
        ],
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[Fake {
                name: "launchctl",
                body: LAUNCHCTL_UNLOADING_AFTER,
            }],
        },
        env: READY_WITHIN_1S,
        flags_ps1: NOT_ON_WINDOWS,
        readiness_may_time_out: true,
        stdout_substrings: &[
            "Restarting the mesh service agent so the new plist takes effect (launchctl bootout, then bootstrap)...",
            "Bootstrapped com.coyote.rnsd",
        ],
        stderr_substrings: &["Boot-out failed: 36: Operation now in progress"],
        stderr_absent: &["within 5 s", "Bootstrap failed"],
        ..BLANK
    },
    RelayCase {
        test: LAUNCHD_DRY_UNCHANGED,
        name: "launchd-dry-unchanged",
        seed_rnsd: true,
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: LAUNCHD_LIKE_FAKES,
        },
        env: READY_WITHIN_1S,
        before: &[&[]],
        before_may_time_out: true,
        before_stdout_substrings: &["Bootstrapped com.coyote.rnsd"],
        flags_sh: &["--dry-run"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Service: {home}/Library/LaunchAgents/com.coyote.rnsd.plist already present with this content",
            "com.coyote.rnsd is already loaded; nothing to do",
        ],
        stdout_absent: &[
            "Would run: launchctl bootout",
            "Would wait for launchd to unload",
            "Would run: launchctl bootstrap",
            "Would write {home}/Library/LaunchAgents/com.coyote.rnsd.plist",
            "Restarting the mesh service agent",
        ],
        unchanged_files: &[PLIST],
        entries: Entries::Unchanged,
        ..BLANK
    },
    RelayCase {
        name: "launchd home with a space",
        flags_sh: &["--dry-run"],
        stdout_substrings: &[
            "Would run: launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        unchanged_files: &[PLIST],
        ..SPACE_ROW
    },
    RelayCase {
        name: "launchd home with a space reloaded",
        before: &[&["--dry-run"]],
        env: READY_WITHIN_1S,
        readiness_may_time_out: true,
        stdout_substrings: &[
            "Restarting the mesh service agent so the new plist takes effect",
            "Bootstrapped com.coyote.rnsd",
        ],
        stderr_absent: &["Bootstrap failed"],
        ..SPACE_ROW
    },
    RelayCase {
        name: "launchd home with a space that never unloads",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: &[Fake {
                name: "launchctl",
                body: LAUNCHCTL_NEVER_UNLOADS,
            }],
        },
        exit: 3,
        stderr_substrings: &[
            "then launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        ..SPACE_ROW
    },
    RelayCase {
        name: "uv-upgrade-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &[
            "Install: upgrade the mesh service 1.3.5 -> 1.6.2 via uv tool install --force --python 3.12 \"rns==1.6.2\"",
        ],
        ..UV_OWNED
    },
    RelayCase {
        name: "uv-upgrade",
        before: &[NO_SERVICE_DRY_RUN],
        flags_sh: NO_SERVICE,
        stdout_substrings: &[
            "Upgrading the mesh service 1.3.5 -> 1.6.2 with uv",
            "Mesh service ready: rnsd 1.6.2 at {bin_dir}/rnsd",
        ],
        stdout_absent: &["WARNING"],
        ..UV_OWNED
    },
    RelayCase {
        name: "uv-keep",
        flags_sh: &["--no-service", "--keep-rnsd"],
        stderr_empty: true,
        stdout_substrings: &[
            "Install: reuse {home}/.local/bin/rnsd (already works; mesh service 1.3.5 kept by --keep-rnsd, the pin is 1.6.2)",
            "Mesh service ready:",
            "rnsd 1.3.5 at",
        ],
        ..UV_OWNED
    },
    RelayCase {
        name: "pipx-upgrade-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &[
            "Install: upgrade the mesh service 1.3.5 -> 1.6.2 via pipx install --force \"rns==1.6.2\"",
        ],
        ..PIPX_OWNED
    },
    RelayCase {
        name: "pipx-upgrade",
        before: &[NO_SERVICE_DRY_RUN],
        flags_sh: NO_SERVICE,
        stdout_substrings: &[
            "Upgrading the mesh service 1.3.5 -> 1.6.2 with pipx",
            "Mesh service ready: rnsd 1.6.2 at {bin_dir}/rnsd",
        ],
        stdout_absent: &["WARNING"],
        ..PIPX_OWNED
    },
    RelayCase {
        name: "pipx-keep",
        flags_sh: &["--no-service", "--keep-rnsd"],
        stderr_empty: true,
        stdout_substrings: &[
            "Install: reuse {home}/.local/bin/rnsd (already works; mesh service 1.3.5 kept by --keep-rnsd, the pin is 1.6.2)",
            "Mesh service ready:",
            "rnsd 1.3.5 at",
        ],
        ..PIPX_OWNED
    },
    RelayCase {
        name: "venv-upgrade-dry",
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &[
            "Install: upgrade the mesh service 1.3.5 -> 1.6.2 via \"{home}/.config/coyote/mesh/rns-venv/bin/python\" -m pip install --quiet \"rns==1.6.2\"",
        ],
        ..VENV_OWNED
    },
    RelayCase {
        name: "venv-upgrade",
        before: &[NO_SERVICE_DRY_RUN],
        flags_sh: NO_SERVICE,
        stdout_substrings: &[
            "Upgrading the mesh service 1.3.5 -> 1.6.2 with venv",
            "Mesh service ready: rnsd 1.6.2 at {bin_dir}/rnsd",
        ],
        stdout_absent: &["WARNING"],
        ..VENV_OWNED
    },
    RelayCase {
        name: "venv-keep",
        flags_sh: &["--no-service", "--keep-rnsd"],
        stderr_empty: true,
        stdout_substrings: &[
            "Install: reuse {bin_dir}/rnsd (already works; mesh service 1.3.5 kept by --keep-rnsd, the pin is 1.6.2)",
            "Mesh service ready:",
            "rnsd 1.3.5 at",
        ],
        ..VENV_OWNED
    },
    RelayCase {
        name: "older-rnsd-unknown-owner",
        tools: ToolPath::Only {
            os: None,
            fakes: &[
                Fake {
                    name: "uv",
                    body: "exit 0",
                },
                Fake {
                    name: "rnsd",
                    body: "echo 'rnsd 1.3.5'",
                },
            ],
        },
        flags_sh: NO_SERVICE,
        stdout_substrings: &[
            "Install: reuse {tools}/rnsd (already works; mesh service 1.3.5 is older than the pin 1.6.2 and its installer is unknown; upgrade it yourself or pass --keep-rnsd)",
            "WARNING: the mesh service 1.3.5 at {tools}/rnsd is older than the pinned 1.6.2 and this script cannot tell what installed it",
            "uv tool install --force --python 3.12 \"rns==1.6.2\" or pipx install --force \"rns==1.6.2\"",
            "or pass --keep-rnsd",
        ],
        ..UNKNOWN_OWNER_ROW
    },
    RelayCase {
        name: "newer-rnsd",
        tools: ToolPath::Only {
            os: None,
            fakes: NEWER_RNSD_FAKES,
        },
        before: &[NO_SERVICE],
        flags_sh: NO_SERVICE,
        stdout_counts: &[(
            "WARNING: the mesh service 1.7.0 is newer than the version this script was tested with (1.6.2); continuing",
            1,
        )],
        stdout_absent: &["Upgrading"],
        ..UNKNOWN_OWNER_ROW
    },
    RelayCase {
        name: "newer-rnsd-dry",
        tools: ToolPath::Only {
            os: None,
            fakes: NEWER_RNSD_FAKES,
        },
        before: &[NO_SERVICE],
        flags_sh: NO_SERVICE_DRY_RUN,
        stdout_substrings: &[
            "Install: reuse {bin_dir}/rnsd (already works; mesh service 1.7.0 is newer than the version this script was tested with, 1.6.2)",
        ],
        stdout_absent: &["WARNING"],
        ..UNKNOWN_OWNER_ROW
    },
];

/// The interpreter the relay rows and the sh side of the script comparisons run under:
/// `COYOTE_TEST_BASH` when set, so a run can pin a particular bash, else the `bash` on
/// PATH.
pub fn rows_bash() -> Option<PathBuf> {
    bash_from(env::var_os("COYOTE_TEST_BASH"))
}

/// The interpreter `pinned`, a value of `COYOTE_TEST_BASH`, selects: that path when it is
/// set and not empty (it must be a file), else the `bash` on PATH. `None`, after printing
/// `skipping:`, when it is unset or empty and there is no bash on PATH.
pub fn bash_from(pinned: Option<OsString>) -> Option<PathBuf> {
    match pinned.filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_file(),
                "COYOTE_TEST_BASH is {}, which is {}",
                path.display(),
                if path.exists() {
                    "not a file"
                } else {
                    "not there"
                }
            );
            Some(path)
        }
        None => {
            let bash = script::bash();
            if bash.is_none() {
                eprintln!("skipping: no `bash` on PATH");
            }
            bash
        }
    }
}

/// `scripts/reticulum.config.tmpl` as checked out, CRLF and all: [`render_template`]
/// strips the CR as the entrypoint does.
pub fn reticulum_template() -> String {
    let path = repo::root().join("scripts").join("reticulum.config.tmpl");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// `template` rendered as the awk program in `render_config` in
/// `scripts/docker-entrypoint.sh`, the one that starts `awk -v lan=`, renders it: one
/// trailing CR stripped from each line; a line that is exactly `#@if lan` or
/// `#@if relay` starts skipping unless that switch is on, and `#@end` stops it, the
/// marker lines never printed; `@RELAY_HOST@` then `@RELAY_PORT@` are replaced in every
/// printed line, and each printed line ends with `\n` as awk's `print` ends it. As in the
/// entrypoint, the relay switch is on when `relay_host` is not empty.
pub fn render_template(template: &str, lan: bool, relay_host: &str, relay_port: &str) -> String {
    for value in [relay_host, relay_port] {
        assert!(
            !value.contains(['&', '\\']),
            "{value:?}: awk's gsub reads `&` and `\\` in a replacement specially, and this render does not"
        );
    }
    let relay = !relay_host.is_empty();
    let mut skip = false;
    let mut out = String::new();
    for line in template.split_terminator('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match line {
            "#@if lan" => skip = !lan,
            "#@if relay" => skip = !relay,
            "#@end" => skip = false,
            _ if skip => {}
            _ => {
                out.push_str(
                    &line
                        .replace("@RELAY_HOST@", relay_host)
                        .replace("@RELAY_PORT@", relay_port),
                );
                out.push('\n');
            }
        }
    }
    out
}

/// The lines of `text`, each with its `\n`, minus those whose trimmed form starts with
/// `#`. Blank lines stay in place, so a blank line that moves or goes missing is a
/// difference too.
pub fn non_comment_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect()
}

/// Fails unless `actual` and `expected` are the same lines, listing every position
/// where they part (numbered from 1 among the compared lines) as a `-` expected and
/// `+` actual pair.
pub fn assert_same_lines(actual: &[&str], expected: &[&str], what: &str) {
    if actual == expected {
        return;
    }
    let shown = |line: Option<&&str>| line.map_or("(no line)".to_string(), |l| format!("{l:?}"));
    let diff: String = (0..actual.len().max(expected.len()))
        .filter(|&at| actual.get(at) != expected.get(at))
        .map(|at| {
            format!(
                "{:>4} - {}\n     + {}\n",
                at + 1,
                shown(expected.get(at)),
                shown(actual.get(at))
            )
        })
        .collect();
    panic!("{what}: the lines differ (- expected, + actual):\n{diff}");
}

/// Fails unless the non-comment lines of `config`, a config a relay script wrote, are
/// those of the template rendered with the LAN stanza and the same relay. The comments
/// are worded for each setting and are not compared.
pub fn assert_matches_the_template(config: &str, relay_host: &str, relay_port: &str, what: &str) {
    let rendered = render_template(&reticulum_template(), true, relay_host, relay_port);
    assert_same_lines(
        &non_comment_lines(config),
        &non_comment_lines(&rendered),
        &format!("the {what}'s non-comment lines against the template's"),
    );
}

/// The run of comment lines right after `enable_transport = True`, blank lines before it
/// skipped, as the exact bytes `text` holds, line ends included.
pub fn heartbeat_block(text: &str) -> &str {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        lines.push((start, line));
        start += line.len();
    }
    let after = lines
        .iter()
        .position(|(_, line)| line.trim() == "enable_transport = True")
        .unwrap_or_else(|| panic!("no `enable_transport = True` in:\n{text}"))
        + 1;
    let block: Vec<&(usize, &str)> = lines[after..]
        .iter()
        .skip_while(|(_, line)| line.trim().is_empty())
        .take_while(|(_, line)| line.trim_start().starts_with('#'))
        .collect();
    match (block.first(), block.last()) {
        (Some((first, _)), Some((last, line))) => &text[*first..last + line.len()],
        _ => panic!("no comment run after `enable_transport = True` in:\n{text}"),
    }
}

/// Fails unless `text`, a written config or a dry-run plan, carries the rendered
/// template's heartbeat comment byte for byte under `enable_transport = True`.
pub fn assert_heartbeat_block_matches_the_template(text: &str, what: &str) {
    let rendered = render_template(&reticulum_template(), true, "", "");
    let reference = heartbeat_block(&rendered);
    assert!(
        reference.contains("hourly") && reference.contains("DEFAULT_AR_TARGET"),
        "the template block names the hourly heartbeat and Reticulum's constant:\n{reference}"
    );
    assert_eq!(
        heartbeat_block(text),
        reference,
        "the {what}'s heartbeat comment differs from the template's:\n{text}"
    );
}

/// No uncommented line of `text` assigns an announce-rate key: Reticulum reads
/// `announce_rate_target`, `announce_rate_grace` and `announce_rate_penalty` only as
/// interface settings, so any such assignment would lower or alter the hourly default.
pub fn assert_no_announce_rate_setting(text: &str, what: &str) {
    let offending: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            let key = line.split('=').next().unwrap_or_default().trim();
            key.starts_with("announce_rate")
        })
        .collect();
    assert!(
        offending.is_empty(),
        "the {what} sets an announce-rate key: {offending:?}"
    );
    assert!(
        text.lines()
            .filter(|line| !line.trim().starts_with('#'))
            .all(|line| !line.contains("default_ar_")),
        "the {what} sets a [reticulum] announce-rate default"
    );
}

/// The planned config, split into `(section, key, value)` the way rnsd's ConfigObj reads
/// it: `[x]` opens a section, `[[y]]` a subsection; comments and blanks are skipped.
pub fn config_keys(plan: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut out = Vec::new();
    for raw in plan.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("[coyote-mesh]") {
            continue;
        }
        if line.starts_with("[[") {
            section = format!("{}/{}", section.split('/').next().unwrap(), line);
        } else if line.starts_with('[') {
            section = line.to_string();
        } else if let Some((k, v)) = line.split_once(" = ") {
            out.push((section.clone(), k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

/// The comment block directly above the `[[Coyote Sessions]]` header of a planned
/// config, its `#` lines trimmed and joined with spaces.
pub fn sessions_comment(plan: &str) -> String {
    let lines: Vec<&str> = plan.lines().map(str::trim).collect();
    let header = lines
        .iter()
        .position(|line| *line == "[[Coyote Sessions]]")
        .unwrap_or_else(|| panic!("the plan has no [[Coyote Sessions]] stanza:\n{plan}"));
    let mut comment: Vec<&str> = lines[..header]
        .iter()
        .rev()
        .take_while(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .collect();
    comment.reverse();
    comment.join(" ")
}

/// True when `comment` invites other hosts to dial a listener bound to `listen_ip`
/// that only this machine can reach, without saying it listens on loopback only.
pub fn misadvertises_the_listener(comment: &str, listen_ip: &str) -> bool {
    let comment = comment.to_lowercase();
    let invites_other_hosts = comment.contains("other hosts") || comment.contains("--relay");
    invites_other_hosts && listen_ip.starts_with("127.") && !comment.contains("loopback only")
}

/// Fails unless [`misadvertises_the_listener`] judges each comment and `listen_ip` below
/// as expected.
pub fn assert_the_listener_predicate_judges_its_table() {
    for (comment, listen_ip, expected) in [
        (
            "The TCP hop for other hosts that dial this one as their relay (--relay <this host>:4242)",
            "127.0.0.1",
            true,
        ),
        (
            "Other hosts can use this one as their relay.",
            "127.0.0.1",
            true,
        ),
        ("Point --relay at this host.", "127.0.0.1", true),
        (
            "It listens on loopback only: for other hosts to dial this one, set listen_ip.",
            "127.0.0.1",
            false,
        ),
        ("For other hosts that dial this one.", "0.0.0.0", false),
        (
            "The TCP hop for a session on this host.",
            "127.0.0.1",
            false,
        ),
    ] {
        assert_eq!(
            misadvertises_the_listener(comment, listen_ip),
            expected,
            "the predicate misjudges {comment:?} at listen_ip = {listen_ip}"
        );
    }
}

/// Where `fn test()` starts in `code`, a test file's text with its comments removed by
/// [`without_comments`], and its body: the text after the opening line up to the first
/// `}` that starts a line. Call it on `without_comments` output, not raw source, or a
/// commented-out fn is found. `None` when `code` has no such fn; `row` names the row
/// asking, in the panic for a fn with no closing brace.
pub fn fn_body<'a>(code: &'a str, test: &str, row: &str) -> Option<(usize, &'a str)> {
    let header = format!("\nfn {test}() {{\n");
    let start = code.find(&header)?;
    let body = &code[start + header.len()..];
    let end = body
        .find("\n}\n")
        .unwrap_or_else(|| panic!("{row}: {test} has no closing brace at the start of a line"));
    Some((start, &body[..end]))
}

/// Whether the fn that [`fn_body`] found at `start` in `code` carries `#[test]` among
/// the attribute lines right above it. A comment between `#[test]` and the `fn`, or one
/// after an attribute on its line, leaves the attribute unrecognised, so the check fails
/// closed.
pub fn is_test_at(code: &str, start: usize) -> bool {
    code[..start]
        .lines()
        .rev()
        .take_while(|line| line.starts_with("#["))
        .any(|line| line == "#[test]")
}

/// Whether `code`, the text of the test `test` with its comments removed, hands its own
/// name to `runner`.
pub fn runs_its_rows(code: &str, runner: &str, test: &str) -> bool {
    code.contains(&format!("{runner}(")) && code.contains(&format!("\"{test}\""))
}

/// `source` with each `//` comment cut to the end of its line and each `/* */` comment,
/// nested ones included as Rust nests them, replaced by a space so the tokens either
/// side stay apart. Strings, raw strings with any number of `#` and char literals are
/// read as Rust reads them, so a comment opener or a `"` inside one is kept, and a `'`
/// with no closing quote two characters on starts a lifetime. A literal or block
/// comment that never closes panics: guessing where it ends could hide or invent an
/// assert.
pub fn without_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let unclosed = |at: usize| -> usize {
        let rest: String = chars[at..].iter().take(40).collect();
        let line = chars[..at].iter().filter(|&&c| c == '\n').count() + 1;
        panic!("a literal or block comment that never closes at {rest:?} on line {line}")
    };
    let mut code = String::with_capacity(source.len());
    let mut at = 0;
    while at < chars.len() {
        let end = match chars[at] {
            '/' if chars.get(at + 1) == Some(&'/') => {
                at = chars[at..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(chars.len(), |len| at + len);
                continue;
            }
            '/' if chars.get(at + 1) == Some(&'*') => {
                at = block_comment_end(&chars, at).unwrap_or_else(|| unclosed(at));
                code.push(' ');
                continue;
            }
            '"' => string_end(&chars, at + 1).unwrap_or_else(|| unclosed(at)),
            '\'' => char_end(&chars, at).unwrap_or_else(|| unclosed(at)),
            c if is_word_char(c) => {
                let word_end = chars[at..]
                    .iter()
                    .position(|&c| !is_word_char(c))
                    .map_or(chars.len(), |len| at + len);
                let word: String = chars[at..word_end].iter().collect();
                let hashes = chars[word_end..].iter().take_while(|&&c| c == '#').count();
                if matches!(word.as_str(), "r" | "br" | "cr")
                    && chars.get(word_end + hashes) == Some(&'"')
                {
                    raw_string_end(&chars, word_end + hashes + 1, hashes)
                        .unwrap_or_else(|| unclosed(at))
                } else {
                    word_end
                }
            }
            _ => at + 1,
        };
        code.extend(&chars[at..end]);
        at = end;
    }
    code
}

/// Where the block comment opened at `open` ends, past the `*/` that closes it.
fn block_comment_end(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut at = open;
    while at + 1 < chars.len() {
        match (chars[at], chars[at + 1]) {
            ('/', '*') => {
                depth += 1;
                at += 2;
            }
            ('*', '/') => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// Where the string whose text starts at `from` ends, past its closing `"`.
fn string_end(chars: &[char], from: usize) -> Option<usize> {
    let mut at = from;
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 2,
            '"' => return Some(at + 1),
            _ => at += 1,
        }
    }
    None
}

/// Where the char literal at the `'` at `quote` ends, past its closing `'`; `quote + 1`
/// for a lifetime or label, whose `'` has no closing quote right after one character.
/// `None` for an escape with no closing quote.
fn char_end(chars: &[char], quote: usize) -> Option<usize> {
    if chars.get(quote + 1) == Some(&'\\') {
        let close = chars.get(quote + 3..)?.iter().position(|&c| c == '\'')?;
        return Some(quote + 3 + close + 1);
    }
    if chars.get(quote + 2) == Some(&'\'') {
        Some(quote + 3)
    } else {
        Some(quote + 1)
    }
}

/// Where the raw string opened with `hashes` `#`s, whose text starts at `text`, ends,
/// past its closing `"` and as many `#`s.
fn raw_string_end(chars: &[char], text: usize, hashes: usize) -> Option<usize> {
    let closing: Vec<char> = std::iter::once('"')
        .chain(std::iter::repeat_n('#', hashes))
        .collect();
    chars[text..]
        .windows(closing.len())
        .position(|window| window == closing.as_slice())
        .map(|offset| text + offset + closing.len())
}

/// Whether `c` can appear in a Rust identifier.
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
