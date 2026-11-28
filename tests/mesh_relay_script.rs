//! Runs `scripts/mesh-relay.sh` the way an operator runs it: a child `bash` under a
//! throwaway HOME, judged by exit code, output and what lands on disk. Nothing here
//! installs rnsd or touches a service manager: either the dry run is used, or a stand-in
//! `rnsd` is seeded into `BIN_DIR` so the script takes its reuse path and only the
//! config step runs. The static text checks live in `scripts_pins.rs`; the install
//! ladder and the service managers are exercised by the `scripts` CI job and by hand on
//! a VM.
//!
//! Unix only, like the script. Without `bash` on PATH the tests print `skipping:`;
//! `COYOTE_TEST_BASH` names another interpreter to run them under.
#![cfg(unix)]

mod support;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::ops::Deref;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use support::{
    relay_cases::{CASES, Entries, PROPAGATION_NODE_POINTER, RelayCase, SERVES_COYOTE, ToolPath},
    script::{self, current_uid, on_path, run, running_as_root},
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn script() -> PathBuf {
    repo_root().join("scripts").join("mesh-relay.sh")
}

/// The shared throwaway HOME, named for this script and able to run it.
struct Home(script::Home);

impl Home {
    fn new(label: &str) -> Self {
        Home(script::Home::new("coyote-mesh-relay", label))
    }

    /// The script, with `--allow-root` appended when the test process is root so a
    /// root-run CI container exercises the same paths.
    fn relay(&self, bash: &Path, args: &[&str]) -> Command {
        let mut cmd = self.relay_as_given(bash, args);
        if running_as_root() {
            cmd.arg("--allow-root");
        }
        cmd
    }

    /// The script with exactly `args`, never adding `--allow-root`.
    fn relay_as_given(&self, bash: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(bash);
        cmd.arg(script())
            .args(args)
            .current_dir(repo_root())
            .env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.config_home())
            .env("BIN_DIR", self.bin_dir())
            .env_remove("COYOTE_CONFIG_DIR");
        cmd
    }
}

impl Deref for Home {
    type Target = script::Home;

    fn deref(&self) -> &script::Home {
        &self.0
    }
}

/// The shared hand-picked tools dir, seeded with what every run of this script needs.
struct Tools(script::Tools);

impl Tools {
    /// The coreutils every run of the script reaches for, so a scenario only adds
    /// the installers it wants the ladder to see (`sed` escapes the plist's XML,
    /// `readlink` finds who owns an older rnsd, `tail` prints the log on exit 3).
    const BASE: [&'static str; 20] = [
        "sh", "uname", "id", "mktemp", "mkdir", "rm", "rmdir", "dirname", "basename", "chmod",
        "mv", "cp", "ln", "cat", "head", "tail", "grep", "sleep", "sed", "readlink",
    ];

    fn new(home: &Home) -> Self {
        Tools(script::Tools::new(home, &Self::BASE))
    }

    /// A `uname` whose `-s` answers `os`; every other call runs the real one.
    fn uname_answering(&self, os: &str) -> &Self {
        write_uname_shim(&self.path().join("uname"), os);
        self
    }
}

impl Deref for Tools {
    type Target = script::Tools;

    fn deref(&self) -> &script::Tools {
        &self.0
    }
}

/// What the stand-ins recorded, one invocation per line.
fn recorded(log: &Path) -> String {
    fs::read_to_string(log).unwrap_or_default()
}

/// Writes a `uname` at `path` whose `-s` answers `os`; every other call runs the real one.
fn write_uname_shim(path: &Path, os: &str) {
    let real = on_path("uname").expect("uname on PATH");
    let _ = fs::remove_file(path);
    fs::write(
        path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = -s ]; then echo {os}; else exec \"{}\" \"$@\"; fi\n",
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A PATH that starts with a shim directory under the HOME holding a `uname` whose `-s`
/// answers `os` and a `launchctl` that reports nothing loaded, so a developer Mac with
/// a live agent plans the same way as a Linux runner. The rest of the real PATH follows.
fn shimmed_path(home: &Home, os: &str) -> std::ffi::OsString {
    let shim_dir = home.path().join("shim");
    fs::create_dir_all(&shim_dir).unwrap();
    write_uname_shim(&shim_dir.join("uname"), os);
    let launchctl = shim_dir.join("launchctl");
    fs::write(&launchctl, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();
    env::join_paths(
        std::iter::once(shim_dir).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

/// The line a macOS run prints after bootstrapping the agent.
const FIREWALL_POINTER: &str = "If macOS asks whether Python may accept incoming connections, allow it, or the LAN interface stays silent (AutoInterface: 'No multicast echoes received'); System Settings > Network > Firewall > Options. Nodes using only the loopback relay are unaffected.";

/// Tests that bind or probe 127.0.0.1:4242 run one at a time; the test threads are
/// otherwise parallel and one test's listener would answer another's readiness probe.
/// The systemd scenarios (Linux) and the launchd real run reach the readiness wait
/// with fakes.
fn hold_loopback_4242() -> MutexGuard<'static, ()> {
    static PORT: Mutex<()> = Mutex::new(());
    PORT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The script hard-codes 4242; a host that already has a listener there cannot run the
/// readiness scenarios, and the test says so instead of failing.
fn loopback_4242_in_use() -> bool {
    let addr = "127.0.0.1:4242".parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// For a scenario whose readiness wait only needs 4242 open: a listener of its own, or
/// `Some(None)` when one is already there (a developer's rnsd). `None` when 4242 can be
/// neither found open nor bound.
fn loopback_4242_open() -> Option<Option<TcpListener>> {
    if loopback_4242_in_use() {
        return Some(None);
    }
    TcpListener::bind("127.0.0.1:4242").ok().map(Some)
}

/// Files directly under `dir`, sorted, so a "no temp file left behind" check can
/// name the stray.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|read| {
            read.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write_with_parents(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// What one row of `CASES` left behind, for the checks a row cannot carry as data.
struct Outcome {
    case: &'static RelayCase,
    stdout: String,
    elapsed: Duration,
    home: Home,
}

impl Outcome {
    /// What the row's stand-ins recorded. Only a row with stand-ins on PATH has a log.
    fn calls(&self) -> String {
        assert!(
            matches!(self.case.tools, ToolPath::Only { fakes, .. } if !fakes.is_empty()),
            "{}: the row puts no stand-ins on PATH, so nothing records calls",
            self.case.name
        );
        fs::read_to_string(self.home.path().join("calls.log")).unwrap()
    }
}

/// The outcome of the row `name`, or `None` when there was no bash to run the rows.
fn row<'a>(outcomes: &'a [Outcome], name: &str) -> Option<&'a Outcome> {
    if outcomes.is_empty() {
        return None;
    }
    let found = outcomes.iter().find(|outcome| outcome.case.name == name);
    Some(found.unwrap_or_else(|| panic!("no row {name}")))
}

/// The interpreter every test in this file runs the script under: `COYOTE_TEST_BASH`
/// when set, so a run can pin a particular bash, else the `bash` on PATH.
fn rows_bash() -> Option<PathBuf> {
    bash_from(env::var_os("COYOTE_TEST_BASH"))
}

/// The interpreter `pinned`, a value of `COYOTE_TEST_BASH`, selects: that path when it is
/// set and not empty (it must exist), else the `bash` on PATH. `None`, after printing
/// `skipping:`, when it is unset or empty and there is no bash on PATH.
fn bash_from(pinned: Option<OsString>) -> Option<PathBuf> {
    match pinned.filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.exists(),
                "COYOTE_TEST_BASH is {}, which does not exist",
                path.display()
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

/// `rows_bash()`, or `skipping:` printed and the test returned.
macro_rules! pinned_bash_or_skip {
    () => {
        match rows_bash() {
            Some(bash) => bash,
            None => return,
        }
    };
}

/// Runs the rows of `CASES` that name `test`, each under a HOME of its own, and checks
/// what each row states. Empty when there is no bash to run them under.
fn relay_rows(test: &str) -> Vec<Outcome> {
    let cases: Vec<&'static RelayCase> = CASES.iter().filter(|case| case.test == test).collect();
    assert!(!cases.is_empty(), "no row in CASES names {test}");
    let Some(bash) = rows_bash() else {
        return Vec::new();
    };
    cases
        .into_iter()
        .map(|case| run_case(&bash, case))
        .collect()
}

fn run_case(bash: &Path, case: &'static RelayCase) -> Outcome {
    let name = case.name;
    let home = Home::new(name);
    if case.seed_rnsd {
        home.seed_rnsd();
    }
    let config = home.path().join(case.seed_at.relative());
    if let Some(text) = &case.seed_config {
        write_with_parents(&config, &text.render());
    }
    for (relative, text) in case.seed_files {
        write_with_parents(&home.path().join(relative), text);
    }
    let path = match case.tools {
        ToolPath::Inherited => None,
        ToolPath::Shimmed { os } => Some(shimmed_path(&home, os)),
        ToolPath::Only { os, fakes } => {
            let tools = Tools::new(&home);
            if let Some(os) = os {
                tools.uname_answering(os);
            }
            let log = home.path().join("calls.log");
            if !fakes.is_empty() {
                fs::write(&log, "").unwrap();
            }
            for fake in fakes {
                tools.fake(fake.name, &log, fake.body);
            }
            Some(tools.path().as_os_str().to_owned())
        }
    };
    let fill = |text: &str| {
        text.replace("{home}", &home.path().display().to_string())
            .replace("{config}", &config.display().to_string())
            .replace("{bin_dir}", &home.bin_dir().display().to_string())
            .replace("{tools}", &home.path().join("tools").display().to_string())
            .replace("{repo}", &repo_root().display().to_string())
            .replace("{uid}", current_uid())
    };
    let command = |flags: &[&str]| {
        let args: Vec<String> = flags.iter().map(|flag| fill(flag)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut cmd = if case.allow_root_when_root {
            home.relay(bash, &args)
        } else {
            home.relay_as_given(bash, &args)
        };
        if let Some(path) = &path {
            cmd.env("PATH", path);
        }
        for (key, value) in case.env {
            cmd.env(key, fill(value));
        }
        for key in case.env_remove {
            cmd.env_remove(key);
        }
        cmd
    };

    for flags in case.before {
        let (code, out, err) = run(&mut command(flags));
        assert_eq!(
            code, 0,
            "{name}: the earlier run {flags:?}: stdout:\n{out}\nstderr:\n{err}"
        );
    }
    if matches!(case.tools, ToolPath::Only { fakes, .. } if !fakes.is_empty()) {
        fs::write(home.path().join("calls.log"), "").unwrap();
    }
    let kept: Vec<(PathBuf, Vec<u8>)> = case
        .unchanged_files
        .iter()
        .map(|relative| {
            let file = home.path().join(relative);
            let bytes = fs::read(&file).unwrap_or_else(|e| panic!("{name}: {relative}: {e}"));
            (file, bytes)
        })
        .collect();
    let entries_before = home.entries();

    let started = Instant::now();
    let (code, stdout, stderr) = run(&mut command(case.flags_sh));
    let elapsed = started.elapsed();

    assert_eq!(
        code, case.exit,
        "{name}: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for needle in case.stdout_substrings.iter().map(|needle| fill(needle)) {
        assert!(
            stdout.contains(&needle),
            "{name}: stdout lacks {needle:?}:\n{stdout}"
        );
    }
    for absent in case.stdout_absent.iter().map(|absent| fill(absent)) {
        assert!(
            !stdout.contains(&absent),
            "{name}: stdout holds {absent:?}:\n{stdout}"
        );
    }
    for (needle, times) in case.stdout_counts {
        let needle = fill(needle);
        assert_eq!(
            stdout.matches(&needle).count(),
            *times,
            "{name}: how often stdout holds {needle:?}:\n{stdout}"
        );
    }
    let tail: String = case.stdout_tail.iter().map(|piece| fill(piece)).collect();
    assert!(
        stdout.ends_with(&tail),
        "{name}: stdout does not end with {tail:?}:\n{stdout}"
    );
    if case.stdout_empty {
        assert!(stdout.is_empty(), "{name}: stdout is not empty:\n{stdout}");
    }
    for needle in case.stderr_substrings.iter().map(|needle| fill(needle)) {
        assert!(
            stderr.contains(&needle),
            "{name}: stderr lacks {needle:?}:\n{stderr}"
        );
    }
    for absent in case.stderr_absent.iter().map(|absent| fill(absent)) {
        assert!(
            !stderr.contains(&absent),
            "{name}: stderr holds {absent:?}:\n{stderr}"
        );
    }
    if let Some(expected) = case.stderr_equals {
        assert_eq!(stderr, fill(expected), "{name}: stdout:\n{stdout}");
    }
    if case.stderr_empty {
        assert!(stderr.is_empty(), "{name}: stderr is not empty:\n{stderr}");
    }
    for (file, bytes) in &kept {
        assert_eq!(
            &fs::read(file).unwrap(),
            bytes,
            "{name}: the run changed {}",
            file.display()
        );
    }
    for relative in case.absent_paths {
        assert!(
            !home.path().join(relative).exists(),
            "{name}: the run created {relative}"
        );
    }
    match case.entries {
        Entries::Unchecked => {}
        Entries::Exactly(expected) => {
            assert_eq!(
                home.entries(),
                expected,
                "{name}: the HOME holds other entries"
            )
        }
        Entries::Unchanged => {
            assert_eq!(
                home.entries(),
                entries_before,
                "{name}: the run changed the HOME"
            )
        }
    }
    Outcome {
        case,
        stdout,
        elapsed,
        home,
    }
}

/// Every row of `CASES` runs: the test it names is in this file and hands that name to
/// `relay_rows`. Attributes may sit between its `#[test]` and its `fn`.
#[test]
fn every_relay_case_is_run_by_the_test_it_names() {
    let source = include_str!("mesh_relay_script.rs");
    let mut names: Vec<&str> = CASES.iter().map(|case| case.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), CASES.len(), "two rows in CASES share a name");
    for case in CASES {
        let header = format!("\nfn {}() {{\n", case.test);
        let start = source
            .find(&header)
            .unwrap_or_else(|| panic!("{}: no fn {}", case.name, case.test));
        let is_test = source[..start]
            .lines()
            .rev()
            .take_while(|line| line.starts_with("#["))
            .any(|line| line == "#[test]");
        assert!(is_test, "{}: {} is not a #[test]", case.name, case.test);
        let body = &source[start + header.len()..];
        let end = body.find("\n}\n").unwrap_or_else(|| {
            panic!(
                "{}: {} has no closing brace at the start of a line",
                case.name, case.test
            )
        });
        let body = &body[..end];
        assert!(
            body.contains("relay_rows(") && body.contains(&format!("\"{}\"", case.test)),
            "{}: {} does not run its rows",
            case.name,
            case.test
        );
    }
}

/// A pinned interpreter is the one that runs the script: a stand-in that logs its
/// arguments before handing them to the real bash runs a row through to its checks.
#[test]
fn a_pinned_interpreter_runs_the_rows() {
    let Some(real) = script::bash() else {
        eprintln!("skipping: no `bash` on PATH");
        return;
    };
    let dir = Home::new("pinned-bash");
    let log = dir.path().join("interpreter.log");
    let stand_in = dir.path().join("bash");
    fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexec \"{}\" \"$@\"\n",
            log.display(),
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
    let bash = bash_from(Some(stand_in.clone().into_os_string())).unwrap();
    assert_eq!(bash, stand_in);

    let case = CASES.iter().find(|case| case.name == "freebsd").unwrap();
    run_case(&bash, case);
    let lines = fs::read_to_string(&log).unwrap();
    assert!(
        lines.starts_with(&format!("{} --no-service", script().display())),
        "the stand-in did not run the script:\n{lines}"
    );
}

#[test]
fn an_empty_pinned_interpreter_falls_back_to_the_bash_on_path() {
    assert_eq!(bash_from(Some(OsString::new())), script::bash());
    assert_eq!(bash_from(None), script::bash());
}

#[test]
#[should_panic(expected = "COYOTE_TEST_BASH is")]
fn a_pinned_interpreter_that_does_not_exist_panics() {
    let dir = Home::new("pinned-bash-missing");
    bash_from(Some(dir.path().join("no-such-bash").into_os_string()));
}

#[test]
fn the_dry_run_prints_the_whole_plan_and_creates_nothing() {
    relay_rows("the_dry_run_prints_the_whole_plan_and_creates_nothing");
}

/// The heartbeat comment the pins read in the script source reaches the config the
/// script actually writes (and the dry-run plan), byte for byte as `scripts/reticulum.config.tmpl`
/// carries it, right under `enable_transport = True`; and neither output sets
/// `announce_rate_target` or `announce_rate_grace`, so a relay built by the script keeps
/// Reticulum's hourly default the comment describes.
#[test]
fn the_written_config_carries_the_heartbeat_comment_and_leaves_the_announce_rate_alone() {
    let template = fs::read_to_string(repo_root().join("scripts/reticulum.config.tmpl")).unwrap();
    let reference = heartbeat_block(&template);
    assert!(
        reference.iter().any(|line| line.contains("hourly"))
            && reference
                .iter()
                .any(|line| line.contains("DEFAULT_AR_TARGET")),
        "the template block names the hourly heartbeat and Reticulum's constant: {reference:#?}"
    );

    for outcome in relay_rows(
        "the_written_config_carries_the_heartbeat_comment_and_leaves_the_announce_rate_alone",
    ) {
        let (text, what) = if outcome.case.flags_sh.contains(&"--dry-run") {
            (outcome.stdout.clone(), "dry-run plan")
        } else {
            let config = outcome.home.path().join(outcome.case.seed_at.relative());
            (fs::read_to_string(config).unwrap(), "written config")
        };
        assert_eq!(
            heartbeat_block(&text),
            reference,
            "the {what}'s heartbeat comment differs from the template's:\n{text}"
        );
        assert_no_announce_rate_setting(&text, what);
    }
}

/// The run of `#` comment lines right after `enable_transport = True` (blank lines between
/// skipped), trimmed, as the scripts pin reads it.
fn heartbeat_block(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|line| *line == "enable_transport = True")
        .unwrap_or_else(|| panic!("no `enable_transport = True` in:\n{text}"));
    lines[at + 1..]
        .iter()
        .skip_while(|line| line.is_empty())
        .take_while(|line| line.starts_with('#'))
        .map(|line| line.to_string())
        .collect()
}

/// No uncommented line of `text` assigns an announce-rate key: Reticulum reads
/// `announce_rate_target`, `announce_rate_grace` and `announce_rate_penalty` only as
/// interface settings, so any such assignment would lower or alter the hourly default.
fn assert_no_announce_rate_setting(text: &str, what: &str) {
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

/// A reader whose host already has a hand-written Reticulum config is told to merge the
/// script's settings by hand, so the printed advice must carry the shared-instance keys
/// every `type: local` session attaches through, consecutive and in the written order,
/// next to the 4242 listener the remote rungs keep; the file itself stays untouched. This
/// config has no listener on 4242, so the run stops there with exit 2 and says why.
#[test]
fn an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener() {
    for outcome in relay_rows(
        "an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener",
    ) {
        let out = &outcome.stdout;
        let advice = &out[out.find("already exists, not touched").unwrap()..];
        assert!(
            advice.contains(
                "share_instance = Yes\nshared_instance_port = 37428\ninstance_name = default\n"
            ),
            "the merge advice lacks the consecutive shared-instance keys:\n{advice}"
        );
        for needle in [
            "type = TCPServerInterface",
            "listen_ip = 127.0.0.1",
            "listen_port = 4242",
        ] {
            assert!(
                advice.contains(needle),
                "the merge advice lacks {needle:?}:\n{advice}"
            );
        }
    }
}

/// An existing `~/.config/reticulum/config` that carries neither the 4242 listener nor
/// `enable_transport` stops the run with exit 2 right after the printed stanzas, on a real
/// run and a dry run, on Linux and macOS: no unit or plist is written, no service manager is
/// called and nothing waits for a port. The explanation names the path and both gaps, and
/// the public hosts the config dials are counted in a note.
#[test]
fn a_config_that_cannot_serve_coyote_stops_with_exit_2_before_any_service_step() {
    for outcome in
        relay_rows("a_config_that_cannot_serve_coyote_stops_with_exit_2_before_any_service_step")
    {
        assert_eq!(
            outcome.calls(),
            "",
            "{}: no service manager is called",
            outcome.case.name
        );
    }
}

/// One gap at a time: a config with the listener but transport off, and one with transport
/// on but no listener rnsd would open on 127.0.0.1:4242 (another port, switched off, never
/// switched on, bound to a LAN address or to a device), each stop with exit 2 and name only
/// what is missing. Transport counts only in the `[reticulum]` section.
#[test]
fn a_config_missing_one_of_the_listener_or_transport_names_only_that_gap() {
    relay_rows("a_config_missing_one_of_the_listener_or_transport_names_only_that_gap");
}

/// The spellings rnsd reads as the same listener and transport serve Coyote: any true value
/// ConfigObj accepts, in any case, for `enabled`, `interface_enabled` and `enable_transport`;
/// `port` in place of `listen_port` (it wins when both are set); and a listen_ip that still
/// binds loopback.
#[test]
fn a_config_rnsd_reads_as_the_same_listener_and_transport_serves_coyote() {
    relay_rows("a_config_rnsd_reads_as_the_same_listener_and_transport_serves_coyote");
}

/// A config that serves Coyote proceeds as before, and still counts the public hosts it
/// dials, in the singular for one; with none, the note is not printed.
#[test]
fn a_config_that_serves_coyote_proceeds_and_counts_the_public_nodes_it_dials() {
    relay_rows("a_config_that_serves_coyote_proceeds_and_counts_the_public_nodes_it_dials");
}

/// `--relay` on the config the script wrote puts the `[[Team Relay]]` stanza in the file,
/// atomically and owner-only, and restarts the running service so it dials it; a second
/// relay replaces the stanza, leaving the file as a fresh run with that relay writes it;
/// the same relay again changes nothing and restarts nothing.
#[test]
fn relay_on_the_scripts_own_config_replaces_the_stanza_and_restarts_the_linux_service() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    let Some(_listener) = loopback_4242_open() else {
        eprintln!("skipping: cannot bind 127.0.0.1:4242");
        return;
    };
    let home = Home::new("relay-append");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Linux")
        .fake("systemctl", &log, "exit 0");
    let config = home.reticulum_config();

    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--relay", "192.168.0.84:4244"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Added [[Team Relay]] -> 192.168.0.84:4244 to {} and restarted coyote-rnsd.",
            config.display()
        )),
        "{out}"
    );
    assert!(!out.contains("already exists, not touched"), "{out}");
    let text = fs::read_to_string(&config).unwrap();
    assert_eq!(text.matches("[[Team Relay]]").count(), 1, "{text}");
    assert!(
        text.contains("    target_host = 192.168.0.84\n    target_port = 4244\n"),
        "{text}"
    );
    assert_eq!(mode_of(&config), 0o600);
    assert_eq!(
        names_in(config.parent().unwrap()),
        vec!["config".to_string()]
    );
    assert!(
        recorded(&log).contains("systemctl --user restart coyote-rnsd\n"),
        "{}",
        recorded(&log)
    );
    assert!(
        out.ends_with(&format!(
            "[coyote-mesh] Next: start coyote and run `.mesh on`\n{PROPAGATION_NODE_POINTER}"
        )),
        "a --relay run ends with the propagation-node pointer:\n{out}"
    );
    let (code, plain, _) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(
        !plain.contains("mesh.propagation_nodes"),
        "a run without --relay does not point at it:\n{plain}"
    );

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--relay", "relay.example.org:4965"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Added [[Team Relay]] -> relay.example.org:4965 to {} and restarted coyote-rnsd.",
            config.display()
        )),
        "{out}"
    );
    let fresh = Home::new("relay-append-fresh");
    fresh.seed_rnsd();
    let (code, _, _) = run(&mut fresh.relay(
        &bash,
        &["--no-service", "--relay", "relay.example.org:4965"],
    ));
    assert_eq!(code, 0);
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        fs::read_to_string(fresh.reticulum_config()).unwrap(),
        "the replaced stanza leaves the file as a fresh run with that relay writes it"
    );
    assert!(recorded(&log).contains("systemctl --user restart coyote-rnsd\n"));

    fs::write(&log, "").unwrap();
    let before = fs::read(&config).unwrap();
    let (code, out, _) = run(home
        .relay(&bash, &["--relay", "relay.example.org:4965"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(!out.contains("Added [[Team Relay]]"), "{out}");
    assert!(
        out.contains("coyote-rnsd is already running; not restarted"),
        "{out}"
    );
    assert_eq!(fs::read(&config).unwrap(), before);
    assert!(!recorded(&log).contains("restart"), "{}", recorded(&log));
}

/// The macOS twin: the loaded agent whose plist did not change is restarted in place with
/// `launchctl kickstart -k`; with `--no-service` the stanza is still added and the run says
/// how to restart instead.
#[test]
fn relay_on_the_scripts_own_config_kickstarts_the_agent_or_says_how_to_restart() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    let Some(_listener) = loopback_4242_open() else {
        eprintln!("skipping: cannot bind 127.0.0.1:4242");
        return;
    };
    let home = Home::new("relay-kickstart");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.uname_answering("Darwin").fake(
        "launchctl",
        &log,
        "case \"$1\" in\n  print) [ -f \"$HOME/launchd.loaded\" ] && exit 0; exit 1 ;;\n  bootstrap) : > \"$HOME/launchd.loaded\"; exit 0 ;;\n  kickstart) exit 0 ;;\nesac\nexit 1",
    );
    let config = home.reticulum_config();
    let uid = current_uid();

    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--relay", "192.168.0.84:4244"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Added [[Team Relay]] -> 192.168.0.84:4244 to {} and restarted com.coyote.rnsd.",
            config.display()
        )),
        "{out}"
    );
    let calls = recorded(&log);
    assert!(
        calls.contains(&format!(
            "launchctl kickstart -k gui/{uid}/com.coyote.rnsd\n"
        )),
        "{calls}"
    );
    assert!(!calls.contains("bootout"), "{calls}");

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--relay", "10.0.0.9:4244"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Added [[Team Relay]] -> 10.0.0.9:4244 to {}. Restart rnsd so it dials the relay: launchctl kickstart -k gui/{uid}/com.coyote.rnsd",
            config.display()
        )),
        "{out}"
    );
    assert!(
        fs::read_to_string(&config)
            .unwrap()
            .contains("target_host = 10.0.0.9\n")
    );
    assert_eq!(recorded(&log), "", "--no-service calls no service manager");
}

/// `--relay` on a config the script did not write leaves the file alone: the stanza is
/// printed and the closing line says where it goes and what to restart, per platform,
/// instead of the usual next step. A dry run on the script's own config plans the edit.
#[test]
fn relay_on_a_foreign_config_writes_nothing_and_names_the_path_and_the_restart() {
    relay_rows("relay_on_a_foreign_config_writes_nothing_and_names_the_path_and_the_restart");
}

#[test]
fn usage_errors_exit_1_on_stderr_and_touch_nothing_while_help_exits_0() {
    relay_rows("usage_errors_exit_1_on_stderr_and_touch_nothing_while_help_exits_0");
}

#[test]
fn a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only() {
    let outcomes = relay_rows("a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only");
    let Some(outcome) = row(&outcomes, "reuse") else {
        return;
    };
    let home = &outcome.home;
    assert_eq!(
        fs::metadata(home.bin_dir().join("rnsd")).unwrap().len(),
        "#!/bin/sh\necho 'rnsd 1.5.2'\n".len() as u64,
        "the seeded rnsd was replaced"
    );

    let config = home.reticulum_config();
    let text = fs::read_to_string(&config).unwrap();
    assert_eq!(
        mode_of(&config),
        0o600,
        "the config holds the daemon's settings and is owner-only"
    );
    assert_eq!(
        mode_of(config.parent().unwrap()),
        0o700,
        "~/.reticulum is owner-only (umask 077)"
    );
    for needle in [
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
        "listen_ip = 127.0.0.1",
        "listen_port = 4242",
        "ingress_control = No",
    ] {
        assert!(text.contains(needle), "config lacks {needle:?}:\n{text}");
    }
    assert!(
        text.contains("share_instance = Yes"),
        "the written config pins the shared instance Coyote attaches to:\n{text}"
    );
    assert!(!text.contains("[[Team Relay]]"), "{text}");
    let siblings: Vec<_> = fs::read_dir(config.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(
        siblings,
        vec![OsString::from("config")],
        "the atomic write left a temp file behind"
    );
    for rc in [".bashrc", ".profile", ".zshrc", ".bash_profile"] {
        assert!(
            !home.path().join(rc).exists(),
            "{rc} was created: rc files are never edited"
        );
    }
}

#[test]
fn a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around() {
    for outcome in
        relay_rows("a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around")
    {
        let config = outcome.home.reticulum_config();
        match outcome.case.name {
            "relay" => {
                let text = fs::read_to_string(&config).unwrap();
                for needle in [
                    "[[Team Relay]]",
                    "type = TCPClientInterface",
                    "target_host = relay.example",
                    "target_port = 4242",
                ] {
                    assert!(
                        text.contains(needle),
                        "fresh config lacks {needle:?}:\n{text}"
                    );
                }
            }
            "relay-replaced" => {
                let text = fs::read_to_string(&config).unwrap();
                assert!(
                    text.contains("target_host = other.example")
                        && text.contains("target_port = 5000")
                        && !text.contains("relay.example"),
                    "{}\n{text}",
                    outcome.stdout
                );
            }
            "relay-existing" => {}
            other => panic!("{other}: no residual check is written for this row"),
        }
    }
}

#[test]
fn the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd() {
    relay_rows("the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd");
}

#[test]
fn without_uv_pipx_or_a_new_enough_python_it_exits_2_before_touching_the_home() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("no-python");

    // A PATH holding only what the script needs to reach its install decision, plus a
    // python whose version probe fails the way a 3.8 interpreter does.
    let tools = home.path().join("tools");
    fs::create_dir_all(&tools).unwrap();
    for name in ["uname", "id", "mktemp", "sh"] {
        let real = on_path(name).unwrap_or_else(|| panic!("{name} on PATH"));
        symlink(real, tools.join(name)).unwrap();
    }
    for name in ["python3", "python"] {
        let fake = tools.join(name);
        fs::write(
            &fake,
            "#!/bin/sh\ncase \"$*\" in *version_info*) exit 1;; esac\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let home_dir = home.path().to_path_buf();
    let (code, out, err) = run(home.relay(&bash, &["--no-service"]).env("PATH", &tools));
    assert_eq!(code, 2, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("python3 >= 3.9"),
        "the remedy names the python floor:\n{err}"
    );
    assert!(
        !home_dir.join(".reticulum").exists(),
        "no config is written when rnsd cannot be installed"
    );
    assert!(!home.config_home().exists(), "no venv directory is started");
    assert_eq!(
        home.entries(),
        vec![
            "tools".to_string(),
            "tools/id".to_string(),
            "tools/mktemp".to_string(),
            "tools/python".to_string(),
            "tools/python3".to_string(),
            "tools/sh".to_string(),
            "tools/uname".to_string()
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_linux_dry_run_plans_a_user_unit_with_the_absolute_rnsd_and_writes_nothing() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("systemd");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake("systemctl", &log, "exit 0");

    let (code, out, err) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");
    for needle in [
        &format!("ExecStart=\"{}/rnsd\"", home.bin_dir().display()),
        "Environment=PYTHONUNBUFFERED=1",
        "Restart=on-failure",
        "RestartSec=5",
        "WantedBy=default.target",
        "enable-linger",
        "journalctl --user -u coyote-rnsd",
        "Would run: systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd",
        &unit.display().to_string(),
    ] {
        assert!(out.contains(needle), "plan lacks {needle:?}:\n{out}");
    }
    assert!(
        !out.contains("ExecStart=rnsd"),
        "the unit must not rely on systemd's fixed search path:\n{out}"
    );
    assert!(
        !home.config_home().exists() && !home.path().join(".reticulum").exists(),
        "the service dry run created files: {:?}",
        home.entries()
    );
    let calls = recorded(&log);
    assert!(
        !calls.contains("daemon-reload") && !calls.contains("enable"),
        "a dry run only probes systemctl:\n{calls}"
    );
}

#[test]
fn a_darwin_dry_run_plans_a_launch_agent_logging_to_the_library_and_writes_nothing() {
    relay_rows("a_darwin_dry_run_plans_a_launch_agent_logging_to_the_library_and_writes_nothing");
}

#[test]
fn root_is_a_usage_error_unless_allowed() {
    if !running_as_root() {
        eprintln!("skipping: not running as root; the CI smoke lane covers the refusal under sudo");
        return;
    }
    relay_rows("root_is_a_usage_error_unless_allowed");
}

/// The venv rung, hermetically: a stand-in `python3` that passes the version probe,
/// creates a venv on `-m venv`, and drops an `rnsd` into it on `-m pip install`.
/// Checks where the venv lives, what the shim is, which spec pip was asked for, and
/// that a second run reuses the shim without reinstalling.
#[test]
fn without_uv_or_pipx_a_venv_lands_under_the_config_dir_behind_an_exec_shim() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("venv");
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    // The copy placed at <venv>/bin/python serves the pip step, so the body keys on
    // the subcommand, never on which copy is running.
    tools.fake(
        "python3",
        &log,
        r#"case "$1 $2" in
  "-c "*) exit 0 ;;
  "-m venv") d="$3"; mkdir -p "$d/bin"; cp "$0" "$d/bin/python"; chmod 755 "$d/bin/python"; exit 0 ;;
  "-m pip") printf '#!/bin/sh\necho rnsd 9.9.9\n' > "$(dirname "$0")/rnsd"; chmod 755 "$(dirname "$0")/rnsd"; exit 0 ;;
esac
exit 1"#,
    );

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run", "--version", "0.9.6"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let venv = home.config_home().join("coyote/mesh/rns-venv");
    assert!(
        out.contains(&format!(
            "Install: {}/python3 -m venv \"{}\" && pip install \"rns==0.9.6\"",
            tools.path().display(),
            venv.display()
        )),
        "the plan names the venv rung, the venv path and the overridden spec:\n{out}"
    );
    assert!(!venv.exists(), "a dry run started the venv");
    assert_eq!(
        recorded(&log).matches("python3 -m").count(),
        0,
        "{}",
        recorded(&log)
    );

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--version", "0.9.6"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(venv.join("bin/rnsd").is_file(), "no rnsd in the venv");
    let calls = recorded(&log);
    assert!(
        calls.contains(&format!("python3 -m venv {}", venv.display())),
        "{calls}"
    );
    assert!(
        calls.contains("python3 -m pip install --quiet rns==0.9.6"),
        "pip must be asked for exactly the pinned-or-overridden spec:\n{calls}"
    );
    let shim = home.bin_dir().join("rnsd");
    assert!(
        shim.is_file() && !shim.symlink_metadata().unwrap().file_type().is_symlink(),
        "the shim is a regular file, not a link into the venv"
    );
    assert_eq!(mode_of(&shim), 0o755);
    assert_eq!(
        fs::read_to_string(&shim).unwrap(),
        format!("#!/bin/sh\nexec \"{}/bin/rnsd\" \"$@\"\n", venv.display()),
        "the shim execs the venv's rnsd with the caller's arguments"
    );
    assert_eq!(
        names_in(&home.bin_dir()),
        vec!["rnsd".to_string()],
        "the atomic shim write left a temp file in BIN_DIR"
    );
    assert!(
        out.contains("rnsd ready:") && out.contains("(rnsd 9.9.9)"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Note: {} is not in PATH",
            home.bin_dir().display()
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "export PATH=\"{}:$PATH\"",
            home.bin_dir().display()
        )),
        "{out}"
    );
    assert!(home.reticulum_config().is_file());

    let shim_before = fs::read(&shim).unwrap();
    let calls_before = recorded(&log);
    let (code, out, _) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(out.contains("rnsd already installed"), "{out}");
    assert_eq!(
        fs::read(&shim).unwrap(),
        shim_before,
        "the second run rewrote the shim"
    );
    assert_eq!(
        recorded(&log),
        calls_before,
        "the second run must not call python again: the working shim is reused"
    );
}

/// The pipx rung, hermetically, and the ladder's order above it: pipx is used only
/// when uv is absent, `pipx ensurepath` is printed and never run, and a failing uv
/// stops the run at exit 2 before any config is written.
#[test]
fn pipx_is_the_second_rung_its_ensurepath_is_only_printed_and_a_failing_uv_exits_2() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("pipx");
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    let pipx_bin = home.path().join(".local/bin");
    tools.fake(
        "pipx",
        &log,
        &format!(
            r#"case "$1" in
  environment) echo "{bin}"; exit 0 ;;
  install) mkdir -p "{bin}"; printf '#!/bin/sh\necho rnsd 1.5.2\n' > "{bin}/rnsd"; chmod 755 "{bin}/rnsd"; exit 0 ;;
esac
exit 1"#,
            bin = pipx_bin.display()
        ),
    );

    let (code, out, _) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(
        out.contains("Install: pipx install \"rns==1.5.2\""),
        "{out}"
    );

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let calls = recorded(&log);
    assert!(calls.contains("pipx install rns==1.5.2"), "{calls}");
    assert!(
        !calls.contains("ensurepath"),
        "pipx ensurepath edits rc files and must only be suggested:\n{calls}"
    );
    assert!(
        out.contains("'pipx ensurepath'"),
        "the hint is printed:\n{out}"
    );
    let shim = home.bin_dir().join("rnsd");
    assert_eq!(
        fs::read_link(&shim).unwrap(),
        pipx_bin.join("rnsd"),
        "BIN_DIR/rnsd links to the rnsd pipx installed"
    );
    assert!(out.contains("rnsd ready:"), "{out}");
    for rc in [".bashrc", ".profile", ".zshrc", ".bash_profile"] {
        assert!(!home.path().join(rc).exists(), "{rc} was created");
    }

    // uv first: with both present the plan names uv, and when uv then fails the run
    // stops at exit 2 with nothing written, so a half-install never gets a config.
    let other = Home::new("uv-fails");
    let other_log = other.path().join("calls.log");
    let other_tools = Tools::new(&other);
    other_tools
        .fake("pipx", &other_log, "exit 1")
        .fake("uv", &other_log, "exit 1");
    let (code, out, _) = run(other
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", other_tools.path()));
    assert_eq!(code, 0);
    assert!(
        out.contains("Install: uv tool install --python 3.12 \"rns==1.5.2\""),
        "uv outranks pipx:\n{out}"
    );
    let (code, out, err) = run(other
        .relay(&bash, &["--no-service"])
        .env("PATH", other_tools.path()));
    assert_eq!(code, 2, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("uv tool install failed"), "{err}");
    assert!(
        recorded(&other_log).contains("uv tool install --python 3.12 rns==1.5.2"),
        "{}",
        recorded(&other_log)
    );
    assert!(
        !other.reticulum_config().exists(),
        "a failed install must not be followed by the config write"
    );
    assert!(!other.bin_dir().exists(), "BIN_DIR was created for nothing");
    assert!(!out.contains("Wrote"), "{out}");
}

/// A real Linux run on a host without a user session bus (ssh into a headless box,
/// a container): the unit is written where `systemctl --user` will find it, the
/// enable command and linger hint are printed, nothing waits for a port, exit 0,
/// and a second run finds the unit already present and changes nothing.
#[cfg(target_os = "linux")]
#[test]
fn without_a_user_bus_the_unit_is_written_the_enable_command_printed_and_nothing_waited_for() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("no-bus");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake("systemctl", &log, "exit 1");

    let started = std::time::Instant::now();
    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    let elapsed = started.elapsed();
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "no service was started, so nothing may wait for the port (took {elapsed:?})"
    );

    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");
    let expected = format!(
        "[Unit]\nDescription=Reticulum daemon for Coyote mesh\nAfter=network.target\n\n[Service]\nExecStart=\"{}/rnsd\" --config \"{}/.reticulum\"\nEnvironment=PYTHONUNBUFFERED=1\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
        home.bin_dir().display(),
        home.path().display()
    );
    assert_eq!(fs::read_to_string(&unit).unwrap(), expected);
    assert_eq!(mode_of(&unit), 0o644);
    assert_eq!(
        names_in(unit.parent().unwrap()),
        vec!["coyote-rnsd.service".to_string()],
        "the atomic unit write left a temp file behind"
    );
    for needle in [
        &format!("Wrote {}", unit.display()),
        "No user session bus",
        "systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd",
        "enable-linger",
        "journalctl --user -u coyote-rnsd",
        "Firewall:",
    ] {
        assert!(out.contains(needle), "run lacks {needle:?}:\n{out}");
    }
    assert!(!out.contains("Waiting for rnsd"), "{out}");
    let calls = recorded(&log);
    assert!(
        !calls.contains("daemon-reload") && !calls.contains("enable"),
        "with no bus, systemctl is only probed, never asked to act:\n{calls}"
    );

    let before = fs::read(&unit).unwrap();
    let mtime = fs::metadata(&unit).unwrap().modified().unwrap();
    let (code, out, _) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(
        out.contains(&format!(
            "{} already present with this content",
            unit.display()
        )),
        "{out}"
    );
    assert_eq!(fs::read(&unit).unwrap(), before);
    assert_eq!(
        fs::metadata(&unit).unwrap().modified().unwrap(),
        mtime,
        "the second run rewrote an identical unit"
    );
    assert!(
        out.contains(&format!(
            "{} is the one this script wrote (already there); not touched",
            home.reticulum_config().display()
        )),
        "{out}"
    );
    assert!(
        !out.contains("Make sure it carries these settings and stanzas"),
        "a re-run on the script's own config prints no stanzas to merge:\n{out}"
    );

    // The dry run against a present, identical unit says so and writes nothing new.
    let entries = home.entries();
    let (code, out, _) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(out.contains("already present with this content"), "{out}");
    assert!(out.contains("No user session bus here"), "{out}");
    assert_eq!(home.entries(), entries);
}

/// The launchd plan is a property list a Mac will load: parsed with plistlib, it
/// carries the agent contract key for key, with the daemon's stdout and stderr on
/// the one log file.
#[test]
fn the_darwin_plist_parses_and_carries_the_launch_agent_contract() {
    let Some(python3) = on_path("python3") else {
        eprintln!("skipping: no `python3` on PATH to parse the plist");
        return;
    };
    for outcome in relay_rows("the_darwin_plist_parses_and_carries_the_launch_agent_contract") {
        let out = &outcome.stdout;
        let home = &outcome.home;
        let start = out.find("<?xml ").expect("plist start");
        let end = out.find("</plist>").expect("plist end") + "</plist>".len();
        let plist = &out[start..end];

        let mut parse = Command::new(&python3);
        parse.arg("-c").arg(
            r#"import plistlib, sys, json
d = plistlib.loads(sys.stdin.buffer.read())
print(json.dumps(d, sort_keys=True))"#,
        );
        parse.stdin(std::process::Stdio::piped());
        parse.stdout(std::process::Stdio::piped());
        parse.stderr(std::process::Stdio::piped());
        let mut child = parse.spawn().unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(plist.as_bytes())
            .unwrap();
        let parsed = child.wait_with_output().unwrap();
        assert!(
            parsed.status.success(),
            "plistlib rejected the plan:\n{}\n{plist}",
            String::from_utf8_lossy(&parsed.stderr)
        );
        let json = String::from_utf8_lossy(&parsed.stdout);
        let log = home.path().join("Library/Logs/coyote-rnsd.log");
        let expected = format!(
            r#"{{"EnvironmentVariables": {{"PYTHONUNBUFFERED": "1"}}, "KeepAlive": true, "Label": "com.coyote.rnsd", "ProgramArguments": ["{rnsd}", "--config", "{dir}"], "RunAtLoad": true, "StandardErrorPath": "{log}", "StandardOutPath": "{log}"}}"#,
            rnsd = home.bin_dir().join("rnsd").display(),
            dir = home.path().join(".reticulum").display(),
            log = log.display()
        );
        assert_eq!(json.trim(), expected, "plist:\n{plist}");
    }
}

/// A working `rnsd` anywhere on PATH is reused: it is linked into BIN_DIR, no
/// installer runs even though `uv` is right there, and the plan line says so. The
/// firewall warning follows the AutoInterface: an existing config without one is
/// printed around in silence, one with it earns the warning.
#[test]
fn an_rnsd_on_path_is_linked_into_bin_dir_and_no_installer_runs() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("path-reuse");
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .fake("uv", &log, "exit 0")
        .fake("rnsd", &log, "echo 'rnsd 1.5.2'");
    let real = tools.path().join("rnsd");

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Install: reuse {} (already works)",
            real.display()
        )),
        "the plan names the rnsd found on PATH:\n{out}"
    );
    assert!(!home.bin_dir().exists(), "a dry run created BIN_DIR");

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let shim = home.bin_dir().join("rnsd");
    assert!(
        shim.symlink_metadata().unwrap().file_type().is_symlink(),
        "an rnsd that lives elsewhere is linked, not copied, into BIN_DIR"
    );
    assert_eq!(
        fs::read_link(&shim).unwrap(),
        real,
        "the link must point at the PATH rnsd"
    );
    assert!(
        out.contains(&format!("Linked {} -> {}", shim.display(), real.display())),
        "{out}"
    );
    let calls = recorded(&log);
    assert!(
        !calls.contains("uv "),
        "uv must not be invoked when a working rnsd is already on PATH:\n{calls}"
    );
    assert!(!out.contains("Installing"), "{out}");
    assert!(
        out.contains("Firewall: AutoInterface listens for LAN peers"),
        "the freshly written config enables an AutoInterface, so the warning is due:\n{out}"
    );

    // An existing config without an AutoInterface: printed around, no firewall talk.
    let config = home.reticulum_config();
    fs::write(
        &config,
        "[reticulum]\nenable_transport = True\n[interfaces]\n  [[Loop]]\n    type = TCPServerInterface\n    enabled = Yes\n    listen_ip = 127.0.0.1\n    listen_port = 4242\n",
    )
    .unwrap();
    let before = fs::read(&config).unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("already exists, not touched"), "{out}");
    assert!(
        !out.contains("Firewall:"),
        "no AutoInterface in the existing config means no firewall warning:\n{out}"
    );
    assert_eq!(
        fs::read(&config).unwrap(),
        before,
        "the existing config was rewritten"
    );

    // The same file with an AutoInterface: the warning comes back, the file still untouched.
    fs::write(
        &config,
        format!("{SERVES_COYOTE}  [[LAN]]\n    type = AutoInterface\n"),
    )
    .unwrap();
    let before = fs::read(&config).unwrap();
    let (code, out, _) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(
        out.contains("Firewall: AutoInterface listens for LAN peers"),
        "{out}"
    );
    assert_eq!(
        fs::read(&config).unwrap(),
        before,
        "the existing config was rewritten"
    );
}

#[test]
fn an_unsupported_os_exits_2_on_stderr_and_writes_nothing() {
    relay_rows("an_unsupported_os_exits_2_on_stderr_and_writes_nothing");
}

/// Where the venv rung puts its venv follows coyote's own config-directory rules:
/// `COYOTE_CONFIG_DIR` beats `XDG_CONFIG_HOME`, and with neither set Linux uses
/// `~/.config/coyote` while macOS uses `~/Library/Application Support/coyote`.
#[test]
fn the_venv_follows_coyote_config_dir_then_xdg_then_the_per_os_default() {
    relay_rows("the_venv_follows_coyote_config_dir_then_xdg_then_the_per_os_default");
}

/// A user bus answers, the unit is enabled, and nothing ever listens on 4242: the
/// script gives up after the (overridden) timeout with exit 3, names the port and the
/// journal command, prints the config dir the unit passes and the journal tail, and
/// leaves the unit it wrote in place.
#[cfg(target_os = "linux")]
#[test]
fn exit_3_names_the_port_and_the_journal_when_the_listener_never_comes_up() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    if loopback_4242_in_use() {
        eprintln!("skipping: something already listens on 127.0.0.1:4242");
        return;
    }
    let home = Home::new("timeout");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .fake(
            "systemctl",
            &log,
            "case \"$*\" in *is-active*) exit 1 ;; esac\nexit 0",
        )
        .fake("journalctl", &log, "echo 'journal line'");

    let started = std::time::Instant::now();
    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    let elapsed = started.elapsed();
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the overridden timeout must bound the wait (took {elapsed:?})"
    );
    assert!(
        err.contains("did not open 127.0.0.1:4242 within 1s")
            && err.contains("journalctl --user -u coyote-rnsd"),
        "{err}"
    );
    assert!(out.contains("Enabled and started coyote-rnsd"), "{out}");
    for needle in [
        &format!(
            "The service starts rnsd with --config {}/.reticulum, so it read {}",
            home.path().display(),
            home.reticulum_config().display()
        ),
        "Last 10 lines of journalctl --user -u coyote-rnsd:",
        "journal line",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(
        home.config_home()
            .join("systemd/user/coyote-rnsd.service")
            .is_file(),
        "the unit stays written for the operator to debug"
    );
    let calls = recorded(&log);
    assert!(
        calls.contains("systemctl --user daemon-reload")
            && calls.contains("systemctl --user enable --now coyote-rnsd")
            && calls.contains("journalctl --user -u coyote-rnsd -n 10 --no-pager"),
        "{calls}"
    );
    assert!(
        !out.contains("Next: start coyote"),
        "a failed readiness wait must not print the next steps:\n{out}"
    );
}

/// With a listener on 4242: a service systemd calls inactive is enabled, and since the
/// port is open anyway the operator is warned that something else holds it; on the
/// next run the now-active service is left alone; an active service whose unit text
/// just changed is restarted after the daemon-reload so the new unit takes effect.
#[cfg(target_os = "linux")]
#[test]
fn an_unchanged_service_is_left_alone_a_changed_unit_is_restarted_and_a_squatter_warned_about() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    if loopback_4242_in_use() {
        eprintln!("skipping: something already listens on 127.0.0.1:4242");
        return;
    }
    let Ok(_listener) = TcpListener::bind("127.0.0.1:4242") else {
        eprintln!("skipping: cannot bind 127.0.0.1:4242");
        return;
    };
    let home = Home::new("running");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake(
        "systemctl",
        &log,
        "case \"$*\" in *is-active*) exit 1 ;; esac\nexit 0",
    );
    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");

    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!("Wrote {}", unit.display()))
            && out.contains("Enabled and started coyote-rnsd")
            && out.contains("rnsd is listening on 127.0.0.1:4242"),
        "{out}"
    );
    assert!(
        out.contains(
            "WARNING: 127.0.0.1:4242 is open but coyote-rnsd is not active; something else holds the port"
        ),
        "{out}"
    );
    assert!(out.contains("Next: start coyote"), "{out}");

    // Then systemd reports the service active and the unit on disk is current.
    tools.fake("systemctl", &log, "exit 0");
    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "{} already present with this content",
            unit.display()
        )) && out.contains("coyote-rnsd is already running; not restarted"),
        "{out}"
    );
    assert!(!out.contains("Restarting coyote-rnsd"), "{out}");
    assert!(!out.contains("WARNING"), "{out}");
    let calls = recorded(&log);
    assert!(
        !calls.contains("enable") && !calls.contains("restart") && !calls.contains("start"),
        "a running service is never started or restarted:\n{calls}"
    );

    // A stale unit on disk: the new text is written and, since the service is active,
    // it is restarted after the daemon-reload so the new unit takes effect.
    fs::write(&unit, "[Unit]\nDescription=stale\n").unwrap();
    fs::write(&log, "").unwrap();
    let (code, out, _) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0);
    assert!(
        out.contains("Restarting coyote-rnsd so the new unit takes effect..."),
        "{out}"
    );
    assert!(!out.contains("already running; not restarted"), "{out}");
    assert!(
        fs::read_to_string(&unit)
            .unwrap()
            .contains("Description=Reticulum daemon for Coyote mesh"),
        "the changed unit was not rewritten"
    );
    let calls = recorded(&log);
    let reload = calls
        .find("systemctl --user daemon-reload\n")
        .expect("daemon-reload ran");
    let restart = calls
        .find("systemctl --user restart coyote-rnsd\n")
        .expect("the service was restarted");
    assert!(
        reload < restart,
        "the daemon-reload must precede the restart:\n{calls}"
    );
}

/// A dry run against an active service with a stale unit on disk says what the real
/// run would do: reload and restart, with the unit text still printed and nothing
/// written or run.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_dry_run_over_a_stale_unit_and_an_active_service_announces_the_restart() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("stale-dry");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake("systemctl", &log, "exit 0");
    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "[Unit]\nDescription=stale\n").unwrap();
    fs::write(&log, "").unwrap();
    let before = home.entries();

    let (code, out, err) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        &format!("Would write {}:", unit.display()),
        "Description=Reticulum daemon for Coyote mesh",
        "Would run: systemctl --user daemon-reload && systemctl --user restart coyote-rnsd",
    ] {
        assert!(out.contains(needle), "plan lacks {needle:?}:\n{out}");
    }
    assert!(
        !out.contains("nothing to do") && !out.contains("not restarted"),
        "{out}"
    );
    assert_eq!(home.entries(), before, "the dry run changed the home");
    assert_eq!(
        fs::read_to_string(&unit).unwrap(),
        "[Unit]\nDescription=stale\n",
        "the dry run rewrote the unit"
    );
    let calls = recorded(&log);
    assert!(
        !calls.contains("daemon-reload") && !calls.contains("enable") && !calls.contains("restart"),
        "a dry run only probes systemctl:\n{calls}"
    );
}

/// A stale unit whose service is not active is written and enabled, never restarted:
/// the restart belongs to the active case only. The dry run says the same, without the
/// restart line. Readiness is cut to 1 s and its outcome left open, since the service
/// step under test is decided before it.
#[cfg(target_os = "linux")]
#[test]
fn a_stale_unit_whose_service_is_inactive_is_enabled_and_not_restarted() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("stale-inactive");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake(
        "systemctl",
        &log,
        "case \"$*\" in *is-active*) exit 3 ;; esac\nexit 0",
    );
    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "[Unit]\nDescription=stale\n").unwrap();
    fs::write(&log, "").unwrap();
    let before = home.entries();

    let (code, out, err) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!("Would write {}:", unit.display()))
            && out.contains(
                "Would run: systemctl --user daemon-reload && systemctl --user enable --now coyote-rnsd (unless already active)"
            ),
        "{out}"
    );
    assert!(
        !out.contains("systemctl --user restart"),
        "an inactive service has nothing to restart:\n{out}"
    );
    assert_eq!(home.entries(), before, "the dry run changed the home");
    assert_eq!(
        fs::read_to_string(&unit).unwrap(),
        "[Unit]\nDescription=stale\n"
    );

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(
        out.contains(&format!("Wrote {}", unit.display()))
            && out.contains("Enabled and started coyote-rnsd"),
        "{out}"
    );
    assert!(!out.contains("Restarting coyote-rnsd"), "{out}");
    assert!(
        fs::read_to_string(&unit)
            .unwrap()
            .contains("Description=Reticulum daemon for Coyote mesh"),
        "the stale unit was not rewritten"
    );
    let calls = recorded(&log);
    assert!(
        calls.contains("systemctl --user daemon-reload\n")
            && calls.contains("systemctl --user enable --now coyote-rnsd\n"),
        "{calls}"
    );
    assert!(
        !calls.contains("restart"),
        "only an active service is restarted:\n{calls}"
    );
}

/// A restart that fails after the daemon-reload leaves the operator without a running
/// rnsd, so the script says so with exit 3, the status check and the restart to retry,
/// instead of dying with systemctl's status and no remedy.
#[cfg(target_os = "linux")]
#[test]
fn a_restart_that_fails_after_the_daemon_reload_exits_3_with_the_manual_remedy() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("restart-fails");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.fake(
        "systemctl",
        &log,
        "case \"$*\" in *restart*) exit 1 ;; esac\nexit 0",
    );
    let unit = home.config_home().join("systemd/user/coyote-rnsd.service");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "[Unit]\nDescription=stale\n").unwrap();
    fs::write(&log, "").unwrap();

    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains(
            "systemctl --user restart coyote-rnsd failed and the service may be stopped; check: systemctl --user status coyote-rnsd, then run: systemctl --user restart coyote-rnsd"
        ),
        "{err}"
    );
    assert!(
        out.contains("Restarting coyote-rnsd so the new unit takes effect..."),
        "{out}"
    );
    assert!(!out.contains("rnsd is listening"), "{out}");
    assert!(!out.contains("Enabled and started"), "{out}");
    assert!(
        fs::read_to_string(&unit)
            .unwrap()
            .contains("Description=Reticulum daemon for Coyote mesh"),
        "the changed unit was not rewritten"
    );
    let calls = recorded(&log);
    let reload = calls
        .find("systemctl --user daemon-reload\n")
        .expect("daemon-reload ran");
    let restart = calls
        .find("systemctl --user restart coyote-rnsd\n")
        .expect("the restart was attempted");
    assert!(
        reload < restart,
        "the daemon-reload must precede the restart:\n{calls}"
    );
}

/// The Darwin twin: a loaded agent whose plist on disk is stale is told the bootout,
/// the unload wait and the bootstrap that the real run would do instead of "nothing to
/// do", and the plist is left as it was.
#[test]
fn a_darwin_dry_run_over_a_stale_plist_and_a_loaded_agent_announces_the_reload() {
    for outcome in
        relay_rows("a_darwin_dry_run_over_a_stale_plist_and_a_loaded_agent_announces_the_reload")
    {
        let calls = outcome.calls();
        assert!(
            !calls.contains("bootstrap") && !calls.contains("bootout"),
            "a dry run only probes launchctl:\n{calls}"
        );
    }
}

/// A `launchctl` that behaves like launchd: `print` answers 0 while the agent is loaded,
/// `bootstrap` fails with an I/O error while it is, and `bootout` only starts an unload
/// that `print` reports finished after a few more probes. `bootstrap` keeps the plist it
/// loaded. `LAUNCHCTL_WHOSE_BOOTSTRAP_FAILS_AFTER_THE_UNLOAD` in `support::relay_cases`
/// copies its `print` and `bootout` arms, so a change to them goes to both.
const LAUNCHCTL_LIKE_LAUNCHD: &str = r#"case "$1" in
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
    if [ -f "$HOME/launchd.loaded" ]; then
      echo 'Bootstrap failed: 5: Input/output error' >&2
      exit 5
    fi
    cp "$3" "$HOME/launchd.loaded"; exit 0 ;;
esac
exit 1"#;

/// The launchd real run against a `launchctl` that behaves like launchd: an unloaded
/// agent is bootstrapped once; the next run leaves the loaded agent and the unchanged
/// plist alone; a plist whose program path changed is rewritten on disk and, since
/// launchd cannot reload it in place, the agent is booted out, the script waits until
/// `launchctl print` no longer finds it, and the new plist is bootstrapped. The firewall
/// pointer follows the first bootstrap and no other run.
#[test]
fn a_darwin_real_run_bootstraps_once_and_reloads_a_changed_plist_after_launchd_unloads_it() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    if loopback_4242_in_use() {
        eprintln!("skipping: something already listens on 127.0.0.1:4242");
        return;
    }
    let Ok(_listener) = TcpListener::bind("127.0.0.1:4242") else {
        eprintln!("skipping: cannot bind 127.0.0.1:4242");
        return;
    };
    let home = Home::new("launchd-real");
    let rnsd = home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_LIKE_LAUNCHD);
    let agents = home.path().join("Library/LaunchAgents");
    let plist = agents.join("com.coyote.rnsd.plist");
    let uid = current_uid();

    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        &format!("Wrote {}", plist.display()),
        "Bootstrapped com.coyote.rnsd",
        "Logs:",
        "rnsd is listening on 127.0.0.1:4242",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(!out.contains("WARNING"), "{out}");
    let bootstrapped_at = out.find("Bootstrapped com.coyote.rnsd").unwrap();
    assert_eq!(
        out.matches(FIREWALL_POINTER).count(),
        1,
        "the firewall pointer is printed once:\n{out}"
    );
    assert!(
        out.find(FIREWALL_POINTER).unwrap() > bootstrapped_at,
        "the firewall pointer follows the bootstrap:\n{out}"
    );
    assert_eq!(mode_of(&plist), 0o644);
    assert_eq!(
        names_in(&agents),
        vec!["com.coyote.rnsd.plist".to_string()],
        "a temp file was left behind"
    );
    let written = fs::read_to_string(&plist).unwrap();
    assert!(
        written.contains(&format!("<string>{}</string>", rnsd.display())),
        "{written}"
    );
    assert!(
        written.contains(&format!(
            "<string>--config</string>\n    <string>{}/.reticulum</string>",
            home.path().display()
        )),
        "the plist pins the config dir:\n{written}"
    );
    let calls = recorded(&log);
    assert_eq!(
        calls
            .lines()
            .filter(|line| {
                *line == format!("launchctl bootstrap gui/{uid} {}", plist.display())
            })
            .count(),
        1,
        "{calls}"
    );
    assert!(!calls.contains("bootout"), "{calls}");
    let modified = fs::metadata(&plist).unwrap().modified().unwrap();

    // Loaded, and the plist on disk is current: nothing is written or run.
    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "{} already present with this content",
            plist.display()
        )) && out.contains("com.coyote.rnsd is already loaded; not restarted"),
        "{out}"
    );
    assert!(!out.contains("Restarting the rnsd agent"), "{out}");
    assert!(
        !out.contains(FIREWALL_POINTER),
        "an already loaded agent earns no firewall pointer:\n{out}"
    );
    assert_eq!(fs::read_to_string(&plist).unwrap(), written);
    assert_eq!(fs::metadata(&plist).unwrap().modified().unwrap(), modified);
    let calls = recorded(&log);
    assert!(
        !calls.contains("bootstrap") && !calls.contains("bootout"),
        "a loaded agent is left alone:\n{calls}"
    );

    // Another rnsd path changes ProgramArguments: the plist is rewritten and the agent
    // is booted out and bootstrapped again once launchd has let go of it.
    let bin2 = home.path().join("bin2");
    fs::create_dir_all(&bin2).unwrap();
    let rnsd2 = bin2.join("rnsd");
    fs::write(&rnsd2, "#!/bin/sh\necho 'rnsd 1.5.2'\n").unwrap();
    fs::set_permissions(&rnsd2, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &["--bin-dir", bin2.to_str().unwrap()])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        "Restarting the rnsd agent so the new plist takes effect (launchctl bootout, then bootstrap)...",
        "Bootstrapped com.coyote.rnsd",
        "rnsd is listening on 127.0.0.1:4242",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(!out.contains("not restarted"), "{out}");
    assert!(!out.contains("WARNING"), "{out}");
    assert!(
        !out.contains(FIREWALL_POINTER),
        "the firewall pointer is reserved for the first install:\n{out}"
    );
    let rewritten = fs::read_to_string(&plist).unwrap();
    assert!(
        rewritten.contains(&format!("<string>{}</string>", rnsd2.display())),
        "the changed plist was not rewritten:\n{rewritten}"
    );
    assert_eq!(mode_of(&plist), 0o644);
    assert_eq!(names_in(&agents), vec!["com.coyote.rnsd.plist".to_string()]);
    let calls = recorded(&log);
    let bootout = format!("launchctl bootout gui/{uid}/com.coyote.rnsd");
    let bootstrap = format!("launchctl bootstrap gui/{uid} {}", plist.display());
    assert_eq!(
        calls.lines().filter(|line| *line == bootout).count(),
        1,
        "{calls}"
    );
    assert_eq!(
        calls.lines().filter(|line| *line == bootstrap).count(),
        1,
        "{calls}"
    );
    let bootout_at = calls.find(&bootout).unwrap();
    let bootstrap_at = calls.find(&bootstrap).unwrap();
    assert!(
        bootout_at < bootstrap_at,
        "the bootstrap must follow the bootout:\n{calls}"
    );
    let polls = calls[bootout_at..bootstrap_at]
        .lines()
        .filter(|line| line.starts_with("launchctl print "))
        .count();
    assert!(
        polls >= 2,
        "the script must poll launchctl print until the agent is gone, saw {polls} probes:\n{calls}"
    );
    assert!(
        !err.contains("Bootstrap failed"),
        "bootstrap ran while the old agent was still loaded:\n{err}"
    );
    let loaded = fs::read_to_string(home.path().join("launchd.loaded")).unwrap();
    assert!(
        loaded.contains(&format!("<string>{}</string>", rnsd2.display())),
        "launchd ended up with the old plist loaded:\n{loaded}"
    );
}

/// When launchd never lets go of the agent after `bootout`, the script gives up after
/// its 5 s poll with exit 3 and the manual sequence, and never issues the `bootstrap`
/// that would have failed against the still-loaded agent.
#[test]
fn a_darwin_reload_whose_agent_never_unloads_exits_3_without_bootstrapping() {
    let uid = current_uid();
    for outcome in
        relay_rows("a_darwin_reload_whose_agent_never_unloads_exits_3_without_bootstrapping")
    {
        let elapsed = outcome.elapsed;
        assert!(
            elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(60),
            "the unload poll should give up after about 5 s, took {elapsed:?}"
        );
        let calls = outcome.calls();
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == format!("launchctl bootout gui/{uid}/com.coyote.rnsd"))
                .count(),
            1,
            "{calls}"
        );
        assert!(
            !calls.contains("bootstrap"),
            "bootstrap must not run against a still-loaded agent:\n{calls}"
        );
        assert!(
            calls
                .lines()
                .filter(|line| line.starts_with("launchctl print "))
                .count()
                >= 20,
            "the poll should have probed about 20 times:\n{calls}"
        );
    }
}

/// When the unload goes through but the `bootstrap` that follows fails, the old agent is
/// gone and no new one is loaded: the script says so with exit 3 and the bootstrap to
/// retry, instead of dying with launchctl's status and no remedy.
#[test]
fn a_darwin_bootstrap_that_fails_after_the_unload_exits_3_with_the_manual_remedy() {
    let uid = current_uid();
    for outcome in
        relay_rows("a_darwin_bootstrap_that_fails_after_the_unload_exits_3_with_the_manual_remedy")
    {
        let home = &outcome.home;
        let plist = home
            .path()
            .join("Library/LaunchAgents/com.coyote.rnsd.plist");
        let calls = outcome.calls();
        let bootout = format!("launchctl bootout gui/{uid}/com.coyote.rnsd");
        let bootstrap = format!("launchctl bootstrap gui/{uid} {}", plist.display());
        assert_eq!(
            calls.lines().filter(|line| *line == bootout).count(),
            1,
            "{calls}"
        );
        assert_eq!(
            calls.lines().filter(|line| *line == bootstrap).count(),
            1,
            "{calls}"
        );
        let bootout_at = calls.find(&bootout).unwrap();
        let bootstrap_at = calls.find(&bootstrap).unwrap();
        assert!(
            bootout_at < bootstrap_at,
            "the bootstrap must follow the bootout:\n{calls}"
        );
        let polls = calls[bootout_at..bootstrap_at]
            .lines()
            .filter(|line| line.starts_with("launchctl print "))
            .count();
        assert!(
            polls >= 2,
            "the script must poll launchctl print until the agent is gone, saw {polls} probes:\n{calls}"
        );
        assert!(
            fs::read_to_string(&plist).unwrap().contains(&format!(
                "<string>{}</string>",
                home.bin_dir().join("rnsd").display()
            )),
            "the stale plist was not rewritten"
        );
    }
}

/// A stale plist whose agent is not loaded (after a manual `bootout`, say) is rewritten
/// and bootstrapped straight away: no `bootout`, no unload poll, no restart line. The
/// readiness wait is cut to 1 s and its outcome left open, since whether 4242 answers
/// depends on the host and the service step under test is decided before it.
#[test]
fn a_darwin_stale_plist_whose_agent_is_not_loaded_is_bootstrapped_without_a_bootout() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("launchd-stale-unloaded");
    let rnsd = home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_LIKE_LAUNCHD);
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.coyote.rnsd.plist");
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    fs::write(&plist, "<plist>stale</plist>\n").unwrap();
    fs::write(&log, "").unwrap();
    let uid = current_uid();

    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    for needle in [
        &format!("Wrote {}", plist.display()),
        "Bootstrapped com.coyote.rnsd",
        FIREWALL_POINTER,
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(!out.contains("Restarting the rnsd agent"), "{out}");
    assert!(!out.contains("Would "), "{out}");
    assert!(!err.contains("Bootstrap failed"), "{err}");
    let calls = recorded(&log);
    assert!(
        !calls.contains("bootout"),
        "an agent that is not loaded has nothing to boot out:\n{calls}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| *line == format!("launchctl bootstrap gui/{uid} {}", plist.display()))
            .count(),
        1,
        "{calls}"
    );
    let loaded = fs::read_to_string(home.path().join("launchd.loaded")).unwrap();
    assert!(
        loaded.contains(&format!("<string>{}</string>", rnsd.display())),
        "launchd did not end up with the rewritten plist:\n{loaded}"
    );
}

/// Like `LAUNCHCTL_LIKE_LAUNCHD`, with the number of `print` probes an unload takes read
/// from `$HOME/unload.after` so a test can place the unload exactly at the poll's bound,
/// and a `bootout` that reports the unload as still in progress (launchd's status 36)
/// while `$HOME/bootout.slow` exists.
const LAUNCHCTL_UNLOADING_AFTER: &str = r#"case "$1" in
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
  bootout)
    cat "$HOME/unload.after" > "$HOME/launchd.unloading"
    if [ -f "$HOME/bootout.slow" ]; then
      echo 'Boot-out failed: 36: Operation now in progress' >&2
      exit 36
    fi
    exit 0 ;;
  bootstrap)
    if [ -f "$HOME/launchd.loaded" ]; then
      echo 'Bootstrap failed: 5: Input/output error' >&2
      exit 5
    fi
    cp "$3" "$HOME/launchd.loaded"; exit 0 ;;
esac
exit 1"#;

/// The unload poll is twenty 0.25 s steps, so the 21st `launchctl print` after `bootout`
/// is the last one allowed to still find the agent gone: an unload seen there is
/// bootstrapped (five seconds in), one probe later the script gives up with exit 3.
#[test]
fn the_unload_poll_bootstraps_on_its_last_allowed_probe_and_gives_up_one_later() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("launchd-bound");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_UNLOADING_AFTER);
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.coyote.rnsd.plist");
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    let uid = current_uid();
    let bootout = format!("launchctl bootout gui/{uid}/com.coyote.rnsd");
    let bootstrap = format!("launchctl bootstrap gui/{uid} {}", plist.display());
    let probes_after_bootout = |calls: &str| -> usize {
        let from = calls.find(&bootout).expect("bootout ran") + bootout.len();
        calls[from..]
            .lines()
            .take_while(|line| !line.starts_with("launchctl bootstrap "))
            .filter(|line| line.starts_with("launchctl print "))
            .count()
    };

    // Gone on the 21st probe: bootstrapped once, after the full five seconds of polling.
    fs::write(&plist, "<plist>stale</plist>\n").unwrap();
    fs::write(home.path().join("launchd.loaded"), "old\n").unwrap();
    fs::write(home.path().join("unload.after"), "21\n").unwrap();
    fs::write(&log, "").unwrap();
    let started = Instant::now();
    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    let elapsed = started.elapsed();
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(
        elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(60),
        "twenty 0.25 s steps take five seconds, took {elapsed:?}"
    );
    assert!(out.contains("Bootstrapped com.coyote.rnsd"), "{out}");
    assert!(!err.contains("within 5 s"), "{err}");
    assert!(!err.contains("Bootstrap failed"), "{err}");
    let calls = recorded(&log);
    assert_eq!(
        probes_after_bootout(&calls),
        21,
        "the poll probes until the 21st answer says gone:\n{calls}"
    );
    assert_eq!(
        calls.lines().filter(|line| *line == bootstrap).count(),
        1,
        "{calls}"
    );
    let loaded = fs::read_to_string(home.path().join("launchd.loaded")).unwrap();
    assert!(
        loaded != "old\n" && loaded.contains("<string>com.coyote.rnsd</string>"),
        "the new plist must be the one loaded:\n{loaded}"
    );

    // Still there on the 21st probe: exit 3 without a bootstrap, the plist rewritten.
    fs::write(&plist, "<plist>stale again</plist>\n").unwrap();
    fs::write(home.path().join("unload.after"), "22\n").unwrap();
    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("launchd did not unload com.coyote.rnsd within 5 s"),
        "{err}"
    );
    assert!(!out.contains("Bootstrapped"), "{out}");
    let calls = recorded(&log);
    assert_eq!(probes_after_bootout(&calls), 21, "{calls}");
    assert!(!calls.contains("bootstrap"), "{calls}");
    assert!(
        fs::read_to_string(&plist)
            .unwrap()
            .contains("<string>com.coyote.rnsd</string>"),
        "the plist is rewritten before the reload is attempted"
    );
}

/// launchd answers a `bootout` whose agent is still exiting with a non-zero status
/// (`36: Operation now in progress`). The script lets the unload poll decide instead of
/// aborting under `set -e`: the agent goes away after a few probes and the new plist is
/// bootstrapped once. The readiness wait is cut to 1 s and its outcome left open, as in
/// the stale-plist case above.
#[test]
fn a_darwin_bootout_that_reports_the_unload_still_in_progress_does_not_abort_the_reload() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("launchd-bootout-36");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_UNLOADING_AFTER);
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.coyote.rnsd.plist");
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    fs::write(&plist, "<plist>stale</plist>\n").unwrap();
    fs::write(home.path().join("launchd.loaded"), "old\n").unwrap();
    fs::write(home.path().join("unload.after"), "3\n").unwrap();
    fs::write(home.path().join("bootout.slow"), "").unwrap();
    fs::write(&log, "").unwrap();
    let uid = current_uid();

    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    for needle in [
        "Restarting the rnsd agent so the new plist takes effect (launchctl bootout, then bootstrap)...",
        "Bootstrapped com.coyote.rnsd",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(
        err.contains("Boot-out failed: 36: Operation now in progress"),
        "launchctl's own stderr stays visible:\n{err}"
    );
    assert!(!err.contains("within 5 s"), "{err}");
    assert!(!err.contains("Bootstrap failed"), "{err}");
    let calls = recorded(&log);
    let bootout = format!("launchctl bootout gui/{uid}/com.coyote.rnsd");
    let bootstrap = format!("launchctl bootstrap gui/{uid} {}", plist.display());
    assert_eq!(
        calls.lines().filter(|line| *line == bootout).count(),
        1,
        "{calls}"
    );
    assert_eq!(
        calls.lines().filter(|line| *line == bootstrap).count(),
        1,
        "{calls}"
    );
    assert!(
        calls.find(&bootout).unwrap() < calls.find(&bootstrap).unwrap(),
        "the bootstrap must follow the bootout:\n{calls}"
    );
    assert!(
        fs::read_to_string(&plist)
            .unwrap()
            .contains("<string>com.coyote.rnsd</string>"),
        "the plist is rewritten before the reload"
    );
    let loaded = fs::read_to_string(home.path().join("launchd.loaded")).unwrap();
    assert!(
        loaded != "old\n" && loaded.contains("<string>com.coyote.rnsd</string>"),
        "the new plist must be the one loaded:\n{loaded}"
    );
}

/// A loaded agent whose plist on disk already matches is left alone by the dry run:
/// `nothing to do`, none of the three reload lines, and `launchctl` is only asked
/// `print`. The matching plist comes from a real first run against the launchd-like
/// stand-in, so the comparison is the script's own text, not a hand copy.
#[test]
fn a_darwin_dry_run_over_a_loaded_agent_with_an_unchanged_plist_plans_no_reload() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("launchd-dry-unchanged");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_LIKE_LAUNCHD);
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.coyote.rnsd.plist");
    let uid = current_uid();

    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(out.contains("Bootstrapped com.coyote.rnsd"), "{out}");
    let written = fs::read_to_string(&plist).unwrap();
    assert!(home.path().join("launchd.loaded").is_file(), "{out}");
    fs::write(&log, "").unwrap();
    let before = home.entries();

    let (code, out, err) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        &format!(
            "Service: {} already present with this content",
            plist.display()
        ),
        "com.coyote.rnsd is already loaded; nothing to do",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    for absent in [
        "Would run: launchctl bootout",
        "Would wait for launchd to unload",
        "Would run: launchctl bootstrap",
        &format!("Would write {}", plist.display()),
        "Restarting the rnsd agent",
    ] {
        assert!(
            !out.contains(absent),
            "an unchanged plist plans no reload, yet {absent:?} appears:\n{out}"
        );
    }
    assert_eq!(home.entries(), before, "the dry run changed the home");
    assert_eq!(fs::read_to_string(&plist).unwrap(), written);
    let calls = recorded(&log);
    assert!(
        !calls.is_empty()
            && calls
                .lines()
                .all(|line| line == format!("launchctl print gui/{uid}/com.coyote.rnsd")),
        "a dry run over a loaded agent only probes launchctl:\n{calls}"
    );
}

/// A HOME with a space in it: the plist path reaches `launchctl bootstrap` as one
/// argument on the reload (the launchd-like stand-in copies `$3`, so a split path would
/// fail the bootstrap), the dry run quotes it, and the unload poll's own advice quotes
/// it too.
#[test]
fn a_home_with_a_space_reloads_the_changed_plist_as_one_argument_and_quotes_it_in_the_plan() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("launchd home with a space");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .uname_answering("Darwin")
        .fake("launchctl", &log, LAUNCHCTL_LIKE_LAUNCHD);
    let plist = home
        .path()
        .join("Library/LaunchAgents/com.coyote.rnsd.plist");
    assert!(plist.to_str().unwrap().contains(' '));
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    fs::write(&plist, "<plist>stale</plist>\n").unwrap();
    fs::write(home.path().join("launchd.loaded"), "old\n").unwrap();
    fs::write(&log, "").unwrap();
    let uid = current_uid();

    let (code, out, err) = run(home.relay(&bash, &["--dry-run"]).env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Would run: launchctl bootstrap gui/{uid} \"{}\"",
            plist.display()
        )),
        "the planned bootstrap must quote a path with a space:\n{out}"
    );
    assert_eq!(
        fs::read_to_string(&plist).unwrap(),
        "<plist>stale</plist>\n"
    );

    fs::write(&log, "").unwrap();
    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert!(
        code == 0 || (code == 3 && err.contains("did not open 127.0.0.1:4242 within 1s")),
        "only the readiness wait may fail here, code {code}:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(
        out.contains("Restarting the rnsd agent so the new plist takes effect")
            && out.contains("Bootstrapped com.coyote.rnsd"),
        "{out}"
    );
    assert!(!err.contains("Bootstrap failed"), "{err}");
    let calls = recorded(&log);
    assert_eq!(
        calls
            .lines()
            .filter(|line| *line == format!("launchctl bootstrap gui/{uid} {}", plist.display()))
            .count(),
        1,
        "{calls}"
    );
    // The stand-in copies `$3`; a split path leaves nothing loaded.
    let loaded = fs::read_to_string(home.path().join("launchd.loaded")).unwrap_or_default();
    assert!(
        loaded.contains("<string>com.coyote.rnsd</string>"),
        "the bootstrap must have received the whole plist path:\n{loaded}"
    );

    // The same home against an agent that never unloads: the advice names the path in
    // quotes, so pasting it works.
    tools.fake(
        "launchctl",
        &log,
        "case \"$1\" in\n  print) exit 0 ;;\n  bootout) exit 0 ;;\nesac\nexit 1",
    );
    fs::write(&plist, "<plist>stale</plist>\n").unwrap();
    fs::write(&log, "").unwrap();
    let (code, _, err) = run(home.relay(&bash, &[]).env("PATH", tools.path()));
    assert_eq!(code, 3, "{err}");
    assert!(
        err.contains(&format!(
            "then launchctl bootstrap gui/{uid} \"{}\"",
            plist.display()
        )),
        "{err}"
    );
    assert!(
        fs::read_to_string(&plist)
            .unwrap()
            .contains("<string>com.coyote.rnsd</string>"),
        "the plist the advice points at must already be the new one"
    );
}

/// The systemd unit quotes its ExecStart path and the launchd plist escapes XML, so a
/// BIN_DIR with a space or an ampersand produces a definition each manager parses back
/// to the same path. The unit check runs on every host, not only on Linux: its row
/// answers `uname -s` with Linux.
#[test]
fn awkward_bin_dir_characters_survive_the_unit_and_the_plist() {
    let outcomes = relay_rows("awkward_bin_dir_characters_survive_the_unit_and_the_plist");
    let Some(outcome) = row(&outcomes, "awkward") else {
        return;
    };
    let Some(python3) = on_path("python3") else {
        return;
    };
    let out = &outcome.stdout;
    let bin = outcome.home.path().join("odd & \"bin\" <dir>");
    let bin_str = bin.to_str().unwrap();
    let start = out.find("<?xml ").expect("plist start");
    let end = out.find("</plist>").expect("plist end") + "</plist>".len();
    let mut parse = Command::new(python3);
    parse.arg("-c").arg(
        r#"import plistlib, sys
d = plistlib.loads(sys.stdin.buffer.read())
print(d["ProgramArguments"][0])"#,
    );
    parse.stdin(std::process::Stdio::piped());
    parse.stdout(std::process::Stdio::piped());
    let mut child = parse.spawn().unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&out.as_bytes()[start..end])
        .unwrap();
    let parsed = child.wait_with_output().unwrap();
    assert!(parsed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&parsed.stdout).trim(),
        format!("{bin_str}/rnsd"),
        "plistlib must read the original path back"
    );
}

/// An existing config earns the firewall warning only for an AutoInterface that is
/// switched on: `enabled = No` in that stanza silences it, and the Linux text never
/// mentions a macOS prompt.
#[test]
fn the_firewall_warning_follows_an_enabled_autointerface_and_the_os() {
    let outcomes = relay_rows("the_firewall_warning_follows_an_enabled_autointerface_and_the_os");
    let Some(outcome) = row(&outcomes, "firewall-linux") else {
        return;
    };
    let out = &outcome.stdout;
    let firewall = out
        .lines()
        .find(|line| line.contains("Firewall:"))
        .unwrap_or_else(|| panic!("no firewall line:\n{out}"));
    assert!(
        !firewall.contains("macOS") && !firewall.contains("Windows"),
        "Linux gets no macOS/Windows prompt talk:\n{firewall}"
    );
}

/// Reticulum reads `~/.config/reticulum/config` before `~/.reticulum/config` when it
/// exists, so that is the file the script prints around and the directory both
/// service definitions pass with `--config`; `~/.reticulum` is never created.
#[test]
fn a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it() {
    relay_rows("a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it");
}

/// `/etc/reticulum/config` (pointed elsewhere for the test) belongs to the system:
/// the stanzas are printed, nothing is written there, and no user service is
/// installed, since one would start a second rnsd on that config.
#[test]
fn a_system_config_under_etc_reticulum_is_print_only_and_skips_the_service() {
    for outcome in
        relay_rows("a_system_config_under_etc_reticulum_is_print_only_and_skips_the_service")
    {
        assert_eq!(
            outcome.calls(),
            "",
            "systemctl must not be called when the system config is in charge"
        );
    }
}

/// An rnsd under uv's tool tree that reports an older version than the pin is
/// upgraded with `uv tool install --force`; `--keep-rnsd` leaves it as it is and says so.
#[test]
fn an_older_rnsd_owned_by_uv_is_upgraded_through_uv_and_keep_rnsd_skips_it() {
    let bash = pinned_bash_or_skip!();
    // A 1.3.5 rnsd under <home>/.local/share/uv/tools, linked from <home>/.local/bin,
    // and a `uv` whose `tool install` bumps it to 1.5.2.
    let seed = |home: &Home, log: &Path| -> (Tools, PathBuf, std::ffi::OsString) {
        let tree = home.path().join(".local/share/uv/tools/rns/bin");
        fs::create_dir_all(&tree).unwrap();
        let real = tree.join("rnsd");
        fs::write(&real, "#!/bin/sh\necho 'rnsd 1.3.5'\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        let local_bin = home.path().join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let linked = local_bin.join("rnsd");
        symlink(&real, &linked).unwrap();
        let tools = Tools::new(home);
        tools.fake(
            "uv",
            log,
            &format!(
                r#"case "$1 $2" in
  "tool install") printf '#!/bin/sh\necho rnsd 1.5.2\n' > "{real}"; exit 0 ;;
  "tool list") echo 'rns v1.3.5'; exit 0 ;;
  "tool dir") echo "{bin}"; exit 0 ;;
esac
exit 1"#,
                real = real.display(),
                bin = local_bin.display()
            ),
        );
        let path = env::join_paths([tools.path().to_path_buf(), local_bin]).unwrap();
        (tools, linked, path)
    };

    let home = Home::new("uv-upgrade");
    let log = home.path().join("calls.log");
    let (_tools, linked, path) = seed(&home, &log);

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(
            "Install: upgrade rnsd 1.3.5 -> 1.5.2 via uv tool install --force --python 3.12 \"rns==1.5.2\""
        ),
        "{out}"
    );
    assert!(
        !recorded(&log).contains("install"),
        "a dry run must not upgrade:\n{}",
        recorded(&log)
    );

    let (code, out, err) = run(home.relay(&bash, &["--no-service"]).env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let calls = recorded(&log);
    assert!(
        calls.contains("uv tool install --force --python 3.12 rns==1.5.2"),
        "{calls}"
    );
    assert!(
        out.contains("Upgrading rnsd 1.3.5 -> 1.5.2 with uv")
            && out.contains(&format!(
                "rnsd ready: {}/rnsd (rnsd 1.5.2)",
                home.bin_dir().display()
            )),
        "{out}"
    );
    assert!(!out.contains("WARNING"), "{out}");
    assert_eq!(fs::read_link(home.bin_dir().join("rnsd")).unwrap(), linked);

    let kept = Home::new("uv-keep");
    let kept_log = kept.path().join("calls.log");
    let (_tools, linked, path) = seed(&kept, &kept_log);
    let (code, out, err) = run(kept
        .relay(&bash, &["--no-service", "--keep-rnsd"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.is_empty(), "{err}");
    assert!(
        out.contains(&format!(
            "Install: reuse {} (already works; rnsd 1.3.5 kept by --keep-rnsd, the pin is 1.5.2)",
            linked.display()
        )),
        "{out}"
    );
    assert!(
        !recorded(&kept_log).contains("uv tool install"),
        "{}",
        recorded(&kept_log)
    );
    assert!(
        out.contains("rnsd ready:") && out.contains("(rnsd 1.3.5)"),
        "{out}"
    );
}

/// An rnsd under pipx's venv tree, linked from `~/.local/bin`, that reports an older
/// version than the pin is upgraded with `pipx install --force`; a dry run only states
/// the plan and `--keep-rnsd` leaves it as it is and says so.
#[test]
fn an_older_rnsd_owned_by_pipx_is_upgraded_through_pipx_and_keep_rnsd_skips_it() {
    let bash = pinned_bash_or_skip!();
    // A 1.3.5 rnsd under <home>/.local/share/pipx/venvs, linked from <home>/.local/bin,
    // and a `pipx` whose `list` names it and whose `install --force` bumps it to 1.5.2.
    let seed = |home: &Home, log: &Path| -> (Tools, PathBuf, std::ffi::OsString) {
        let tree = home.path().join(".local/share/pipx/venvs/rns/bin");
        fs::create_dir_all(&tree).unwrap();
        let real = tree.join("rnsd");
        fs::write(&real, "#!/bin/sh\necho 'rnsd 1.3.5'\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        let local_bin = home.path().join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let linked = local_bin.join("rnsd");
        symlink(&real, &linked).unwrap();
        let tools = Tools::new(home);
        tools.fake(
            "pipx",
            log,
            &format!(
                r#"case "$1 $2" in
  "install --force") printf '#!/bin/sh\necho rnsd 1.5.2\n' > "{real}"; exit 0 ;;
  "list ") echo '   package rns 1.3.5, installed using Python 3.12.3'; echo '    - rnsd'; exit 0 ;;
  "environment --value") echo "{bin}"; exit 0 ;;
esac
exit 1"#,
                real = real.display(),
                bin = local_bin.display()
            ),
        );
        let path = env::join_paths([tools.path().to_path_buf(), local_bin]).unwrap();
        (tools, linked, path)
    };

    let home = Home::new("pipx-upgrade");
    let log = home.path().join("calls.log");
    let (_tools, linked, path) = seed(&home, &log);

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(
            "Install: upgrade rnsd 1.3.5 -> 1.5.2 via pipx install --force \"rns==1.5.2\""
        ),
        "{out}"
    );
    assert!(
        !recorded(&log).contains("install"),
        "a dry run must not upgrade:\n{}",
        recorded(&log)
    );

    let (code, out, err) = run(home.relay(&bash, &["--no-service"]).env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let calls = recorded(&log);
    assert!(calls.contains("pipx install --force rns==1.5.2"), "{calls}");
    assert!(
        out.contains("Upgrading rnsd 1.3.5 -> 1.5.2 with pipx")
            && out.contains(&format!(
                "rnsd ready: {}/rnsd (rnsd 1.5.2)",
                home.bin_dir().display()
            )),
        "{out}"
    );
    assert!(!out.contains("WARNING"), "{out}");
    assert_eq!(fs::read_link(home.bin_dir().join("rnsd")).unwrap(), linked);

    let kept = Home::new("pipx-keep");
    let kept_log = kept.path().join("calls.log");
    let (_tools, linked, path) = seed(&kept, &kept_log);
    let (code, out, err) = run(kept
        .relay(&bash, &["--no-service", "--keep-rnsd"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.is_empty(), "{err}");
    assert!(
        out.contains(&format!(
            "Install: reuse {} (already works; rnsd 1.3.5 kept by --keep-rnsd, the pin is 1.5.2)",
            linked.display()
        )),
        "{out}"
    );
    assert!(
        !recorded(&kept_log).contains("pipx install"),
        "{}",
        recorded(&kept_log)
    );
    assert!(
        out.contains("rnsd ready:") && out.contains("(rnsd 1.3.5)"),
        "{out}"
    );
}

/// An rnsd in the script's own venv, reached through the shim `write_shim` left in
/// `BIN_DIR` (a plain `#!/bin/sh` file, not a symlink), is recognised as venv-owned
/// from the shim's `exec` line and upgraded with the venv's `pip`; a dry run only
/// states the plan and `--keep-rnsd` leaves it as it is and says so.
#[test]
fn an_older_rnsd_behind_the_scripts_own_venv_shim_is_upgraded_through_pip_and_keep_rnsd_skips_it() {
    let bash = pinned_bash_or_skip!();
    // A 1.3.5 rnsd at <XDG_CONFIG_HOME>/coyote/mesh/rns-venv/bin, a venv `python` whose
    // `-m pip install` bumps it to 1.5.2, and BIN_DIR/rnsd written exactly as write_shim
    // writes it. PATH carries neither uv nor pipx, so only the shim can name the owner.
    let seed = |home: &Home, log: &Path| -> (Tools, PathBuf, std::ffi::OsString) {
        let venv = home.config_home().join("coyote/mesh/rns-venv");
        let venv_bin = venv.join("bin");
        fs::create_dir_all(&venv_bin).unwrap();
        let real = venv_bin.join("rnsd");
        fs::write(&real, "#!/bin/sh\necho 'rnsd 1.3.5'\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        let python = venv_bin.join("python");
        fs::write(
            &python,
            format!(
                r#"#!/bin/sh
printf '%s\n' "python $*" >> "{log}"
case "$1 $2 $3" in
  "-m pip install") printf '#!/bin/sh\necho rnsd 1.5.2\n' > "{real}"; exit 0 ;;
esac
exit 1
"#,
                log = log.display(),
                real = real.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
        let bin = home.bin_dir();
        fs::create_dir_all(&bin).unwrap();
        let shim = bin.join("rnsd");
        fs::write(
            &shim,
            format!("#!/bin/sh\nexec \"{}/bin/rnsd\" \"$@\"\n", venv.display()),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools::new(home);
        let path = env::join_paths([tools.path().to_path_buf()]).unwrap();
        (tools, venv, path)
    };

    let home = Home::new("venv-upgrade");
    let log = home.path().join("calls.log");
    let (_tools, venv, path) = seed(&home, &log);
    let shim = home.bin_dir().join("rnsd");

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Install: upgrade rnsd 1.3.5 -> 1.5.2 via \"{}/bin/python\" -m pip install --quiet \"rns==1.5.2\"",
            venv.display()
        )),
        "the shim must name the venv as the owner:\n{out}"
    );
    assert!(
        !recorded(&log).contains("install"),
        "a dry run must not upgrade:\n{}",
        recorded(&log)
    );

    let (code, out, err) = run(home.relay(&bash, &["--no-service"]).env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let calls = recorded(&log);
    assert!(
        calls.contains("python -m pip install --quiet rns==1.5.2"),
        "{calls}"
    );
    assert!(
        out.contains("Upgrading rnsd 1.3.5 -> 1.5.2 with venv")
            && out.contains(&format!("rnsd ready: {} (rnsd 1.5.2)", shim.display())),
        "{out}"
    );
    assert!(!out.contains("WARNING"), "{out}");
    assert!(
        !shim.is_symlink(),
        "the shim stays a plain file; link_rnsd must not replace BIN_DIR's own entry"
    );

    let kept = Home::new("venv-keep");
    let kept_log = kept.path().join("calls.log");
    let (_tools, _venv, path) = seed(&kept, &kept_log);
    let (code, out, err) = run(kept
        .relay(&bash, &["--no-service", "--keep-rnsd"])
        .env("PATH", &path));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.is_empty(), "{err}");
    assert!(
        out.contains(&format!(
            "Install: reuse {} (already works; rnsd 1.3.5 kept by --keep-rnsd, the pin is 1.5.2)",
            kept.bin_dir().join("rnsd").display()
        )),
        "{out}"
    );
    assert!(
        !recorded(&kept_log).contains("pip install"),
        "{}",
        recorded(&kept_log)
    );
    assert!(
        out.contains("rnsd ready:") && out.contains("(rnsd 1.3.5)"),
        "{out}"
    );
}

/// An older rnsd nobody claims is kept, with a warning that names the upgrade
/// commands; a newer one is kept with exactly one warning line.
#[test]
fn an_older_rnsd_of_unknown_owner_is_kept_with_a_warning_and_a_newer_one_earns_one_line() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("version-verdict");
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools
        .fake("uv", &log, "exit 0")
        .fake("rnsd", &log, "echo 'rnsd 1.3.5'");
    let real = tools.path().join("rnsd");

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        &format!(
            "Install: reuse {} (already works; rnsd 1.3.5 is older than the pin 1.5.2 and its installer is unknown; upgrade it yourself or pass --keep-rnsd)",
            real.display()
        ),
        &format!(
            "WARNING: rnsd 1.3.5 at {} is older than the pinned 1.5.2 and this script cannot tell what installed it",
            real.display()
        ),
        "uv tool install --force --python 3.12 \"rns==1.5.2\" or pipx install --force \"rns==1.5.2\"",
        "or pass --keep-rnsd",
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    let calls = recorded(&log);
    assert!(
        !calls.contains("install"),
        "an rnsd of unknown origin is never upgraded:\n{calls}"
    );

    tools.fake("rnsd", &log, "echo 'rnsd 1.6.0'");
    let (code, out, err) = run(home
        .relay(&bash, &["--no-service"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert_eq!(
        out.lines()
            .filter(|line| line.contains(
                "WARNING: rnsd 1.6.0 is newer than the version this script was tested with (1.5.2); continuing"
            ))
            .count(),
        1,
        "{out}"
    );
    assert!(!out.contains("Upgrading"), "{out}");

    let (code, out, err) = run(home
        .relay(&bash, &["--no-service", "--dry-run"])
        .env("PATH", tools.path()));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "Install: reuse {}/rnsd (already works; rnsd 1.6.0 is newer than the version this script was tested with, 1.5.2)",
            home.bin_dir().display()
        )),
        "{out}"
    );
    assert!(
        !out.contains("WARNING"),
        "a dry run states the verdict in the Install: line only:\n{out}"
    );
}

/// The agent is bootstrapped and nothing listens: before exit 3 the run says which
/// config the agent passes, prints the last 10 lines of the launchd log and the
/// daemon's own `Configuration loaded from` line when the log has one.
#[test]
fn the_readiness_failure_names_the_config_dir_and_the_log_tail() {
    let bash = pinned_bash_or_skip!();
    let _port = hold_loopback_4242();
    if loopback_4242_in_use() {
        eprintln!("skipping: something already listens on 127.0.0.1:4242");
        return;
    }
    let home = Home::new("launchd-timeout");
    home.seed_rnsd();
    let log = home.path().join("calls.log");
    let tools = Tools::new(&home);
    tools.uname_answering("Darwin").fake(
        "launchctl",
        &log,
        "case \"$1\" in\n  print) [ -f \"$HOME/launchd.loaded\" ] && exit 0; exit 1 ;;\n  bootstrap) : > \"$HOME/launchd.loaded\"; exit 0 ;;\nesac\nexit 1",
    );
    let daemon_log = home.path().join("Library/Logs/coyote-rnsd.log");
    fs::create_dir_all(daemon_log.parent().unwrap()).unwrap();
    let lines: Vec<String> = (1..=12)
        .map(|n| {
            if n == 11 {
                "[2026-10-12 10:00:00] [Verbose] Configuration loaded from /somewhere/else/config"
                    .to_string()
            } else {
                format!("log line {n}")
            }
        })
        .collect();
    fs::write(&daemon_log, format!("{}\n", lines.join("\n"))).unwrap();

    let (code, out, err) = run(home
        .relay(&bash, &[])
        .env("PATH", tools.path())
        .env("COYOTE_MESH_READY_TIMEOUT", "1"));
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    for needle in [
        &format!(
            "The service starts rnsd with --config {}/.reticulum, so it read {}",
            home.path().display(),
            home.reticulum_config().display()
        ),
        &format!("Last 10 lines of {}:", daemon_log.display()),
        "log line 12\n",
        "The daemon reported: [2026-10-12 10:00:00] [Verbose] Configuration loaded from /somewhere/else/config",
        FIREWALL_POINTER,
    ] {
        assert!(out.contains(needle), "{needle:?} missing:\n{out}");
    }
    assert!(
        !out.contains("log line 2\n"),
        "only the last 10 lines are printed:\n{out}"
    );
    assert!(!out.contains("does not name the config file"), "{out}");
    assert!(
        err.contains("did not open 127.0.0.1:4242 within 1s"),
        "{err}"
    );
    assert!(!out.contains("Next: start coyote"), "{out}");
}

/// The lines of the Reticulum config the plan (or a real run) prints, from the
/// `# Reticulum configuration written by` header to the line before the next
/// `[coyote-mesh]` log line, each trimmed, blank lines dropped: the shape a reader
/// compares against the wiki's fenced block.
fn planned_config_lines(plan: &str) -> Vec<String> {
    plan.lines()
        .skip_while(|line| !line.starts_with("# Reticulum configuration written by"))
        .take_while(|line| !line.starts_with("[coyote-mesh]"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// The fenced ```text blocks of a wiki section, each as trimmed non-blank lines, in
/// page order.
fn fenced_text_blocks(section: &str) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in section.lines() {
        let trimmed = line.trim();
        match current.as_mut() {
            None if trimmed == "```text" => current = Some(Vec::new()),
            None => {}
            Some(_) if trimmed == "```" => blocks.push(current.take().unwrap()),
            Some(block) if !trimmed.is_empty() => block.push(trimmed.to_string()),
            Some(_) => {}
        }
    }
    blocks
}

/// The wiki checkout named by `COYOTE_WIKI_DIR` (relative to the repo root), or `None`
/// after the conventional `skipping:` line; a set variable that is not a wiki is a failure.
fn wiki_dir() -> Option<PathBuf> {
    let value = env::var_os("COYOTE_WIKI_DIR")
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())?;
    let dir = repo_root().join(value);
    assert!(
        dir.join("Mesh-Deployment.md").is_file(),
        "COYOTE_WIKI_DIR={} has no Mesh-Deployment.md; point it at a coyote.wiki checkout",
        dir.display()
    );
    Some(dir)
}

/// The text under `heading`, an `## ` line of `page`, up to the next `## ` heading.
fn wiki_section(page: &str, heading: &str) -> String {
    let marker = format!("\n{heading}\n");
    let at = page
        .find(&marker)
        .unwrap_or_else(|| panic!("Mesh-Deployment.md has no `{heading}` heading"));
    let body = &page[at + marker.len()..];
    let end = body.find("\n## ").unwrap_or(body.len());
    body[..end].to_string()
}

/// A first-time reader follows `Mesh-Deployment.md`'s "Setting up rnsd" with the dry
/// run: the config the plan prints is the page's fenced block line for line (trimmed,
/// in order), it pins the shared instance Coyote's shipped `type: local` entry attaches
/// through (`share_instance = Yes`, `shared_instance_port = 37428`,
/// `instance_name = default`, consecutive) and keeps the 4242 listener for the remote
/// rungs, the `[[Coyote Sessions]]` comment says sessions on this host attach over the
/// shared instance instead, and the matching-config snippet after the diagnostics line
/// is the bare `type: local` entry with no `private`/`host`/`port` left in it. With
/// `--relay HOST:PORT` the only added lines are the page's second fenced block. The
/// script-side checks run on every run; the page comparison needs `COYOTE_WIKI_DIR`.
#[test]
fn the_dry_run_plan_is_the_config_block_the_deployment_page_quotes_line_for_line() {
    let bash = pinned_bash_or_skip!();
    let home = Home::new("plan-vs-wiki");

    let (code, out, err) = run(&mut home.relay(&bash, &["--no-service", "--dry-run"]));
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let plain = planned_config_lines(&out);
    assert!(
        plain.first().is_some_and(|line| {
            line == "# Reticulum configuration written by scripts/mesh-relay.sh for Coyote mesh."
        }),
        "the plan does not open with the config header:\n{out}"
    );
    let at = |needle: &str| {
        plain
            .iter()
            .position(|line| line == needle)
            .unwrap_or_else(|| panic!("the planned config has no line {needle:?}:\n{out}"))
    };
    let share = at("share_instance = Yes");
    assert_eq!(
        &plain[share..share + 3],
        [
            "share_instance = Yes",
            "shared_instance_port = 37428",
            "instance_name = default",
        ],
        "the three shared-instance keys are not consecutive:\n{out}"
    );
    assert!(
        at("[reticulum]") < share && share < at("[logging]"),
        "the shared-instance keys are not in the [reticulum] section:\n{out}"
    );
    let sessions = at("[[Coyote Sessions]]");
    assert_eq!(
        &plain[sessions..sessions + 5],
        [
            "[[Coyote Sessions]]",
            "type = TCPServerInterface",
            "enabled = Yes",
            "listen_ip = 127.0.0.1",
            "listen_port = 4242",
        ],
        "the 4242 listener for the remote rungs changed:\n{out}"
    );
    assert_eq!(
        &plain[sessions - 2..sessions],
        [
            "# address they can reach and firewall the port. Sessions on this host attach over the",
            "# shared instance instead.",
        ],
        "the [[Coyote Sessions]] comment no longer says sessions on this host attach over the shared instance:\n{out}"
    );
    assert!(
        !plain.iter().any(|line| line.contains("loopback hop")),
        "the planned config still calls the 4242 listener the loopback hop:\n{out}"
    );

    let diagnostics = out
        .find("[coyote-mesh] Diagnostics: 'rnstatus' attaches to the shared instance and lists its interfaces\n")
        .unwrap_or_else(|| panic!("the plan lacks the rnstatus diagnostics line:\n{out}"));
    let tail = &out[diagnostics..];
    let snippet_at = tail
        .find("\nmesh:\n")
        .unwrap_or_else(|| panic!("no `mesh:` snippet after the diagnostics line:\n{tail}"));
    let snippet = &tail[snippet_at + 1..];
    assert!(
        snippet.starts_with("mesh:\n  interfaces:\n    - type: local\n\n[coyote-mesh] Next: start coyote and run `.mesh on`\n"),
        "the matching-config snippet is not the bare `type: local` entry followed by the Next line:\n{snippet}"
    );
    for stale in ["type: private", "host: 127.0.0.1", "port: 4242"] {
        assert!(
            !snippet.contains(stale),
            "the matching-config snippet still carries {stale:?}:\n{snippet}"
        );
    }
    assert_eq!(
        home.entries(),
        Vec::<String>::new(),
        "the dry run created files"
    );

    // The page writes the stanza with `HOST`/`PORT` placeholders; the script wants a real
    // numeric port, so the probe dials a concrete pair and substitutes when comparing.
    let (code, relay_out, err) = run(&mut home.relay(
        &bash,
        &[
            "--no-service",
            "--dry-run",
            "--relay",
            "relay.example.org:4242",
        ],
    ));
    assert_eq!(code, 0, "stdout:\n{relay_out}\nstderr:\n{err}");
    let with_relay = planned_config_lines(&relay_out);
    assert_eq!(
        &with_relay[..plain.len()],
        &plain[..],
        "the relay plan does not start with the plain plan's config:\n{relay_out}"
    );
    let relay_stanza = &with_relay[plain.len()..];
    assert_eq!(
        relay_stanza,
        [
            "# Your team's relay (a propagation node or another rnsd reachable over the network).",
            "[[Team Relay]]",
            "type = TCPClientInterface",
            "enabled = Yes",
            "target_host = relay.example.org",
            "target_port = 4242",
        ],
        "the relay stanza changed:\n{relay_out}"
    );
    assert_eq!(
        home.entries(),
        Vec::<String>::new(),
        "the relay dry run created files"
    );

    let Some(wiki) = wiki_dir() else {
        eprintln!("skipping the page comparison: COYOTE_WIKI_DIR unset");
        return;
    };
    let page = fs::read_to_string(wiki.join("Mesh-Deployment.md")).unwrap();
    let setup = wiki_section(&page, "## Setting up rnsd");
    let blocks = fenced_text_blocks(&setup);
    assert!(
        blocks.len() >= 2,
        "Mesh-Deployment.md's `## Setting up rnsd` has fewer than two fenced text blocks"
    );
    assert_eq!(
        plain, blocks[0],
        "the config the dry run prints is not Mesh-Deployment.md's first fenced block, line for line"
    );
    let page_stanza: Vec<String> = blocks[1]
        .iter()
        .map(|line| {
            line.replace("= HOST", "= relay.example.org")
                .replace("= PORT", "= 4242")
        })
        .collect();
    assert_eq!(
        relay_stanza, page_stanza,
        "the `--relay` stanza the dry run appends is not Mesh-Deployment.md's second fenced block"
    );

    let two_laptops = wiki_section(&page, "## Two laptops on one network");
    let snippet_lines: Vec<&str> = snippet.lines().take(3).collect();
    let yaml: Vec<String> = two_laptops
        .lines()
        .skip_while(|line| line.trim() != "```yaml")
        .skip(1)
        .take_while(|line| line.trim() != "```")
        .map(|line| line.trim_end().to_string())
        .collect();
    let yaml_trimmed: Vec<&str> = yaml.iter().map(|line| line.trim()).collect();
    assert_eq!(
        yaml_trimmed,
        ["mesh:", "enabled: true", "interfaces:", "- type: local"],
        "Mesh-Deployment.md's `## Two laptops on one network` yaml block is not the local entry under enabled: true"
    );
    assert_eq!(
        snippet_lines
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>(),
        ["mesh:", "interfaces:", "- type: local"],
        "the script's matching-config snippet and the page's yaml block disagree on the interfaces entry"
    );

    // The silent-LAN fix: one host listens on its LAN address, the others run the script
    // with `--relay`, and the page shows the stanza that run adds.
    let (code, lan_out, err) = run(&mut home.relay(
        &bash,
        &["--no-service", "--dry-run", "--relay", "192.168.0.84:4244"],
    ));
    assert_eq!(code, 0, "stdout:\n{lan_out}\nstderr:\n{err}");
    let lan_relay_stanza = planned_config_lines(&lan_out)[plain.len()..].to_vec();
    let silent = wiki_section(&page, "## When the LAN is silent");
    let silent_blocks = fenced_text_blocks(&silent);
    let server = silent_blocks
        .iter()
        .find(|block| block.iter().any(|line| line == "[[LAN Relay]]"))
        .unwrap_or_else(|| {
            panic!("`## When the LAN is silent` has no [[LAN Relay]] block:\n{silent}")
        });
    for line in [
        "type = TCPServerInterface",
        "enabled = Yes",
        "listen_ip = 192.168.0.84",
        "listen_port = 4244",
    ] {
        assert!(
            server.iter().any(|have| have == line),
            "the [[LAN Relay]] block lacks {line:?}: {server:?}"
        );
    }
    assert!(
        silent_blocks.contains(&lan_relay_stanza),
        "`## When the LAN is silent` does not show the stanza `--relay 192.168.0.84:4244` adds: {lan_relay_stanza:?}"
    );
    assert!(
        silent.contains("scripts/mesh-relay.sh --relay 192.168.0.84:4244"),
        "{silent}"
    );
}

/// The planned config, split into `(section, key, value)` the way rnsd's ConfigObj reads
/// it: `[x]` opens a section, `[[y]]` a subsection; comments and blanks are skipped.
fn config_keys(plan: &str) -> Vec<(String, String, String)> {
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

/// The shared-instance keys Coyote's default `local` entry attaches through sit in the
/// `[reticulum]` section, where rnsd reads them, with Reticulum's default values.
#[test]
fn the_shared_instance_keys_land_in_the_reticulum_section() {
    for outcome in relay_rows("the_shared_instance_keys_land_in_the_reticulum_section") {
        let out = &outcome.stdout;
        let keys = config_keys(out);
        for (k, v) in [
            ("share_instance", "Yes"),
            ("shared_instance_port", "37428"),
            ("instance_name", "default"),
        ] {
            let hits: Vec<_> = keys.iter().filter(|(_, key, _)| key == k).collect();
            assert_eq!(hits.len(), 1, "{k} must appear exactly once:\n{out}");
            assert_eq!(hits[0].0, "[reticulum]", "{k} outside [reticulum]:\n{out}");
            assert_eq!(hits[0].2, v, "{k} has the wrong value:\n{out}");
        }
        assert!(
            !keys.iter().any(|(_, k, _)| k == "shared_instance_type"),
            "the comment says the port is inert on Linux unless shared_instance_type = tcp; the config must not set it:\n{out}"
        );
    }
}

/// The comment block directly above the `[[Coyote Sessions]]` header of a planned
/// config, its `#` lines trimmed and joined with spaces.
fn sessions_comment(plan: &str) -> String {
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
fn misadvertises_the_listener(comment: &str, listen_ip: &str) -> bool {
    let comment = comment.to_lowercase();
    let invites_other_hosts = comment.contains("other hosts") || comment.contains("--relay");
    invites_other_hosts && listen_ip.starts_with("127.") && !comment.contains("loopback only")
}

/// A listener the written config offers to other hosts must say it listens on loopback
/// only while `listen_ip` is a loopback address, since such a listener refuses every
/// connection that does not originate on this machine.
#[test]
fn a_listener_advertised_to_other_hosts_is_not_bound_to_loopback_only() {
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

    for outcome in relay_rows("a_listener_advertised_to_other_hosts_is_not_bound_to_loopback_only")
    {
        let out = &outcome.stdout;
        let listen_ip = config_keys(out)
            .into_iter()
            .find(|(s, k, _)| s.ends_with("[[Coyote Sessions]]") && k == "listen_ip")
            .map(|(_, _, v)| v)
            .expect("[[Coyote Sessions]] has a listen_ip");
        let comment = sessions_comment(out);
        assert!(
            !misadvertises_the_listener(&comment, &listen_ip),
            "the [[Coyote Sessions]] comment offers the listener to other hosts but it binds listen_ip = {listen_ip}, which only this machine can reach, and the comment does not say so: {comment:?}"
        );
        if listen_ip.starts_with("127.") {
            assert!(
                comment.starts_with(
                    "The TCP hop for a session configured with type: private at 127.0.0.1:4242. It listens on loopback only:"
                ),
                "the [[Coyote Sessions]] comment does not say the listener is loopback-only while listen_ip = {listen_ip}:\n{out}"
            );
        }
    }
}
