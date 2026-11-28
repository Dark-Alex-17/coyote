//! The relay script's scenarios as plain data: what a throwaway HOME holds before the
//! run, which flags the run gets, and what it must exit with, print and leave on disk.
//! The bash executor in `tests/mesh_relay_script.rs` turns a row into one run of
//! `scripts/mesh-relay.sh`. `flags_ps1` records the PowerShell spelling of the flags for
//! a future executor over `scripts/mesh-relay.ps1`; nothing reads it yet.
//!
//! Flags, env values, expected output and expected paths may carry tokens the executor
//! fills in for the run: `{home}` the throwaway HOME, `{config}` the Reticulum config at
//! `seed_at`, `{bin_dir}` the HOME's `bin`, `{tools}` the HOME's `tools`, `{repo}` the
//! checkout the script runs from and `{uid}` the user id.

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
pub const PUBLIC_DIALS_NOTE: &str = "Note: this config also dials 3 public Reticulum nodes; your announces reach them (see mesh.display_name_on_public).";

/// The line a `--relay` run ends with, pointing at the config key that pins the relay's
/// propagation node.
pub const PROPAGATION_NODE_POINTER: &str = "[coyote-mesh] If that relay also runs a propagation node, add the destination hash of that propagation node (not the relay host:port) to mesh.propagation_nodes in config.yaml; .mesh config show lists the propagation nodes heard, with their hashes.\n";

/// Like `LAUNCHCTL_LIKE_LAUNCHD` in `tests/mesh_relay_script.rs`, except `bootstrap`
/// always fails, as launchd does when the gui domain refuses the plist: the unload goes
/// through and nothing gets loaded. Its `print` and `bootout` arms are copies of that
/// one's, so a change to them goes to both.
pub const LAUNCHCTL_WHOSE_BOOTSTRAP_FAILS_AFTER_THE_UNLOAD: &str = r#"case "$1" in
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
  bootout) echo 3 > "$HOME/launchd.unloading"; exit 0 ;;
  bootstrap)
    echo 'Bootstrap failed: 125: Domain does not support specified action' >&2
    exit 125 ;;
esac
exit 1"#;

/// The head of `STALE_CONFIG` through its `[interfaces]` line, so a row can swap it for
/// `SERVES_COYOTE` and keep the stale config's interfaces. It must stay an exact prefix
/// of `STALE_CONFIG`; `ConfigText::render` panics when it is not found.
const STALE_HEAD: &str = "[reticulum]\n  enable_transport = no\n  share_instance = Yes\n\n[logging]\n  loglevel = 4\n\n[interfaces]\n";

const NO_LISTENER: &str = "Your Reticulum config at {config} has no [[Coyote Sessions]] stanza on 127.0.0.1:4242, so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again.";

const TRANSPORT_OFF: &str = "Your Reticulum config at {config} has enable_transport off, so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again.";

const UNIX_OS: &str = "answers `uname -s` with a Unix OS; the ps1 runs on Windows only";
const SH_STAND_INS: &str = "puts POSIX sh stand-ins on PATH";
const BINDER: &str = "PowerShell's parameter binder rejects this before the script runs";

/// One scenario. Every field is plain data with no Unix-only type, so the table builds
/// on every platform.
pub struct RelayCase {
    /// The `#[test]` fn that runs this row.
    pub test: &'static str,
    /// Unique across the table, and the label of the row's HOME, so kebab-case.
    pub name: &'static str,
    /// The Reticulum config written at `seed_at` before the run.
    pub seed_config: Option<ConfigText>,
    /// Where the config is seeded; `{config}` names this path even when nothing is seeded.
    pub seed_at: ConfigAt,
    /// Further files written before the run, as (HOME-relative path, contents).
    pub seed_files: &'static [(&'static str, &'static str)],
    /// Seed a stand-in `rnsd` in the HOME's `bin`, so the script reuses it.
    pub seed_rnsd: bool,
    pub tools: ToolPath,
    /// Set for the run, after the HOME, XDG and BIN_DIR variables.
    pub env: &'static [(&'static str, &'static str)],
    pub env_remove: &'static [&'static str],
    /// Earlier runs in the same HOME, each of which must exit 0.
    pub before: &'static [&'static [&'static str]],
    pub flags_sh: &'static [&'static str],
    /// The PowerShell spelling of `flags_sh`; nothing reads it yet.
    pub flags_ps1: Ps1Flags,
    /// When the tests run as root, pass the flag that allows it.
    pub allow_root_when_root: bool,
    pub exit: i32,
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
    /// HOME-relative files whose bytes the run (after `before`) must leave alone.
    pub unchanged_files: &'static [&'static str],
    /// HOME-relative paths that must not exist after the run.
    pub absent_paths: &'static [&'static str],
    pub entries: Entries,
}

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

/// What the HOME holds after the run.
#[derive(Clone, Copy)]
pub enum Entries {
    Unchecked,
    /// Exactly these HOME-relative entries, sorted.
    Exactly(&'static [&'static str]),
    /// The same entries as just before the run.
    Unchanged,
}

const BLANK: RelayCase = RelayCase {
    test: "",
    name: "",
    seed_config: None,
    seed_at: ConfigAt::UserHome,
    seed_files: &[],
    seed_rnsd: false,
    tools: ToolPath::Inherited,
    env: &[],
    env_remove: &[],
    before: &[],
    flags_sh: &[],
    flags_ps1: Ps1Flags::Mapped(&[]),
    allow_root_when_root: true,
    exit: 0,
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

const DRY_RUN_PLAN: &str = "the_dry_run_prints_the_whole_plan_and_creates_nothing";
const HEARTBEAT: &str =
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
const RELAY_LANDS: &str =
    "a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around";
const BIN_DIR: &str =
    "the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd";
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
    stderr_equals: Some(
        "[coyote-mesh] Error: Your Reticulum config at {config} has no [[Coyote Sessions]] stanza on 127.0.0.1:4242 and enable_transport is off, so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again.\n",
    ),
    stdout_substrings: &[
        "{config} already exists, not touched",
        "[[Coyote Sessions]]",
        "enable_transport = True",
    ],
    stdout_counts: &[(PUBLIC_DIALS_NOTE, 1)],
    stdout_absent: &[
        "Waiting for rnsd",
        "rnsd did not open",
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
    stdout_absent: &["Note: this config also dials"],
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
    flags_ps1: NOT_ON_WINDOWS,
    absent_paths: &[".reticulum"],
    ..BLANK
};

pub const CASES: &[RelayCase] = &[
    RelayCase {
        test: DRY_RUN_PLAN,
        name: "dry-run",
        flags_sh: &["--no-service", "--dry-run"],
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-DryRun"]),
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
            "mesh:\n  interfaces:\n    - type: local",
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
            "Note: this config also dials 1 public Reticulum node; your announces reach them (see mesh.display_name_on_public).",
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
        stdout_absent: &["Note: this config also dials"],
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
        flags_ps1: Ps1Flags::NotSupported {
            reason: "the ps1 help lists its own -Flag spellings",
        },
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
        stdout_substrings: &["rnsd already installed", "Wrote {config}"],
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
            reason: "needs the tests to run as root, which has no Windows counterpart here",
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
            "Install: {tools}/python3 -m venv \"{home}/elsewhere/coyote-config/mesh/rns-venv\" && pip install \"rns==1.5.2\"",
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
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/.config/coyote/mesh/rns-venv\" && pip install \"rns==1.5.2\"",
        ],
        ..VENV_DIR_ROW
    },
    RelayCase {
        name: "config-dir-darwin-default",
        tools: ToolPath::Only {
            os: Some("Darwin"),
            fakes: PYTHON3_OK,
        },
        env_remove: &["XDG_CONFIG_HOME"],
        flags_ps1: NOT_ON_WINDOWS,
        stdout_substrings: &[
            "Install: {tools}/python3 -m venv \"{home}/Library/Application Support/coyote/mesh/rns-venv\" && pip install \"rns==1.5.2\"",
        ],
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
                body: "case \"$1\" in\n  print) exit 0 ;;\n  bootout) exit 0 ;;\nesac\nexit 1",
            }],
        },
        flags_ps1: NOT_ON_WINDOWS,
        exit: 3,
        stderr_substrings: &[
            "launchd did not unload com.coyote.rnsd within 5 s; run: launchctl bootout gui/{uid}/com.coyote.rnsd, wait a moment, then launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        stdout_substrings: &["Restarting the rnsd agent so the new plist takes effect"],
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
            "launchctl bootstrap failed and the rnsd agent is not loaded; run: launchctl bootstrap gui/{uid} \"{home}/Library/LaunchAgents/com.coyote.rnsd.plist\"",
        ],
        stderr_absent: &["did not unload"],
        stdout_substrings: &["Restarting the rnsd agent so the new plist takes effect"],
        stdout_absent: &["Bootstrapped", "rnsd is listening"],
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
            "Config dir: rnsd reads {home}/.config/reticulum because it already holds a config",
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
            "Config dir: rnsd reads {home}/etc-reticulum because it holds a config",
            "{config} already exists, not touched",
            "Service: skipped; rnsd reads the system config",
            "Next: start coyote",
        ],
        stdout_absent: &["Waiting for rnsd", "Wrote"],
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
];
