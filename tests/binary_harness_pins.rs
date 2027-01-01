//! Pins the environment every integration harness hands the real binary:
//! the built `coyote` is named in `tests/support/bin.rs`, so every spawn goes
//! through `support::bin::coyote_command` (or `isolate` for a wrapper such as
//! `script`). That pins the config, cache and home dirs to the harness's own,
//! pins the temp dir to whatever the harness passes (most pass the inherited
//! one, so it is stated explicitly rather than isolated), and clears every
//! inherited `COYOTE_*` variable, the unit-test workspace-memory root override
//! among them, so nothing a test run spawns lands in the developer's real
//! config or cache or picks up their overrides.
//!
//! The files in `OWN_HARNESS_SPAWNERS` (the shared pty harness under
//! `tests/common/` and the self-contained suites that name the binary
//! themselves) are the only other ones that may name it. Two rules over the
//! other spawns are read from the harness sources themselves:
//!
//! 1. The suites listed in `HARNESS_USERS` (the ones importing the shared
//!    pty harness, `common::tui_harness`) spawn the binary and open ptys
//!    only through `tests/common/`: every `Command::new(` they write names
//!    its program as a string literal (`"git"`, `"bash"`), so no path to
//!    the built binary can be smuggled in under another name; and they
//!    carry no `env!("CARGO_BIN_EXE_...")` and no `Pty::spawn(` of their
//!    own. The harness is the one audited place that pins the config and
//!    cache dirs, detaches from the runner's tty and selects the UI, so a
//!    spawn written around it is a spawn nobody checked. One gap stays
//!    open on purpose: `built_binary()` is public because the suites hand
//!    it to the harness's own helpers (`spawn_binary_under`,
//!    `ttyless_command`, `run_ttyless_binary`), so a suite could still
//!    pass it as an argument to a literal program
//!    (`Command::new("bash").arg(built_binary())`). That is a spawn for
//!    review to catch; this lint does not look for it.
//! 2. Every file in `OWN_HARNESS_SPAWNERS` pins both dirs at every spawn:
//!    per file, the spawn sites, the `COYOTE_CONFIG_DIR` sites and the
//!    `COYOTE_CACHE_DIR` sites count the same, so nothing a test run
//!    spawns lands in the developer's real config or cache.
//!
//! `HARNESS_USERS` is also the census: the set of files under `tests/`
//! whose code names the shared harness must equal it, so a new importer has
//! to be listed (and so put under the first rule) and a listed file that
//! stops importing is noticed. A file names the harness when the module
//! name appears outside comments and `mod` declarations, whichever path
//! it is reached by (`use common::{pty, tui_harness::*}`,
//! `crate::common::tui_harness`, `super::tui_harness`).
//!
//! Also pins the support helpers themselves: `support::repo::read_path` folds
//! CRLF to LF, and `support::bin::isolate_from` sets exactly the pinned vars,
//! removes inherited `COYOTE_*` keys only, and lets later vars win.

mod support;

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use support::bin::{Dirs, DryRunConfig, PINNED_VARS, coyote_command, isolate_from};

// Every needle is spelled in halves so this file's own source matches
// none of them when the scan reaches it.
const SPAWN_SITE: &str = concat!("CARGO_BIN_EXE_", "coyote");
const SUPPORT_BIN: &str = "tests/support/bin.rs";
// Split for the same reason: a bare `Command` around the binary path skips
// the isolation coyote_command applies.
const BARE_SPAWNS: [&str; 8] = [
    concat!("Command::new(support::bin::", "path()"),
    concat!("Command::new(bin::", "path()"),
    concat!("Command::new(", "path())"),
    concat!("Command::new(", "binary)"),
    concat!("Command::new(&", "binary)"),
    concat!("Command::new(&support::bin::", "path()"),
    concat!("Command::new(&bin::", "path()"),
    concat!("Command::new(&", "path())"),
];
// Matches both the `support::bin::` and the `bin::` spelling exactly once.
const PATH_CALL: &str = concat!("bin::", "path()");
// Every sanctioned use of the binary path outside tests/support/bin.rs, with
// its exact count. None of them spawns the binary in a bare Command.
const PATH_USES: [(&str, usize, &str); 5] = [
    (
        "tests/binary_harness_pins.rs",
        1,
        "the get_program comparison in the coyote_command pin",
    ),
    (
        "tests/common/runs.rs",
        1,
        "the binary the runs login tests copy and link, and that command_running spawns through isolate",
    ),
    (
        "tests/graph_session_block_binary.rs",
        2,
        "the binary dir for the PATH pin and for the reported-PATH check",
    ),
    (
        "tests/graph_session_repl_binary.rs",
        1,
        "the binary dir for the PATH pin",
    ),
    (
        SBX_ARGV_FORWARDING,
        SBX_ARGV_USES,
        "argv for the script(1) wrapper, whose command goes through isolate",
    ),
];
const SBX_ARGV_FORWARDING: &str = "tests/sbx_argv_forwarding_binary.rs";
const SBX_ARGV_USES: usize = 2;
const GRAPH_SESSION_HARNESSES: [&str; 2] = [
    "tests/graph_session_block_binary.rs",
    "tests/graph_session_repl_binary.rs",
];
// The files besides tests/support/bin.rs that name the built binary: the
// shared pty harness and the self-contained suites that spawn it themselves.
// Each pins both dirs at every spawn and clears the inherited COYOTE_*
// variables itself rather than through coyote_command. Sorted, since the
// census compares it to the sorted scan. The harness path is split like the
// needles so this file does not count as naming the harness.
const OWN_HARNESS_SPAWNERS: [&str; 6] = [
    "tests/acp_prompt_stdout.rs",
    concat!("tests/common/tui_", "harness.rs"),
    "tests/headless_prompts_and_hooks_binary.rs",
    "tests/prompt_protocol.rs",
    "tests/tui_cli_cold_start.rs",
    "tests/turn_driver_bytes.rs",
];
const CONFIG_ENV: &str = ".env(\"COYOTE_CONFIG_DIR\"";
const CACHE_ENV: &str = ".env(\"COYOTE_CACHE_DIR\"";
const HARNESS: &str = concat!("tui_", "harness");
const COMMAND_NEW: &str = concat!("Command::", "new(");
const HARNESS_BARE_SPAWNS: [&str; 2] = [
    concat!("env!(\"CARGO_BIN_", "EXE_"),
    concat!("Pty::", "spawn("),
];
const HARNESS_USERS: [&str; 12] = [
    "editor_setting_usage.rs",
    "mesh_autostart_tui.rs",
    "theme_setting_usage.rs",
    "tui_composer_and_queue.rs",
    "tui_lifecycle_and_signals.rs",
    "tui_mesh_screen.rs",
    "tui_modals.rs",
    "tui_palette_and_rewind.rs",
    "tui_pager_and_roster.rs",
    "tui_sub_todos.rs",
    "tui_tools.rs",
    "tui_usage_probe.rs",
];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("tests dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Every `tests/**/*.rs` file as its crate-relative `/`-separated path and
/// its text, sorted by path.
fn test_sources() -> Vec<(String, String)> {
    let root = support::repo::root();
    let mut paths = Vec::new();
    rust_sources(&root.join("tests"), &mut paths);
    let mut sources: Vec<(String, String)> = paths
        .iter()
        .map(|path| {
            let rel = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, support::repo::read_path(path))
        })
        .collect();
    sources.sort();
    sources
}

#[test]
fn every_spawn_goes_through_coyote_command_which_pins_the_dirs_and_clears_inherited_coyote_vars() {
    let sources = test_sources();
    let naming: Vec<&str> = sources
        .iter()
        .filter(|(_, text)| text.contains(SPAWN_SITE))
        .map(|(rel, _)| rel.as_str())
        .collect();
    let mut sanctioned: Vec<&str> = OWN_HARNESS_SPAWNERS.to_vec();
    sanctioned.push(SUPPORT_BIN);
    sanctioned.sort_unstable();
    assert_eq!(
        naming, sanctioned,
        "only {SUPPORT_BIN} and OWN_HARNESS_SPAWNERS may name the built binary; every \
         other spawn goes through support::bin::coyote_command, which pins the config, \
         cache and home dirs, pins the temp dir to what the caller passes, and clears \
         every inherited COYOTE_* variable"
    );

    let bare: Vec<&str> = sources
        .iter()
        .filter(|(rel, text)| {
            rel != SUPPORT_BIN
                && !OWN_HARNESS_SPAWNERS.contains(&rel.as_str())
                && BARE_SPAWNS.iter().any(|spawn| text.contains(spawn))
        })
        .map(|(rel, _)| rel.as_str())
        .collect();
    assert!(
        bare.is_empty(),
        "these files wrap the binary path in a bare Command, skipping the dir pins and \
         COYOTE_* clearing; spawn through support::bin::coyote_command instead: {bare:?}"
    );

    for (rel, text) in sources.iter().filter(|(rel, _)| rel != SUPPORT_BIN) {
        let uses = text.matches(PATH_CALL).count();
        let allowed = PATH_USES
            .iter()
            .find(|(file, _, _)| file == rel)
            .map_or(0, |(_, count, _)| *count);
        assert_eq!(
            uses, allowed,
            "{rel} uses the binary path {uses} times but PATH_USES sanctions {allowed}; \
             spawn through support::bin::coyote_command, or list a non-spawn use in \
             PATH_USES with its reason"
        );
    }

    let wrapped = sources
        .iter()
        .find(|(rel, _)| rel == SBX_ARGV_FORWARDING)
        .map_or(0, |(_, text)| text.matches("isolate(").count());
    assert!(
        wrapped >= SBX_ARGV_USES,
        "{SBX_ARGV_FORWARDING} feeds the binary path into {SBX_ARGV_USES} script(1) argvs but \
         has only {wrapped} isolate calls; each wrapper command must go through isolate"
    );
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The source without its comment lines and `mod` declarations: a doc
/// comment pointing at the harness, or `common/mod.rs` declaring it, names
/// the module without using it.
fn code_only(source: &str) -> String {
    source
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            let declares_module =
                (line.starts_with("mod ") || line.starts_with("pub mod ")) && line.ends_with(';');
            !(line.starts_with("//") || declares_module)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn uses_harness(source: &str) -> bool {
    code_only(source).contains(HARNESS)
}

/// Spawn sites, `COYOTE_CONFIG_DIR` sites and `COYOTE_CACHE_DIR` sites.
fn site_counts(source: &str) -> [usize; 3] {
    [SPAWN_SITE, CONFIG_ENV, CACHE_ENV].map(|needle| source.matches(needle).count())
}

/// Everything `name` gets wrong under the rule its source puts it under,
/// plus its standing in the census.
fn violations(name: &str, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let listed = HARNESS_USERS.contains(&name);
    if uses_harness(source) {
        if !listed {
            out.push(
                "imports the shared harness but is not listed in HARNESS_USERS; list it so it \
                 spawns only through the harness"
                    .to_string(),
            );
        }
        for (at, _) in source.match_indices(COMMAND_NEW) {
            let argument = source[at + COMMAND_NEW.len()..].trim_start();
            if !argument.starts_with('"') {
                out.push(format!(
                    "`{COMMAND_NEW}{}` runs a program that is not a string literal; the built \
                     binary is spawned only through the shared harness (`spawn_tui*`, \
                     `spawn_binary_under`, `ttyless_command`, `run_ttyless*`)",
                    argument.split(')').next().unwrap_or_default()
                ));
            }
        }
        for needle in HARNESS_BARE_SPAWNS {
            if source.contains(needle) {
                out.push(format!(
                    "spawns with `{needle}` around the shared harness; use its spawn functions \
                     (`spawn_tui*`, `spawn_binary_under`, `ttyless_command`, `run_ttyless*`) \
                     instead"
                ));
            }
        }
        return out;
    }
    if listed {
        out.push("is listed in HARNESS_USERS but does not import the shared harness".to_string());
    }
    let [spawn_sites, config_sites, cache_sites] = site_counts(source);
    // A file that never spawns the binary is not one of its harnesses: a script
    // harness may hand the script under test its own config dir.
    if spawn_sites == 0 {
        return out;
    }
    if spawn_sites != config_sites || config_sites != cache_sites {
        out.push(format!(
            "{spawn_sites} binary spawn(s), {config_sites} COYOTE_CONFIG_DIR site(s), \
             {cache_sites} COYOTE_CACHE_DIR site(s); every spawn of the binary must pin both dirs"
        ));
    }
    out
}

#[test]
fn harness_users_spawn_only_through_the_harness_and_every_other_spawn_pins_both_dirs() {
    let mut found = Vec::new();
    let mut self_contained = Vec::new();
    for (rel, source) in test_sources() {
        if rel == SUPPORT_BIN {
            continue;
        }
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
        found.extend(
            violations(&name, &source)
                .into_iter()
                .map(|violation| format!("{rel}: {violation}")),
        );
        if !uses_harness(&source) && site_counts(&source)[0] > 0 {
            self_contained.push(rel);
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
    assert_eq!(
        self_contained, OWN_HARNESS_SPAWNERS,
        "the self-contained binary harnesses must be exactly OWN_HARNESS_SPAWNERS"
    );
}

#[test]
fn every_graph_session_harness_spawn_pins_path() {
    let root = support::repo::root();
    for rel in GRAPH_SESSION_HARNESSES {
        let text = support::repo::read_path(&root.join(rel));
        let spawns = text.matches("coyote_command(").count() + text.matches("isolate(").count();
        let pins = text.matches(".env(\"PATH\", pinned_path(").count();
        assert!(
            spawns > 0 && spawns == pins,
            "{rel}: {spawns} coyote_command or isolate spawns but {pins} PATH pins; a \
             graph-session spawn must run with only the binary dir and system shells on PATH"
        );
    }
}

#[test]
fn a_harness_user_spawning_a_non_literal_program_is_named_once() {
    let source = format!("use common::{HARNESS}::*;\n{COMMAND_NEW}&binary).arg(\"--help\");\n");
    let found = violations(HARNESS_USERS[0], &source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains(&format!("`{COMMAND_NEW}&binary`")),
        "{found:?}"
    );
}

#[test]
fn a_harness_user_opening_its_own_pty_is_flagged() {
    let source = format!(
        "use common::{{pty, {HARNESS}::*}};\nlet pty = {}\"bash\");\n",
        HARNESS_BARE_SPAWNS[1]
    );
    let found = violations(HARNESS_USERS[1], &source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(HARNESS_BARE_SPAWNS[1]), "{found:?}");
}

#[test]
fn a_self_contained_suite_pinning_fewer_dirs_than_it_spawns_is_flagged() {
    let source = format!(
        "let a = env!(\"{SPAWN_SITE}\");\nlet b = env!(\"{SPAWN_SITE}\");\ncmd{CONFIG_ENV}, dir);\n"
    );
    let found = violations("self_contained.rs", &source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("2 binary spawn(s), 1 COYOTE_CONFIG_DIR site(s), 0 COYOTE_CACHE_DIR"),
        "{found:?}"
    );
}

#[test]
fn a_harness_user_spawning_only_literal_programs_through_the_harness_is_clean() {
    let source = format!(
        "use common::{{pty, {HARNESS}::*}};\n\
         let out = {COMMAND_NEW}\"git\").arg(\"status\").output();\n\
         let tui = spawn_tui(&dir);\n"
    );
    let found = violations(HARNESS_USERS[2], &source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_file_naming_the_harness_only_in_a_comment_is_not_a_user() {
    let source = format!(
        "//! Mirrors the bash wrapper `tests/common/{HARNESS}.rs` holds.\n\
         // crate::common::{HARNESS} is not imported here.\n\
         let pty = {}\"bash\");\n",
        HARNESS_BARE_SPAWNS[1]
    );
    assert!(!uses_harness(&source));
    let found = violations("lone.rs", &source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn isolate_from_pins_the_dirs_removes_inherited_coyote_keys_only_and_lets_later_vars_win() {
    let dirs = distinct_dirs();
    let mut command = Command::new("true");
    isolate_from(&mut command, &dirs, ["COYOTE_ISOLATION_PROBE", "PATH"]);
    command.env("COYOTE_LATER", "1");
    let envs = envs_of(&command);

    for (key, dir) in expected_pins(&dirs) {
        assert_eq!(
            envs.get(OsStr::new(key)),
            Some(&Some(dir.as_os_str().to_os_string())),
            "isolate_from must set {key} from Dirs"
        );
    }
    let mut set: Vec<&OsStr> = envs
        .iter()
        .filter(|(key, value)| value.is_some() && key.as_os_str() != "COYOTE_LATER")
        .map(|(key, _)| key.as_os_str())
        .collect();
    let mut listed: Vec<&OsStr> = PINNED_VARS.iter().map(OsStr::new).collect();
    set.sort_unstable();
    listed.sort_unstable();
    assert_eq!(
        set, listed,
        "PINNED_VARS must name exactly the vars isolate_from sets"
    );
    assert_eq!(
        envs.get(OsStr::new("COYOTE_ISOLATION_PROBE")),
        Some(&None),
        "isolate_from must remove an inherited COYOTE_* key"
    );
    assert_eq!(
        envs.get(OsStr::new("PATH")),
        None,
        "isolate_from must leave an inherited non-COYOTE_ key alone"
    );
    assert_eq!(
        envs.get(OsStr::new("COYOTE_LATER")),
        Some(&Some(OsString::from("1"))),
        "a variable set after isolate_from must reach the child"
    );
}

#[test]
fn coyote_command_targets_the_built_binary_with_the_dir_pins() {
    let dirs = distinct_dirs();
    let command = coyote_command(&dirs);
    assert_eq!(command.get_program(), support::bin::path());
    let envs = envs_of(&command);
    for (key, dir) in expected_pins(&dirs) {
        assert_eq!(
            envs.get(OsStr::new(key)),
            Some(&Some(dir.as_os_str().to_os_string())),
            "coyote_command must set {key} from Dirs"
        );
    }
}

fn distinct_dirs() -> Dirs {
    let base = env::temp_dir().join("coyote-isolate-from");
    Dirs {
        config: base.join("config"),
        cache: base.join("cache"),
        home: base.join("home"),
        temp: base.join("temp"),
    }
}

fn expected_pins(dirs: &Dirs) -> [(&'static str, &PathBuf); 7] {
    [
        ("COYOTE_CONFIG_DIR", &dirs.config),
        ("COYOTE_CACHE_DIR", &dirs.cache),
        ("HOME", &dirs.home),
        ("USERPROFILE", &dirs.home),
        ("TMPDIR", &dirs.temp),
        ("TMP", &dirs.temp),
        ("TEMP", &dirs.temp),
    ]
}

fn envs_of(command: &Command) -> HashMap<OsString, Option<OsString>> {
    command
        .get_envs()
        .map(|(key, value)| (key.to_os_string(), value.map(OsStr::to_os_string)))
        .collect()
}

#[test]
fn read_path_folds_crlf_to_lf() {
    let dir = env::temp_dir().join(format!("coyote-read-path-{}", process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("crlf.txt");
    fs::write(&file, "one\r\ntwo\r\n").unwrap();

    let text = support::repo::read_path(&file);
    fs::remove_dir_all(&dir).unwrap();

    assert_eq!(text, "one\ntwo\n");
}

// Each site's current DryRunConfig chain against the literal config.yaml
// text that site wrote before it moved to DryRunConfig, both filled in with
// the same placeholder values.
#[test]
fn dry_run_config_renders_each_migrated_fixture_byte_for_byte() {
    let vault_pass = Path::new("/fixture/vault-pass");
    let started = "touch /fixture/STARTED";
    let completed = "touch /fixture/COMPLETED";
    let failed = "touch /fixture/FAILED";
    let interrupted = "touch /fixture/INTERRUPTED";
    let stopped = "touch /fixture/STOPPED";
    let relay_port = 4242;
    let envoy_block = "  envoy_memory:\n    enabled: true\n";
    let mesh_enabled = true;
    let extra_config = "  agent.extra:\n    - name: mark\nmodel_extra: true\n";
    let prefix = "command_prefix: '/'";

    let plain_vault = DryRunConfig::default()
        .vault_password_file(vault_pass)
        .render();
    let plain = DryRunConfig::default().render();
    let command_prefix = |prefix_line: Option<&str>| {
        let mut config = DryRunConfig::default();
        if let Some(line) = prefix_line {
            config = config.setting(line);
        }
        config
            .vault_password_file(vault_pass)
            .quoted_api_key()
            .append("memory: false\nstream: false\n")
            .render()
    };
    let command_prefix_old = |prefix_line: Option<&str>| {
        let prefix_line = prefix_line.map(|l| format!("{l}\n")).unwrap_or_default();
        format!(
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             {prefix_line}\
             vault_password_file: '{vault_pass}'\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             save: false\n\
             memory: false\n\
             stream: false\n",
            vault_pass = vault_pass.display(),
        )
    };

    let sites: [(&str, String, String); 10] = [
        ("envoy_repl Probe::new", plain_vault.clone(), {
            const DRYRUN_CONFIG_TAIL: &str = r#"clients:
  - type: openai
    name: dryrun
    auth: none
    api_key: unused
    models:
      - name: dry-model
        max_input_tokens: 100000
        supports_function_calling: true
save: false
"#;
            format!(
                "model: dryrun:dry-model\ndry_run: true\nvault_password_file: '{}'\n{DRYRUN_CONFIG_TAIL}",
                vault_pass.display()
            )
        }),
        (
            "inspection_flags agent_envoy_build_tools_runs_the_embedded_builtin_and_cleans_up",
            plain_vault.clone(),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{}'\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: unused\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n",
                vault_pass.display()
            ),
        ),
        ("inspection_flags EnvoyProbe::new", plain_vault, {
            const DRYRUN_CONFIG_TAIL: &str = r#"clients:
  - type: openai
    name: dryrun
    auth: none
    api_key: unused
    models:
      - name: dry-model
        max_input_tokens: 100000
        supports_function_calling: true
save: false
"#;
            format!(
                "model: dryrun:dry-model\ndry_run: true\nvault_password_file: '{}'\n{DRYRUN_CONFIG_TAIL}",
                vault_pass.display()
            )
        }),
        (
            "inspection_flags sandbox_mutating_vault_flag_stays_strict",
            plain.clone(),
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: unused\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             save: false\n"
                .to_string(),
        ),
        (
            "inspection_flags probe_strict_mcp_flag",
            plain,
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: unused\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             \x20       supports_function_calling: true\n\
             save: false\n"
                .to_string(),
        ),
        (
            "mesh_autostart_repl Probe::new",
            DryRunConfig::default()
                .vault_password_file(vault_pass)
                .setting("function_calling_support: true")
                .append(&format!(
                    "save_session: false\n\
                     hooks:\n\
                     \x20 mesh.started:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{started}'\n\
                     \x20 mesh.stopped:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{stopped}'\n\
                     mesh:\n\
                     \x20 enabled: {mesh_enabled}\n\
                     \x20 announce: false\n\
                     \x20 rnsd: {{port: {relay_port}}}\n"
                ))
                .render(),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{vault_pass}'\n\
                 function_calling_support: true\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: unused\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n\
                 save_session: false\n\
                 hooks:\n\
                 \x20 mesh.started:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{started}'\n\
                 \x20 mesh.stopped:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{stopped}'\n\
                 mesh:\n\
                 \x20 enabled: {mesh_enabled}\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {relay_port}}}\n",
                vault_pass = vault_pass.display(),
            ),
        ),
        (
            "mesh_envoy_prune_repl Probe::new",
            DryRunConfig::default()
                .vault_password_file(vault_pass)
                .setting("function_calling_support: true")
                .append(&format!(
                    "save_session: false\n\
                     mesh:\n\
                     \x20 enabled: true\n\
                     \x20 announce: false\n\
                     \x20 rnsd: {{port: {relay_port}}}\n\
                     {envoy_block}"
                ))
                .render(),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{vault_pass}'\n\
                 function_calling_support: true\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: unused\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n\
                 save_session: false\n\
                 mesh:\n\
                 \x20 enabled: true\n\
                 \x20 announce: false\n\
                 \x20 rnsd: {{port: {relay_port}}}\n\
                 {envoy_block}",
                vault_pass = vault_pass.display(),
            ),
        ),
        (
            "command_prefix_binary write_fixture without a prefix line",
            command_prefix(None),
            command_prefix_old(None),
        ),
        (
            "command_prefix_binary write_fixture with a prefix line",
            command_prefix(Some(prefix)),
            command_prefix_old(Some(prefix)),
        ),
        (
            "macro_bracketing write_fixture_with",
            DryRunConfig::default()
                .vault_password_file(vault_pass)
                .quoted_api_key()
                .append(&format!(
                    "memory: false\n\
                     stream: false\n\
                     hooks:\n\
                     \x20 agent.started:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{started}'\n\
                     \x20 agent.completed:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{completed}'\n\
                     \x20 agent.failed:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{failed}'\n\
                     \x20 agent.interrupted:\n\
                     \x20   - name: mark\n\
                     \x20     command: '{interrupted}'\n\
                     {extra_config}"
                ))
                .render(),
            format!(
                "model: dryrun:dry-model\n\
                 dry_run: true\n\
                 vault_password_file: '{vault_pass}'\n\
                 clients:\n\
                 \x20 - type: openai\n\
                 \x20   name: dryrun\n\
                 \x20   auth: none\n\
                 \x20   api_key: 'unused'\n\
                 \x20   models:\n\
                 \x20     - name: dry-model\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20       supports_function_calling: true\n\
                 save: false\n\
                 memory: false\n\
                 stream: false\n\
                 hooks:\n\
                 \x20 agent.started:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{started}'\n\
                 \x20 agent.completed:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{completed}'\n\
                 \x20 agent.failed:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{failed}'\n\
                 \x20 agent.interrupted:\n\
                 \x20   - name: mark\n\
                 \x20     command: '{interrupted}'\n\
                 {extra_config}",
                vault_pass = vault_pass.display(),
            ),
        ),
    ];

    for (site, rendered, old) in sites {
        assert_eq!(
            rendered, old,
            "{site}: DryRunConfig must render the config.yaml this site wrote before"
        );
    }
}

/// CI runs the test binaries in two steps split on the `pty` group that
/// `.config/nextest.toml` assigns, so the steps partition every binary only
/// while the workflow's two filters are exact complements, and the group
/// holds every pty suite only while each harness user is listed in it.
#[test]
fn the_ci_test_steps_split_every_binary_on_the_pty_group_and_the_group_lists_every_harness_user() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let nextest = read(&root.join(".config/nextest.toml"));
    let pty_overrides: Vec<&str> = nextest
        .split("[[profile.default.overrides]]")
        .skip(1)
        .filter(|block| block.contains("test-group = \"pty\""))
        .collect();
    assert_eq!(
        pty_overrides.len(),
        1,
        ".config/nextest.toml must assign the pty group in exactly one override"
    );
    let pty_binaries: Vec<&str> = pty_overrides[0]
        .split("binary(")
        .skip(1)
        .filter_map(|rest| rest.split_once(')').map(|(name, _)| name))
        .collect();
    for name in &pty_binaries {
        assert!(
            root.join("tests").join(format!("{name}.rs")).is_file(),
            ".config/nextest.toml lists `binary({name})` but tests/{name}.rs does not exist"
        );
    }
    for user in HARNESS_USERS {
        let name = user.trim_end_matches(".rs");
        assert!(
            pty_binaries.contains(&name),
            "{user} drives a pty but .config/nextest.toml does not put `binary({name})` in the pty group"
        );
    }

    let workflow = read(&root.join(".github/workflows/ci.yaml"));
    let runs: Vec<&str> = workflow
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("cargo nextest run"))
        .collect();
    assert_eq!(
        runs,
        [
            "run: cargo nextest run --all --profile ci -E 'not group(pty)'",
            "run: cargo nextest run --all --profile ci-pty -E 'group(pty)' --no-tests=pass",
        ],
        "the CI test steps must be the complementary pty-group filters over --all"
    );
    let pty_step = workflow
        .split("- name: Test (pty suites)")
        .nth(1)
        .and_then(|rest| rest.split("- name:").next())
        .expect("ci.yaml has a `Test (pty suites)` step");
    assert!(
        pty_step.contains("if: success() || failure()"),
        "the pty step must run whether or not the main test step passed"
    );
}

/// An override filter naming an exact test path matches nothing once that
/// test is renamed or moved, and nextest says nothing about it, so the test
/// it isolates would quietly run beside the others again.
#[test]
fn every_exact_test_path_in_a_nextest_override_names_a_test_that_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let nextest = read(&root.join(".config/nextest.toml"));
    let mut checked = 0;
    for block in nextest.split("[[profile.default.overrides]]").skip(1) {
        let filters: String = block
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let mut pieces = filters.split("test(=");
        let mut before = pieces.next().unwrap_or_default();
        for rest in pieces {
            let (path, _) = rest
                .split_once(')')
                .expect("a `test(=` filter in .config/nextest.toml is closed");
            let binary = before
                .rsplit_once("binary(")
                .and_then(|(_, name)| name.split_once(')'))
                .map(|(name, _)| name)
                .unwrap_or_else(|| {
                    panic!(
                        ".config/nextest.toml filters `test(={path})` with no binary() before it"
                    )
                });
            let source = read(&root.join("tests").join(format!("{binary}.rs")));
            let segments: Vec<&str> = path.split("::").collect();
            let (name, modules) = segments.split_last().expect("a test path has a name");
            for module in modules {
                assert!(
                    source.contains(&format!("mod {module} {{")),
                    ".config/nextest.toml filters `test(={path})` but tests/{binary}.rs has no \
                     `mod {module}`"
                );
            }
            assert!(
                source.contains(&format!("fn {name}(")),
                ".config/nextest.toml filters `test(={path})` but tests/{binary}.rs has no \
                 `fn {name}(`"
            );
            checked += 1;
            before = rest;
        }
    }
    assert!(
        checked >= 2,
        "expected the two run-alone tests in .config/nextest.toml, found {checked} exact paths"
    );
}

/// The pty harness caps the threads of a `cargo test` process that drive a
/// pty at once, the cap nextest's `pty` group applies across processes, so
/// both runners give a pty test the same neighbours.
#[test]
fn the_harness_pty_slot_count_equals_the_nextest_pty_group_cap() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let harness = read(&root.join("tests/common/pty.rs"));
    let slots = harness
        .lines()
        .find_map(|line| line.trim().strip_prefix("const PTY_SLOTS: usize = "))
        .and_then(|rest| rest.strip_suffix(';'))
        .expect("tests/common/pty.rs declares `const PTY_SLOTS: usize = N;`");
    let nextest = read(&root.join(".config/nextest.toml"));
    let group = format!("pty = {{ max-threads = {slots} }}");
    assert!(
        table_lines(&nextest, "[test-groups]").contains(&group.as_str()),
        ".config/nextest.toml [test-groups] must set `{group}` to match PTY_SLOTS in \
         tests/common/pty.rs"
    );
}

/// The local vault resolves under `XDG_CONFIG_HOME` before `HOME`, so a
/// shared environment that left it inherited would give every test on a
/// runner exporting it the same vault file.
#[test]
fn the_shared_environment_keeps_xdg_config_home_under_the_test_dir() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let harness = read(&root.join(format!("tests/common/{HARNESS}.rs")));
    let base_env = harness
        .split("pub fn base_env(")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .unwrap_or_else(|| panic!("tests/common/{HARNESS}.rs defines `pub fn base_env(`"));
    assert!(
        base_env.contains(".env(\"XDG_CONFIG_HOME\", dir.join("),
        "base_env in tests/common/{HARNESS}.rs must set XDG_CONFIG_HOME under the test dir"
    );
}

/// `cargo test` exits 0 when its filter matches nothing, so the CI step
/// proving the debug-only hooks are off in a build without debug
/// assertions proves something only while a test under that filter
/// exists in that build.
#[test]
fn the_ci_nodebug_step_runs_and_its_filter_still_names_a_nodebug_test() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = read(&root.join(".github/workflows/ci.yaml"));
    let step = workflow
        .split("- name: Test (debug-only hooks off without debug assertions)")
        .nth(1)
        .and_then(|rest| rest.split("- name:").next())
        .expect("ci.yaml has a `Test (debug-only hooks off without debug assertions)` step");
    let lines: Vec<&str> = step
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let filter = "debug_timing";
    let run = format!("run: cargo test --profile nodebug --bin coyote {filter}");
    assert_eq!(
        lines,
        [
            "if: (success() || failure()) && runner.os == 'Linux'",
            run.as_str(),
        ],
        "the nodebug step must run on the Linux leg whether or not the earlier steps passed"
    );

    let tui_mod = read(&root.join("src/tui/mod.rs"));
    assert!(
        tui_mod
            .lines()
            .any(|line| line.trim() == format!("mod {filter};")),
        "src/tui/mod.rs must declare `mod {filter};` so its tests' paths hold the CI filter"
    );
    let source = read(&root.join(format!("src/tui/{filter}.rs")));
    let nodebug_module = source
        .split("#[cfg(all(test, not(debug_assertions)))]")
        .nth(1)
        .filter(|rest| rest.trim_start().starts_with("mod "))
        .unwrap_or_else(|| {
            panic!(
                "src/tui/{filter}.rs must hold a `#[cfg(all(test, not(debug_assertions)))]` test \
                 module"
            )
        });
    assert!(
        nodebug_module.contains("#[test]") && nodebug_module.contains("fn "),
        "the nodebug module in src/tui/{filter}.rs declares no test, so the CI step runs 0 tests"
    );

    let cargo = read(&root.join("Cargo.toml"));
    for profile in ["[profile.nodebug]", "[profile.release]"] {
        assert!(
            table_lines(&cargo, profile).contains(&"debug-assertions = false"),
            "Cargo.toml {profile} must set `debug-assertions = false`, or the debug-only hooks \
             stay compiled in"
        );
    }
    let nextest = read(&root.join(".config/nextest.toml"));
    assert!(
        table_lines(&nextest, "[profile.ci-pty]").contains(&"test-threads = 2"),
        ".config/nextest.toml [profile.ci-pty] must set `test-threads = 2`"
    );
}

/// The trimmed lines of the TOML table opened by `header`, up to the next
/// table header.
fn table_lines<'a>(toml: &'a str, header: &str) -> Vec<&'a str> {
    toml.lines()
        .map(str::trim)
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .collect()
}
