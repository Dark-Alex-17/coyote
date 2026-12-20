//! Pins how the integration suites spawn the real binary, read from the
//! harness sources themselves (the suites under `tests/` and the shared
//! modules under `tests/common/`). Two rules:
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
//! 2. Every other file (a self-contained harness that spawns the binary
//!    itself, and the shared harness) pins both dirs at every spawn: per
//!    file, the spawn sites, the `COYOTE_CONFIG_DIR` sites and the
//!    `COYOTE_CACHE_DIR` sites count the same, so nothing a test run
//!    spawns lands in the developer's real config or cache.
//!
//! The list is also the census: the set of files under `tests/` whose
//! code names the shared harness must equal it, so a new importer has to
//! be listed (and so put under the first rule) and a listed file that
//! stops importing is noticed. A file names the harness when the module
//! name appears outside comments and `mod` declarations, whichever path
//! it is reached by (`use common::{pty, tui_harness::*}`,
//! `crate::common::tui_harness`, `super::tui_harness`).

use std::fs;
use std::path::{Path, PathBuf};

// Every needle is spelled in halves so this file's own source matches
// none of them when the scan reaches it.
const SPAWN_SITE: &str = concat!("CARGO_BIN_EXE_", "coyote");
const CONFIG_ENV: &str = ".env(\"COYOTE_CONFIG_DIR\"";
const CACHE_ENV: &str = ".env(\"COYOTE_CACHE_DIR\"";
const HARNESS: &str = concat!("tui_", "harness");
const COMMAND_NEW: &str = concat!("Command::", "new(");
const BARE_SPAWNS: [&str; 2] = [
    concat!("env!(\"CARGO_BIN_", "EXE_"),
    concat!("Pty::", "spawn("),
];
const HARNESS_USERS: [&str; 11] = [
    "editor_setting_usage.rs",
    "mesh_autostart_tui.rs",
    "theme_setting_usage.rs",
    "tui_composer_and_queue.rs",
    "tui_lifecycle_and_signals.rs",
    "tui_modals.rs",
    "tui_palette_and_rewind.rs",
    "tui_pager_and_roster.rs",
    "tui_sub_todos.rs",
    "tui_tools.rs",
    "tui_usage_probe.rs",
];
// Files that spawn the binary outside the shared harness's import: 16
// self-contained suites plus the shared harness itself.
// Files with no spawn are skipped before they are counted, so this is the
// number of spawning files, not of files scanned.
// A floor rather than an exact count, so adding a suite does not require
// touching this pin.
const SELF_CONTAINED_FLOOR: usize = 17;
const PATH_PIN: &str = ".env(\"PATH\", pinned_path(";
const MEMORY_ROOT_SCRUB: &str = ".env_remove(TEST_WORKSPACE_MEMORY_ROOT_ENV)";
const MEMORY_ROOT_MIRROR: &str = "const TEST_WORKSPACE_MEMORY_ROOT_ENV: &str = ";
/// The spellings a harness uses to build a command around the binary.
const BINARY_COMMANDS: [&str; 3] = [
    "Command::new(binary)",
    "Command::new(COYOTE_BIN)",
    "Command::new(env!(",
];

/// The graph-session harnesses run fixture hooks and scripts through the
/// binary, so on top of the dir pins every spawn there pins PATH and scrubs
/// the unit-test workspace-memory override.
const GRAPH_SESSION_HARNESSES: [&str; 2] = [
    "graph_session_block_binary.rs",
    "graph_session_repl_binary.rs",
];

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).expect("tests dir is readable") {
        let path = entry.expect("tests dir entry").path();
        if path.is_dir() {
            out.extend(rust_sources(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    out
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
        for needle in BARE_SPAWNS {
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
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut found = Vec::new();
    let mut self_contained = Vec::new();
    for path in rust_sources(&tests_dir) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let source = read(&path);
        found.extend(
            violations(&name, &source)
                .into_iter()
                .map(|violation| format!("{}: {violation}", path.display())),
        );
        if !uses_harness(&source) && site_counts(&source)[0] > 0 {
            self_contained.push(name);
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
    assert!(
        self_contained.len() >= SELF_CONTAINED_FLOOR,
        "expected the known self-contained binary harnesses to be scanned, found {self_contained:?}"
    );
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
        BARE_SPAWNS[1]
    );
    let found = violations(HARNESS_USERS[1], &source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(BARE_SPAWNS[1]), "{found:?}");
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
        BARE_SPAWNS[1]
    );
    assert!(!uses_harness(&source));
    let found = violations("lone.rs", &source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn every_graph_session_harness_spawn_pins_path_and_scrubs_the_memory_root_override() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let memory_source = fs::read_to_string(root.join("src/config/memory.rs"))
        .expect("src/config/memory.rs is readable");
    let source_name = memory_source
        .lines()
        .find_map(|line| {
            line.split_once("WORKSPACE_MEMORY_ROOT_TEST_ENV: &str = ")
                .map(|(_, value)| value.trim_end_matches(';'))
        })
        .expect("src/config/memory.rs declares the workspace-memory root override");
    for name in GRAPH_SESSION_HARNESSES {
        let path = root.join("tests").join(name);
        let source =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let spawn_sites = source.matches(SPAWN_SITE).count();
        let command_sites: usize = BINARY_COMMANDS
            .iter()
            .map(|command| source.matches(command).count())
            .sum();
        let path_sites = source.matches(PATH_PIN).count();
        let scrub_sites = source.matches(MEMORY_ROOT_SCRUB).count();
        assert!(
            spawn_sites > 0
                && spawn_sites == command_sites
                && command_sites == path_sites
                && path_sites == scrub_sites,
            "{name}: {spawn_sites} binary spawn(s), {command_sites} binary command(s), \
             {path_sites} PATH pin(s), {scrub_sites} memory-root scrub(s); every spawn must pin \
             PATH and scrub the override"
        );
        let mirror = format!("{MEMORY_ROOT_MIRROR}{source_name};");
        assert!(
            source.contains(&mirror),
            "{name} must declare `{mirror}` to mirror src/config/memory.rs"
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
