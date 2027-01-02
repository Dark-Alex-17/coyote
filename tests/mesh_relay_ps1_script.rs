//! Runs rows of `CASES` against `scripts/mesh-relay.ps1` the way the bash executor in
//! `tests/mesh_relay_script.rs` runs them against `scripts/mesh-relay.sh`: a child `pwsh`
//! under a throwaway profile, judged by exit code, output and what lands on disk. A row
//! runs with its `flags_ps1` and is held to the row's expectations, with the row's `ps1`
//! swaps applied where the ps1 words a line differently. Stand-ins for `uv`, `pipx` and
//! `py` on PATH give the install ladder something to plan with, and a row that seeds
//! rnsd gets a stand-in `rnsd.cmd` in `BIN_DIR`. `assert_cannot_install_or_register`
//! keeps every run off `Install-Rnsd` and `Install-Service`, so nothing is installed and
//! no Scheduled Task is touched, even on a Windows runner that runs the real script.
//! A row of `RESIDUAL_CHECK_ROWS` is checked by the body of its test here, as in the
//! bash executor.
//!
//! On Windows the script runs as it is. Elsewhere it stops with exit 2 before doing
//! anything, so `RELAY_DRIVER` runs its text with the two Windows probes answered and
//! every other statement as written. Without `pwsh` on PATH the tests print `skipping:`.

mod support;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use support::relay_cases::{
    BLANK, CASES, Entries, Ps1Flags, RESIDUAL_CHECK_ROWS, RelayCase, ToolPath,
    assert_heartbeat_block_matches_the_template, assert_matches_the_template,
    assert_no_announce_rate_setting, assert_same_lines,
    assert_the_listener_predicate_judges_its_table, config_keys, fn_body, is_test_at, is_word_char,
    misadvertises_the_listener, render_template, reticulum_template, runs_its_rows,
    sessions_comment, without_comments,
};
#[cfg(unix)]
use support::relay_cases::{HEARTBEAT, RELAY_LANDS, rows_bash};
use support::script::{stand_in_file_name, write_echo_command};

fn repo_root() -> PathBuf {
    long_form(PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn script() -> PathBuf {
    repo_root().join("scripts").join("mesh-relay.ps1")
}

/// Runs `scripts/mesh-relay.ps1`, named by `COYOTE_RELAY_PS1`, off Windows, with the
/// script's arguments. The probe table is the only place the run departs from the file.
/// The driver's own failures exit 70, a code the script never uses, so no row's
/// expected exit can pass for one.
const RELAY_DRIVER: &str = r#"Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Stop-Driver([string]$Message) {
  [Console]::Error.WriteLine("relay driver: $Message")
  exit 70
}

# Each top-level statement on the left, matched exactly once, runs as the one on the
# right: this host is Windows, and the user is not an Administrator.
$relayProbeAnswers = [ordered]@{
  '$isWin = [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform([System.Runtime.InteropServices.OSPlatform]::Windows)' = '$isWin = $true'
  '$identity = [Security.Principal.WindowsIdentity]::GetCurrent()' = '$identity = $null'
  '$isAdmin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)' = '$isAdmin = $false'
}

$relayPath = $env:COYOTE_RELAY_PS1
$relayTokens = $null
$relayErrors = $null
$relayAst = [System.Management.Automation.Language.Parser]::ParseFile($relayPath, [ref]$relayTokens, [ref]$relayErrors)
if ($relayErrors.Count -gt 0) { Stop-Driver "parse errors in ${relayPath}: $($relayErrors -join "`n")" }
$relayText = $relayAst.Extent.Text
$relayBase = $relayAst.Extent.StartOffset
$relaySplices = foreach ($probe in $relayProbeAnswers.Keys) {
  $found = @($relayAst.EndBlock.Statements | Where-Object { $_.Extent.Text -ceq $probe })
  if ($found.Count -ne 1) { Stop-Driver "expected exactly one top-level statement $probe in $relayPath, found $($found.Count)" }
  [pscustomobject]@{
    Start = $found[0].Extent.StartOffset - $relayBase
    End = $found[0].Extent.EndOffset - $relayBase
    Text = $relayProbeAnswers[$probe]
  }
}
foreach ($splice in @($relaySplices | Sort-Object Start -Descending)) {
  $relayText = $relayText.Substring(0, $splice.Start) + $splice.Text + $relayText.Substring($splice.End)
}

# Dot-sourced so the script's $script: variables and its top-level ones share one scope,
# as they do when the file runs; @args keeps each -Name a parameter name for the binder.
. ([scriptblock]::Create($relayText)) @args
"#;

/// A row's throwaway dirs. `home` is the profile the script sees; the pwsh caches, the
/// stand-ins and the driver sit beside it, except pwsh's startup profile cache on
/// Windows, which [`Profile::entries`] leaves out, so a check of what the HOME holds
/// sees only what the script wrote.
struct Profile {
    root: PathBuf,
}

impl Profile {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            long_form(env::temp_dir()).join(format!("coyote-mesh-relay-ps1-{label}-{unique}"));
        fs::create_dir_all(root.join("home")).unwrap();
        Profile { root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn stand_ins(&self) -> PathBuf {
        self.root.join("stand-ins")
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn driver(&self) -> PathBuf {
        self.root.join("relay-driver.ps1")
    }

    /// Everything under the HOME, relative, `/`-separated, sorted, and on Windows
    /// [`without_pwsh_cache`].
    fn entries(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            if let Ok(read) = fs::read_dir(dir) {
                for entry in read.flatten() {
                    let path = entry.path();
                    let relative: Vec<String> = path
                        .strip_prefix(root)
                        .unwrap()
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    out.push(relative.join("/"));
                    if path.is_dir() {
                        walk(&path, root, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.home(), &self.home(), &mut out);
        out.sort();
        if cfg!(windows) {
            without_pwsh_cache(out)
        } else {
            out
        }
    }

    /// Sets the variables every pwsh run under this profile gets. pwsh rewrites its
    /// caches, unlocked, as it exits, and the rows run in parallel, so each run keeps its
    /// own module analysis cache, and off Windows its own startup profile cache too (see
    /// `tests/mesh_relay_task.rs`). On Windows pwsh puts the startup profile cache in the
    /// local app data known folder, which neither `XDG_CACHE_HOME` nor `LOCALAPPDATA`
    /// moves but `USERPROFILE` does, so a run with the row's HOME as its profile keeps
    /// it in that HOME.
    fn pwsh(&self, pwsh: &Path) -> Command {
        let cache = self.cache();
        let mut cmd = Command::new(pwsh);
        cmd.arg("-NoProfile")
            .arg("-NonInteractive")
            .current_dir(repo_root())
            .env("XDG_CACHE_HOME", &cache)
            .env(
                "PSModuleAnalysisCachePath",
                cache.join("ModuleAnalysisCache"),
            )
            .stdin(Stdio::null());
        cmd
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// `path` in its long form. On Windows the temp dir or the checkout may sit under an 8.3
/// short path, and the script expands `BIN_DIR` through `GetFullPath` but prints the
/// paths it joins onto `USERPROFILE` as given, so every path handed to the script is
/// built in long form. A canonical form not on a drive letter, such as UNC, panics
/// rather than being compared in the wrong form. Off Windows `path` comes back unchanged.
fn long_form(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let canonical =
        fs::canonicalize(&path).unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()));
    let canonical_str = canonical.to_str().unwrap_or_else(|| {
        panic!(
            "{} canonicalizes to a path that is not UTF-8",
            path.display()
        )
    });
    PathBuf::from(drive_path_of_verbatim(canonical_str).unwrap_or_else(|| {
        panic!(
            "{} canonicalizes to {}, which is not a \\\\?\\ path on a drive letter",
            path.display(),
            canonical.display()
        )
    }))
}

/// The drive path inside the verbatim path `canonical`: the text after `\\?\` when it
/// starts with a drive letter and `:`, `None` for any other form.
fn drive_path_of_verbatim(canonical: &str) -> Option<&str> {
    canonical
        .strip_prefix(r"\\?\")
        .filter(|rest| matches!(rest.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()))
}

/// Where pwsh on Windows keeps its startup profile cache, relative to the HOME.
const PWSH_CACHE: &str = "AppData/Local/Microsoft/PowerShell";

/// `entries` less pwsh's startup profile cache: [`PWSH_CACHE`], everything under it,
/// and, when the cache is there, each of its ancestors with nothing else under it. pwsh
/// keeps that cache under the local app data known folder, which follows `USERPROFILE`,
/// and the script reads `USERPROFILE`, so the cache cannot be moved out of the HOME.
fn without_pwsh_cache(entries: Vec<String>) -> Vec<String> {
    let ancestors: Vec<&str> = PWSH_CACHE
        .match_indices('/')
        .map(|(at, _)| &PWSH_CACHE[..at])
        .collect();
    let lies_under = |entry: &str, dir: &str| {
        entry
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let has_cache = entries
        .iter()
        .any(|entry| entry == PWSH_CACHE || lies_under(entry, PWSH_CACHE));
    let outside_cache: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry != PWSH_CACHE && !lies_under(entry, PWSH_CACHE))
        .collect();
    let holds_more = |dir: &str| {
        outside_cache
            .iter()
            .any(|entry| lies_under(entry, dir) && !ancestors.contains(&entry.as_str()))
    };
    outside_cache
        .iter()
        .filter(|entry| !has_cache || !ancestors.contains(&entry.as_str()) || holds_more(entry))
        .cloned()
        .collect()
}

/// `relative`, `/`-separated, under `root` with the platform's separators.
fn under(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn write_with_parents(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// `text` with each token replaced by its path. The `/`-separated tail that follows a
/// token is part of that path, so on Windows it takes `\` as the paths the script
/// prints do.
fn fill(text: &str, tokens: &[(&str, String)]) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((at, token, path)) = tokens
        .iter()
        .filter_map(|(token, path)| rest.find(token).map(|at| (at, *token, path)))
        .min_by_key(|(at, ..)| *at)
    {
        out.push_str(&rest[..at]);
        out.push_str(path);
        rest = &rest[at + token.len()..];
        let end = rest
            .find(|c: char| c.is_whitespace() || "\"'{".contains(c))
            .unwrap_or(rest.len());
        if cfg!(windows) {
            out.push_str(&rest[..end].replace('/', "\\"));
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The ps1 spelling of a flag of an earlier run, which rows give in the bash spelling.
/// A value passes through.
fn ps1_spelling(flag: &str) -> &str {
    match flag {
        "--relay" => "-Relay",
        "--version" => "-Version",
        "--bin-dir" => "-BinDir",
        "--no-service" => "-NoService",
        "--keep-rnsd" => "-KeepRnsd",
        "--dry-run" => "-DryRun",
        "--allow-root" => "-AllowRoot",
        "--help" => "-Help",
        value => {
            assert!(!value.starts_with("--"), "no ps1 spelling for {value}");
            value
        }
    }
}

/// Whether this session is elevated, as the ps1's own check sees it; GitHub's Windows
/// runners are. Always false elsewhere, where the driver answers that check.
fn running_as_administrator(pwsh: &Path, profile: &Profile) -> bool {
    static ADMIN: OnceLock<bool> = OnceLock::new();
    cfg!(windows)
        && *ADMIN.get_or_init(|| {
            let out = profile
                .pwsh(pwsh)
                .arg("-Command")
                .arg("([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)")
                .output()
                .expect("spawn pwsh");
            let answer = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert!(
                out.status.success() && (answer == "True" || answer == "False"),
                "the Administrator probe answered {answer:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            answer == "True"
        })
}

/// A row runs here when it has ps1 flags.
fn runs_here(case: &RelayCase) -> bool {
    matches!(case.flags_ps1, Ps1Flags::Mapped(_))
}

/// What one row left behind, for the checks a row cannot carry as data.
struct Outcome {
    case: &'static RelayCase,
    flags: &'static [&'static str],
    stdout: String,
    profile: Profile,
}

impl Outcome {
    /// The Reticulum config at the row's `seed_at`.
    fn config(&self) -> PathBuf {
        under(&self.profile.home(), self.case.seed_at.relative())
    }
}

/// Runs the rows of `CASES` that name `test` and run here, each under a profile of its
/// own, and checks what each row states. Empty when there is no pwsh to run them under.
fn ps1_rows(test: &str) -> Vec<Outcome> {
    let cases: Vec<&'static RelayCase> = CASES
        .iter()
        .filter(|case| case.test == test && runs_here(case))
        .collect();
    assert!(!cases.is_empty(), "no row of {test} runs against the ps1");
    let Some(pwsh) = support::script::pwsh() else {
        eprintln!("skipping: no pwsh on PATH");
        return Vec::new();
    };
    cases
        .into_iter()
        .map(|case| run_case(&pwsh, case))
        .collect()
}

/// `piece`, or what the ps1 says in its place.
fn swapped(piece: &'static str, swaps: &[(&'static str, &'static str)]) -> &'static str {
    swaps
        .iter()
        .find(|(bash, _)| *bash == piece)
        .map_or(piece, |(_, ps1)| ps1)
}

/// Fails unless every run of the row, earlier runs included, stops short of installing
/// rnsd and of registering the Scheduled Task: it passes `-Help` or `-DryRun`, or it
/// finds the seeded `rnsd.cmd` in the default `BIN_DIR` and passes `-NoService`.
fn assert_cannot_install_or_register(case: &RelayCase) {
    let name = case.name;
    let Ps1Flags::Mapped(flags) = case.flags_ps1 else {
        panic!("{name}: the row has no ps1 flags");
    };
    let befores: Vec<Vec<&str>> = case
        .before
        .iter()
        .map(|before| before.iter().map(|flag| ps1_spelling(flag)).collect())
        .collect();
    let runs = befores
        .iter()
        .map(|flags| ("the earlier run", flags.as_slice()))
        .chain([("the run", flags)]);
    for (which, flags) in runs {
        if flags.contains(&"-Help") || flags.contains(&"-DryRun") {
            continue;
        }
        let finds_the_seeded_rnsd = case.seed_rnsd
            && !flags.contains(&"-BinDir")
            && !case.env.iter().any(|(key, _)| *key == "BIN_DIR")
            && !case.env_remove.contains(&"BIN_DIR");
        assert!(
            finds_the_seeded_rnsd,
            "{name}: {which} {flags:?} would install rnsd; pass -DryRun, or seed rnsd in the default BIN_DIR"
        );
        assert!(
            flags.contains(&"-NoService"),
            "{name}: {which} {flags:?} would register a Scheduled Task; pass -NoService or -DryRun"
        );
    }
}

/// The row's ps1 flags, after failing unless the row has a shape this executor runs:
/// mapped flags, an outcome stated in the row or checked by its test, none of the POSIX
/// set-up or readiness waits the bash executor provides, and no `{tools}` or `{uid}`
/// token, which this executor has no value for.
fn assert_row_shape_runs_here(case: &RelayCase) -> &'static [&'static str] {
    let name = case.name;
    let Ps1Flags::Mapped(flags) = case.flags_ps1 else {
        panic!("{name}: the row has no ps1 flags");
    };
    assert!(
        case.states_an_outcome() || RESIDUAL_CHECK_ROWS.contains(&name),
        "{name}: the row states nothing beyond its exit code and is no row of RESIDUAL_CHECK_ROWS; give it an expectation, or list it in RESIDUAL_CHECK_ROWS and check its outcome in its test"
    );
    assert!(
        matches!(case.tools, ToolPath::Inherited)
            && case.seed_scripts.is_empty()
            && case.seed_links.is_empty()
            && case.host_tool_links.is_empty()
            && case.path_after_tools.is_empty()
            && !case.readiness_may_time_out
            && !case.before_may_time_out,
        "{name}: the row sets up POSIX tools or a readiness wait, which this executor does not"
    );
    let mut texts: Vec<&str> = flags.to_vec();
    texts.extend(case.before.iter().flat_map(|before| before.iter().copied()));
    texts.extend(case.env.iter().map(|(_, value)| *value));
    texts.extend(case.seed_files.iter().map(|(_, text)| *text));
    texts.extend_from_slice(case.before_stdout_substrings);
    texts.extend_from_slice(case.stdout_substrings);
    texts.extend_from_slice(case.stdout_absent);
    texts.extend(case.stdout_counts.iter().map(|(needle, _)| *needle));
    texts.extend_from_slice(case.stdout_tail);
    texts.extend_from_slice(case.stderr_substrings);
    texts.extend_from_slice(case.stderr_absent);
    texts.extend(case.stderr_equals);
    if let Some(ps1) = case.ps1 {
        texts.extend(
            ps1.stdout_swaps
                .iter()
                .chain(ps1.stderr_swaps)
                .map(|(_, text)| *text),
        );
    }
    for token in ["{tools}", "{uid}"] {
        if let Some(text) = texts.iter().find(|text| text.contains(token)) {
            panic!("{name}: {text:?} carries {token}, which this executor does not fill");
        }
    }
    flags
}

fn run_case(pwsh: &Path, case: &'static RelayCase) -> Outcome {
    let name = case.name;
    let flags = assert_row_shape_runs_here(case);
    assert_cannot_install_or_register(case);
    let (exit, stdout_swaps, stderr_swaps) = match case.ps1 {
        Some(ps1) => (
            ps1.exit.unwrap_or(case.exit),
            ps1.stdout_swaps,
            ps1.stderr_swaps,
        ),
        None => (case.exit, &[][..], &[][..]),
    };
    let stdout_pieces: Vec<&str> = case
        .stdout_substrings
        .iter()
        .chain(case.stdout_absent)
        .chain(case.stdout_tail)
        .copied()
        .chain(case.stdout_counts.iter().map(|(needle, _)| *needle))
        .collect();
    let stderr_pieces: Vec<&str> = case
        .stderr_substrings
        .iter()
        .chain(case.stderr_absent)
        .copied()
        .chain(case.stderr_equals)
        .collect();
    for (bash, _) in stdout_swaps {
        assert!(
            stdout_pieces.contains(bash),
            "{name}: the stdout swap of {bash:?} matches no expected piece"
        );
    }
    for (bash, _) in stderr_swaps {
        assert!(
            stderr_pieces.contains(bash),
            "{name}: the stderr swap of {bash:?} matches no expected piece"
        );
    }

    let profile = Profile::new(name);
    let home = profile.home();
    let config = under(&home, case.seed_at.relative());
    let bin_dir = home.join("bin");
    let tokens = [
        ("{home}", home.display().to_string()),
        ("{config}", config.display().to_string()),
        ("{bin_dir}", bin_dir.display().to_string()),
        ("{repo}", repo_root().display().to_string()),
    ];
    let filled = |text: &str| fill(text, &tokens);
    if case.seed_rnsd {
        fs::create_dir_all(&bin_dir).unwrap();
        write_echo_command(&bin_dir.join("rnsd.cmd"), &["rnsd 1.6.2"]);
    }
    if let Some(text) = &case.seed_config {
        write_with_parents(&config, &text.render());
    }
    for (relative, text) in case.seed_files {
        write_with_parents(&under(&home, relative), &filled(text));
    }
    // No row run here calls these: with them on PATH, a run without an rnsd plans its
    // install as a host with an installer would, instead of stopping for want of one.
    // Resolve-InstallRung takes uv before pipx and py, so the rung is uv and py is never
    // probed; were it, its silent exit 0 would read as a Python 3.9 or later.
    fs::create_dir_all(profile.stand_ins()).unwrap();
    for tool in ["uv", "pipx", "py"] {
        write_echo_command(&profile.stand_ins().join(stand_in_file_name(tool)), &[]);
    }
    let mut path = vec![profile.stand_ins()];
    if cfg!(windows) {
        // cmd.exe runs the `.cmd` stand-ins.
        path.push(PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot")).join("System32"));
    } else {
        fs::write(profile.driver(), RELAY_DRIVER).unwrap();
    }
    let path = env::join_paths(path).unwrap();
    let allow_root = case.allow_root_when_root && running_as_administrator(pwsh, &profile);

    let command = |flags: &[&str]| {
        let mut cmd = profile.pwsh(pwsh);
        if cfg!(windows) {
            cmd.arg("-File").arg(script());
        } else {
            cmd.arg("-File")
                .arg(profile.driver())
                .env("COYOTE_RELAY_PS1", script());
        }
        cmd.args(flags.iter().map(|flag| filled(flag)));
        if allow_root {
            cmd.arg("-AllowRoot");
        }
        cmd.env("USERPROFILE", &home)
            .env("APPDATA", home.join("AppData").join("Roaming"))
            .env("LOCALAPPDATA", home.join("AppData").join("Local"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("BIN_DIR", &bin_dir)
            .env("PATH", &path)
            .env_remove("COYOTE_CONFIG_DIR");
        for (key, value) in case.env {
            cmd.env(key, filled(value));
        }
        for key in case.env_remove {
            cmd.env_remove(key);
        }
        let out = cmd.output().expect("spawn pwsh");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
        (
            out.status.code().unwrap_or(-1),
            text(&out.stdout),
            text(&out.stderr),
        )
    };

    for before in case.before {
        let flags: Vec<&str> = before.iter().map(|flag| ps1_spelling(flag)).collect();
        let (code, out, err) = command(&flags);
        assert_eq!(
            code, 0,
            "{name}: the earlier run {flags:?} exited {code}: stdout:\n{out}\nstderr:\n{err}"
        );
        for needle in case
            .before_stdout_substrings
            .iter()
            .map(|needle| filled(needle))
        {
            assert!(
                out.contains(&needle),
                "{name}: the earlier run {flags:?}: stdout lacks {needle:?}:\n{out}"
            );
        }
    }
    let kept: Vec<(PathBuf, Vec<u8>, SystemTime)> = case
        .unchanged_files
        .iter()
        .map(|relative| {
            let file = under(&home, relative);
            let bytes = fs::read(&file).unwrap_or_else(|e| panic!("{name}: {relative}: {e}"));
            let modified = fs::metadata(&file).unwrap().modified().unwrap();
            (file, bytes, modified)
        })
        .collect();
    let entries_before = profile.entries();

    let (code, stdout, stderr) = command(flags);

    assert_eq!(
        code, exit,
        "{name}: exit {code}, expected {exit}: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for needle in case
        .stdout_substrings
        .iter()
        .map(|needle| filled(swapped(needle, stdout_swaps)))
    {
        assert!(
            stdout.contains(&needle),
            "{name}: stdout lacks {needle:?}:\n{stdout}"
        );
    }
    for absent in case
        .stdout_absent
        .iter()
        .map(|absent| filled(swapped(absent, stdout_swaps)))
    {
        assert!(
            !stdout.contains(&absent),
            "{name}: stdout holds {absent:?}:\n{stdout}"
        );
    }
    for (needle, times) in case.stdout_counts {
        let needle = filled(swapped(needle, stdout_swaps));
        assert_eq!(
            stdout.matches(&needle).count(),
            *times,
            "{name}: how often stdout holds {needle:?}:\n{stdout}"
        );
    }
    let tail: String = case
        .stdout_tail
        .iter()
        .map(|piece| filled(swapped(piece, stdout_swaps)))
        .collect();
    assert!(
        stdout.ends_with(&tail),
        "{name}: stdout does not end with {tail:?}:\n{stdout}"
    );
    if case.stdout_empty {
        assert!(stdout.is_empty(), "{name}: stdout is not empty:\n{stdout}");
    }
    for needle in case
        .stderr_substrings
        .iter()
        .map(|needle| filled(swapped(needle, stderr_swaps)))
    {
        assert!(
            stderr.contains(&needle),
            "{name}: stderr lacks {needle:?}:\n{stderr}"
        );
    }
    for absent in case
        .stderr_absent
        .iter()
        .map(|absent| filled(swapped(absent, stderr_swaps)))
    {
        assert!(
            !stderr.contains(&absent),
            "{name}: stderr holds {absent:?}:\n{stderr}"
        );
    }
    if let Some(expected) = case.stderr_equals {
        assert_eq!(
            stderr,
            filled(swapped(expected, stderr_swaps)),
            "{name}: stdout:\n{stdout}"
        );
    }
    if case.stderr_empty {
        assert!(stderr.is_empty(), "{name}: stderr is not empty:\n{stderr}");
    }
    for (file, bytes, modified) in &kept {
        assert_eq!(
            &fs::read(file).unwrap(),
            bytes,
            "{name}: the run changed {}",
            file.display()
        );
        assert_eq!(
            &fs::metadata(file).unwrap().modified().unwrap(),
            modified,
            "{name}: the run rewrote {}",
            file.display()
        );
    }
    for relative in case.absent_paths {
        assert!(
            !under(&home, relative).exists(),
            "{name}: the run created {relative}"
        );
    }
    match case.entries {
        Entries::Unchecked => {}
        Entries::Exactly(expected) => {
            assert_eq!(
                profile.entries(),
                expected,
                "{name}: the HOME holds other entries"
            )
        }
        Entries::Unchanged => {
            assert_eq!(
                profile.entries(),
                entries_before,
                "{name}: the run changed the HOME"
            )
        }
    }
    Outcome {
        case,
        flags,
        stdout,
        profile,
    }
}

/// Whether `code`, a test's text with its comments removed, checks the outcomes `runner`
/// returns, however rustfmt wraps the lines: it loops over them as `for ... in runner(`,
/// or binds them as `let outcomes = runner(`, takes one as
/// `let Some(outcome) = row(&outcomes, ..)` and, after that statement, asserts on the
/// outcome or on a `let` binding derived from it, matched as whole words.
fn checks_its_outcomes(code: &str, runner: &str) -> bool {
    let words = code.split_whitespace().collect::<Vec<_>>().join(" ");
    let statement_before = |at: usize| words[..at].rsplit([';', '{', '}']).next().unwrap().trim();
    let loops = words
        .match_indices(&format!(" in {runner}("))
        .any(|(at, _)| statement_before(at).starts_with("for "));
    let binds_a_row = words
        .match_indices(&format!(" = {runner}("))
        .any(|(at, _)| {
            let Some(binding) = statement_before(at).strip_prefix("let ") else {
                return false;
            };
            let binding = binding.trim_start_matches("mut ");
            let outcomes = binding.split(':').next().unwrap().trim();
            let call = format!(" = row(&{outcomes}, ");
            words[at..].match_indices(&call).any(|(offset, _)| {
                let row_at = at + offset;
                let Some(outcome) = statement_before(row_at)
                    .strip_prefix("let Some(")
                    .and_then(|bound| bound.strip_suffix(')'))
                else {
                    return false;
                };
                let rest = &words[row_at..];
                let after = &rest[rest.find(';').map_or(rest.len(), |end| end + 1)..];
                asserts_on(after, outcome)
            })
        });
    loops || binds_a_row
}

/// Whether a statement of `code` that starts with `assert` names `outcome`, or a name a
/// `let` statement before it bound from `outcome`, as a whole word.
fn asserts_on(code: &str, outcome: &str) -> bool {
    let mut derived = vec![outcome];
    for statement in code.split([';', '{', '}']).map(str::trim) {
        let names_one = derived.iter().any(|name| names_word(statement, name));
        if !names_one {
            continue;
        }
        if statement.starts_with("assert") {
            return true;
        }
        let bound = statement
            .strip_prefix("let ")
            .and_then(|binding| binding.split_once(" = "))
            .map(|(bound, _)| bound.trim_start_matches("mut "));
        if let Some(bound) =
            bound.filter(|bound| !bound.is_empty() && bound.chars().all(is_word_char))
        {
            derived.push(bound);
        }
    }
    false
}

/// Whether `text` holds `word` with no identifier character on either side.
fn names_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// Every mapped row has a shape this executor runs, is run by the test it names, in this
/// file, through `ps1_rows`, and can neither install nor register. The test of a row of
/// `RESIDUAL_CHECK_ROWS`, or of a row whose bash test checks its outcomes, checks the
/// outcomes `ps1_rows` returns. The scan reads both test files with their comments
/// removed.
#[test]
fn every_mapped_row_runs_here() {
    let source = without_comments(include_str!("mesh_relay_ps1_script.rs"));
    let bash_source = without_comments(include_str!("mesh_relay_script.rs"));
    for case in CASES.iter().filter(|case| runs_here(case)) {
        assert_row_shape_runs_here(case);
        assert_cannot_install_or_register(case);
        let (start, code) = fn_body(&source, case.test, case.name).unwrap_or_else(|| {
            panic!(
                "{}: no fn {} runs the row; add one or mark the row NotSupported with the reason",
                case.name, case.test
            )
        });
        assert!(
            is_test_at(&source, start),
            "{}: {} is not a #[test]",
            case.name,
            case.test
        );
        assert!(
            runs_its_rows(code, "ps1_rows", case.test),
            "{}: {} does not run its rows",
            case.name,
            case.test
        );
        let (_, bash_code) = fn_body(&bash_source, case.test, case.name).unwrap_or_else(|| {
            panic!(
                "{}: no fn {} in tests/mesh_relay_script.rs",
                case.name, case.test
            )
        });
        let has_residual_checks = RESIDUAL_CHECK_ROWS.contains(&case.name)
            || checks_its_outcomes(bash_code, "relay_rows");
        assert!(
            !has_residual_checks || checks_its_outcomes(code, "ps1_rows"),
            "{}: {} checks nothing of the row's outcome; port the residual checks of its bash test in a `for ... in ps1_rows(` loop, or bind `let outcomes = ps1_rows(` and assert on a row taken with `row(&outcomes, ..)`",
            case.name,
            case.test
        );
    }
}

/// The fn locator reads a test file with its comments removed, so a test inside a block
/// comment is not found.
#[test]
fn the_fn_locator_skips_a_test_in_a_block_comment() {
    let live = concat!("\n#[test]\nf", "n t() {\n    ps1_rows(\"t\");\n}\n");
    let code = without_comments(live);
    let (start, body) = fn_body(&code, "t", "live").expect("the live test is found");
    assert!(is_test_at(&code, start), "the live test is not a #[test]");
    assert!(
        runs_its_rows(body, "ps1_rows", "t"),
        "the live test does not run its rows"
    );

    let commented = format!("\n/*{live}*/\n");
    assert_eq!(
        fn_body(&without_comments(&commented), "t", "commented"),
        None,
        "a test inside a block comment was found"
    );
}

#[test]
#[should_panic(expected = "a literal or block comment that never closes")]
fn an_unclosed_string_panics_the_comment_scan() {
    without_comments("let s = \"open;\n");
}

#[test]
#[should_panic(expected = "a literal or block comment that never closes")]
fn an_unclosed_block_comment_panics_the_comment_scan() {
    without_comments("check(); /* open\n");
}

#[test]
#[should_panic(expected = "a literal or block comment that never closes")]
fn an_unclosed_nested_block_comment_panics_the_comment_scan() {
    without_comments("check(); /* /* */\n");
}

#[test]
#[should_panic(expected = "a literal or block comment that never closes")]
fn an_unclosed_raw_string_panics_the_comment_scan() {
    without_comments("let s = r#\"open\";\n");
}

#[test]
#[should_panic(expected = "a literal or block comment that never closes")]
fn an_unclosed_char_escape_panics_the_comment_scan() {
    without_comments("'\\");
}

/// The pwsh cache filter drops pwsh's own subtree and the ancestors it alone fills, and
/// keeps anything else under `AppData` with all its ancestors, and every ancestor when
/// there is no cache.
#[test]
fn the_pwsh_cache_filter_drops_only_the_cache() {
    let cache_file = format!("{PWSH_CACHE}/StartupProfileData-NonInteractive");
    let cache: Vec<&str> = PWSH_CACHE
        .match_indices('/')
        .map(|(at, _)| &PWSH_CACHE[..at])
        .chain([PWSH_CACHE, &cache_file])
        .collect();
    let owned = |entries: &[&str]| -> Vec<String> {
        let mut entries: Vec<String> = entries.iter().map(|entry| entry.to_string()).collect();
        entries.sort();
        entries
    };
    for (extra, kept) in [
        (&[][..], &[][..]),
        (
            &["AppData/Local/coyote", "AppData/Local/coyote/bin"][..],
            &[
                "AppData",
                "AppData/Local",
                "AppData/Local/coyote",
                "AppData/Local/coyote/bin",
            ][..],
        ),
        (
            &["AppData/Local/Microsoft/Other"][..],
            &[
                "AppData",
                "AppData/Local",
                "AppData/Local/Microsoft",
                "AppData/Local/Microsoft/Other",
            ][..],
        ),
    ] {
        assert_eq!(
            without_pwsh_cache(owned(&[&cache[..], extra].concat())),
            owned(kept),
            "the filter misjudges the cache beside {extra:?}"
        );
    }
    for entries in [&["AppData"][..], &["AppData", "AppData/Local"][..]] {
        assert_eq!(
            without_pwsh_cache(owned(entries)),
            owned(entries),
            "the filter drops {entries:?} with no cache there"
        );
    }
}

/// Only a verbatim path on a drive letter yields a drive path.
#[test]
fn the_verbatim_prefix_comes_off_a_drive_path_only() {
    for (canonical, drive_path) in [
        (
            r"\\?\C:\Users\runneradmin\AppData\Local\Temp",
            Some(r"C:\Users\runneradmin\AppData\Local\Temp"),
        ),
        (r"\\?\d:\a", Some(r"d:\a")),
        (r"\\?\UNC\srv\share\temp", None),
        (r"C:\Users\x", None),
        (r"\\?\", None),
        (r"\\?\1:\x", None),
    ] {
        assert_eq!(
            drive_path_of_verbatim(canonical),
            drive_path,
            "the drive path of {canonical:?}"
        );
    }
}

/// The temp root the profiles sit under is absolute, exists, is already in long form, and
/// on Windows names no 8.3 short component.
#[test]
fn the_temp_root_is_in_long_form() {
    let temp = long_form(env::temp_dir());
    assert!(temp.is_absolute(), "{} is not absolute", temp.display());
    assert!(temp.exists(), "{} does not exist", temp.display());
    assert_eq!(long_form(temp.clone()), temp, "long_form is not idempotent");
    if cfg!(windows) {
        assert!(
            !temp
                .components()
                .any(|part| part.as_os_str().to_string_lossy().contains('~')),
            "{} names an 8.3 short component",
            temp.display()
        );
    }
}

#[test]
fn the_body_scans_read_a_test_the_way_it_is_written() {
    for (body, runs, checks) in [
        ("    ps1_rows(\"t\");", true, false),
        ("    ps1_rows(\"other\");", false, false),
        (
            "    for outcome in ps1_rows(\"t\") {\n        check(outcome);\n    }",
            true,
            true,
        ),
        (
            "    for outcome in\n        ps1_rows(\"t\")\n    {\n    }",
            true,
            true,
        ),
        (
            "    let x = 1;\n    for (a, b) in ps1_rows(\"t\") {}",
            true,
            true,
        ),
        (
            "    let outcomes = ps1_rows(\"t\");\n    check(&outcomes);",
            true,
            false,
        ),
        (
            "    // checks every outcome in ps1_rows(\"t\")\n    ps1_rows(\"t\");",
            true,
            false,
        ),
        ("    // ps1_rows(\"t\");\n    check();", false, false),
        ("    /* ps1_rows(\"t\"); */\n    check();", false, false),
        ("    for outcome in relay_rows(\"t\") {}", false, false),
    ] {
        let code = without_comments(body);
        assert_eq!(
            runs_its_rows(&code, "ps1_rows", "t"),
            runs,
            "runs_its_rows misjudges {body:?}"
        );
        assert_eq!(
            checks_its_outcomes(&code, "ps1_rows"),
            checks,
            "checks_its_outcomes misjudges {body:?}"
        );
    }
    assert!(checks_its_outcomes(
        "    for outcome in relay_rows(\"t\") {}",
        "relay_rows"
    ));
    assert!(
        runs_its_rows("    for outcome in relay_rows(\"t\") {}", "relay_rows", "t"),
        "runs_its_rows misses a relay_rows run"
    );
    let take_a_row =
        "    let Some(outcome) = row(&outcomes, \"r\") else {\n        return;\n    };\n";
    for (body, checks) in [
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    assert!(outcome.stdout.is_empty());"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes =\n        relay_rows(\"t\");\n{take_a_row}    let out = &outcome.stdout;\n    assert_eq!(out, \"\");"
            ),
            true,
        ),
        (
            format!("    let outcomes = relay_rows(\"t\");\n{take_a_row}    check(outcome);"),
            false,
        ),
        (
            format!("    let outcomes = relay_rows(\"t\");\n{take_a_row}    assert!(true);"),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n    assert!(!outcomes.is_empty());\n{take_a_row}"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    assert!(!outcomes.is_empty());"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let out = &outcome.stdout;\n    assert!(true);\n    check(out);"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let home = &outcome.home;\n    let config = home.config();\n    assert_eq!(mode_of(&config), 0o600);"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    // the row's home\n    let home = &outcome.home;\n    assert!(home.exists());"
            ),
            true,
        ),
        (
            format!(
                "    let mut outcomes = relay_rows(\"t\");\n{take_a_row}    assert!(outcome.stdout.is_empty());"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes: Vec<Outcome> = relay_rows(\"t\");\n{take_a_row}    assert!(outcome.stdout.is_empty());"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let m = r#\"x\"//\"#; assert!(outcome.stdout.contains(m));"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let m = r##\"a 6\" screen\"##;\n    // assert!(outcome.stdout.contains(m));"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let quote = '\"';\n    // assert!(outcome.stdout.contains(quote));"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let tick = '\\''; let label: &'static str = \"//\";\n    assert!(outcome.stdout.contains(label));"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    /* assert!(outcome.stdout.is_empty()); */"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    /* check(outcome); /* nested */ assert!(outcome.stdout.is_empty()); */"
            ),
            false,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{take_a_row}    let out = &outcome/* the row's */.stdout;\n    assert!(out.is_empty());"
            ),
            true,
        ),
        (
            format!(
                "    let outcomes = relay_rows(\"t\");\n{}",
                take_a_row.replace("&outcomes", "&others")
            ),
            false,
        ),
    ] {
        assert_eq!(
            checks_its_outcomes(&without_comments(&body), "relay_rows"),
            checks,
            "checks_its_outcomes misjudges {body:?}"
        );
    }
}

#[test]
fn every_not_supported_row_gives_a_reason() {
    for case in CASES {
        if let Ps1Flags::NotSupported { reason } = case.flags_ps1 {
            assert!(
                !reason.trim().is_empty(),
                "{}: the row is NotSupported with an empty reason",
                case.name
            );
        }
    }
}

/// The help row's swaps are the ps1 spellings of the flags the bash help names, one for
/// each flag in any piece of the output the row expects.
#[test]
fn the_help_swaps_are_the_ps1_spellings_of_the_flags() {
    let case = CASES
        .iter()
        .find(|case| case.name == "usage-help")
        .expect("a usage-help row");
    let ps1 = case.ps1.expect("usage-help says how the ps1 help differs");
    for (bash, ps1) in ps1.stdout_swaps.iter().chain(ps1.stderr_swaps) {
        assert_eq!(
            ps1_spelling(bash),
            *ps1,
            "usage-help: the swap of {bash:?} is not its ps1 spelling"
        );
    }
    let stdout_pieces = case
        .stdout_substrings
        .iter()
        .chain(case.stdout_absent)
        .chain(case.stdout_tail)
        .copied()
        .chain(case.stdout_counts.iter().map(|(needle, _)| *needle));
    let stderr_pieces = case
        .stderr_substrings
        .iter()
        .chain(case.stderr_absent)
        .copied()
        .chain(case.stderr_equals);
    for (stream, pieces, swaps) in [
        (
            "stdout",
            stdout_pieces.collect::<Vec<_>>(),
            ps1.stdout_swaps,
        ),
        (
            "stderr",
            stderr_pieces.collect::<Vec<_>>(),
            ps1.stderr_swaps,
        ),
    ] {
        for flag in pieces.iter().filter(|piece| piece.starts_with("--")) {
            assert!(
                swaps.iter().any(|(bash, _)| bash == flag),
                "usage-help: {flag:?} has no {stream} swap"
            );
        }
    }
}

/// A mapped row passes the ps1 the flags the bash run gets, in the ps1 spelling; a row
/// whose ps1 run needs other flags is NotSupported, with the reason.
#[test]
fn every_mapped_row_spells_the_bash_flags_the_ps1_way() {
    for case in CASES {
        let Ps1Flags::Mapped(flags) = case.flags_ps1 else {
            continue;
        };
        let spelled: Vec<&str> = case
            .flags_sh
            .iter()
            .map(|flag| ps1_spelling(flag))
            .collect();
        assert_eq!(
            flags,
            spelled.as_slice(),
            "{}: flags_ps1 is not flags_sh in the ps1 spelling",
            case.name
        );
    }
}

/// A row that says how the ps1 run differs is run under pwsh.
#[test]
fn every_row_with_ps1_expectations_runs_here() {
    for case in CASES.iter().filter(|case| case.ps1.is_some()) {
        assert!(
            runs_here(case),
            "{}: the row says how the ps1 run differs, but never runs under pwsh",
            case.name
        );
    }
}

#[test]
#[should_panic(expected = "installs-rnsd: the run [\"-NoService\"] would install rnsd")]
fn a_row_that_would_install_rnsd_is_refused() {
    static INSTALLS: RelayCase = RelayCase {
        test: "a_row_that_would_install_rnsd_is_refused",
        name: "installs-rnsd",
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        ..BLANK
    };
    assert_cannot_install_or_register(&INSTALLS);
}

#[test]
#[should_panic(expected = "earlier-install: the earlier run [] would install rnsd")]
fn a_row_whose_earlier_run_would_install_rnsd_is_refused() {
    static EARLIER: RelayCase = RelayCase {
        test: "a_row_whose_earlier_run_would_install_rnsd_is_refused",
        name: "earlier-install",
        before: &[&[]],
        flags_ps1: Ps1Flags::Mapped(&["-DryRun"]),
        ..BLANK
    };
    assert_cannot_install_or_register(&EARLIER);
}

#[test]
#[should_panic(expected = "registers-task: the run [] would register a Scheduled Task")]
fn a_row_that_would_register_the_scheduled_task_is_refused() {
    static REGISTERS: RelayCase = RelayCase {
        test: "a_row_that_would_register_the_scheduled_task_is_refused",
        name: "registers-task",
        seed_rnsd: true,
        ..BLANK
    };
    assert_cannot_install_or_register(&REGISTERS);
}

#[test]
#[should_panic(
    expected = "bin-dir-flag: the run [\"-NoService\", \"-BinDir\", \"{home}/elsewhere\"] would install rnsd"
)]
fn a_row_that_moves_the_bin_dir_by_flag_is_refused() {
    static BIN_DIR_FLAG: RelayCase = RelayCase {
        test: "a_row_that_moves_the_bin_dir_by_flag_is_refused",
        name: "bin-dir-flag",
        seed_rnsd: true,
        flags_ps1: Ps1Flags::Mapped(&["-NoService", "-BinDir", "{home}/elsewhere"]),
        ..BLANK
    };
    assert_cannot_install_or_register(&BIN_DIR_FLAG);
}

#[test]
#[should_panic(expected = "bin-dir-env: the run [\"-NoService\"] would install rnsd")]
fn a_row_that_moves_the_bin_dir_by_environment_is_refused() {
    static BIN_DIR_ENV: RelayCase = RelayCase {
        test: "a_row_that_moves_the_bin_dir_by_environment_is_refused",
        name: "bin-dir-env",
        seed_rnsd: true,
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        env: &[("BIN_DIR", "{home}/elsewhere")],
        ..BLANK
    };
    assert_cannot_install_or_register(&BIN_DIR_ENV);
}

#[test]
#[should_panic(expected = "bin-dir-unset: the run [\"-NoService\"] would install rnsd")]
fn a_row_that_unsets_the_bin_dir_is_refused() {
    static BIN_DIR_UNSET: RelayCase = RelayCase {
        test: "a_row_that_unsets_the_bin_dir_is_refused",
        name: "bin-dir-unset",
        seed_rnsd: true,
        flags_ps1: Ps1Flags::Mapped(&["-NoService"]),
        env_remove: &["BIN_DIR"],
        ..BLANK
    };
    assert_cannot_install_or_register(&BIN_DIR_UNSET);
}

#[test]
#[should_panic(expected = "states-nothing: the row states nothing beyond its exit code")]
fn a_row_that_states_nothing_beyond_its_exit_code_is_refused() {
    static STATES_NOTHING: RelayCase = RelayCase {
        test: "a_row_that_states_nothing_beyond_its_exit_code_is_refused",
        name: "states-nothing",
        ..BLANK
    };
    assert_row_shape_runs_here(&STATES_NOTHING);
}

#[test]
#[should_panic(expected = "posix-tools: the row sets up POSIX tools")]
fn a_row_with_posix_tools_is_refused() {
    static POSIX_TOOLS: RelayCase = RelayCase {
        test: "a_row_with_posix_tools_is_refused",
        name: "posix-tools",
        tools: ToolPath::Shimmed { os: "Linux" },
        stdout_empty: true,
        ..BLANK
    };
    assert_row_shape_runs_here(&POSIX_TOOLS);
}

#[test]
#[should_panic(expected = "tools-token: \"{tools}/rnsd\" carries {tools}")]
fn a_row_carrying_the_tools_token_is_refused() {
    static TOOLS_TOKEN: RelayCase = RelayCase {
        test: "a_row_carrying_the_tools_token_is_refused",
        name: "tools-token",
        stdout_substrings: &["{tools}/rnsd"],
        ..BLANK
    };
    assert_row_shape_runs_here(&TOOLS_TOKEN);
}

#[test]
#[should_panic(expected = "uid-token: \"gui/{uid}\" carries {uid}")]
fn a_row_carrying_the_uid_token_is_refused() {
    static UID_TOKEN: RelayCase = RelayCase {
        test: "a_row_carrying_the_uid_token_is_refused",
        name: "uid-token",
        stdout_substrings: &["gui/{uid}"],
        ..BLANK
    };
    assert_row_shape_runs_here(&UID_TOKEN);
}

/// The parameters `scripts/mesh-relay.ps1` declares, as (name, takes a value), read from
/// its `param(` block. Every line of the block must be a `[type]$Name` declaration, so
/// one this reader does not understand fails here instead of being skipped.
fn declared_ps1_parameters() -> Vec<(String, bool)> {
    let text = fs::read_to_string(script()).unwrap();
    let mut params = Vec::new();
    for line in text
        .lines()
        .skip_while(|line| *line != "param(")
        .skip(1)
        .take_while(|line| *line != ")")
    {
        let declaration = line.trim().trim_end_matches(',');
        let declaration = declaration.split(" = ").next().unwrap();
        let (kind, name) = declaration
            .strip_prefix('[')
            .and_then(|rest| rest.split_once("]$"))
            .unwrap_or_else(|| panic!("the param() line {line:?} is no [type]$Name"));
        assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric()),
            "the param() line {line:?} declares no plain name"
        );
        params.push((name.to_string(), kind != "switch"));
    }
    assert!(
        !params.is_empty(),
        "no param( block in {}",
        script().display()
    );
    params
}

/// Fails unless every `-Name` in `flags` is a parameter in `params`, spelled as declared,
/// and one that takes a value is given one. `which` names the run in the message.
fn assert_declared(params: &[(String, bool)], name: &str, which: &str, flags: &[&str]) {
    let mut tokens = flags.iter();
    while let Some(token) = tokens.next() {
        let flag = token.strip_prefix('-').unwrap_or_else(|| {
            panic!(
                "{name}: {which}: {token:?} is no -Name and follows no parameter that takes a value"
            )
        });
        let (_, takes_value) = params
            .iter()
            .find(|(param, _)| param == flag)
            .unwrap_or_else(|| {
                panic!(
                    "{name}: {which}: -{flag} is not a parameter of scripts/mesh-relay.ps1, which declares {params:?}"
                )
            });
        if *takes_value {
            assert!(
                tokens.next().is_some(),
                "{name}: {which}: -{flag} is given no value"
            );
        }
    }
}

/// Every `-Name` a mapped row passes is a parameter the ps1 declares: the row's own
/// flags, its earlier runs in their ps1 spelling, and the `-AllowRoot` the executor adds
/// as Administrator. A text parse, so it runs without pwsh.
#[test]
fn every_mapped_flag_is_a_parameter_the_ps1_declares() {
    let params = declared_ps1_parameters();
    for case in CASES {
        let Ps1Flags::Mapped(flags) = case.flags_ps1 else {
            continue;
        };
        assert_declared(&params, case.name, "the run", flags);
        for before in case.before {
            let before: Vec<&str> = before.iter().map(|flag| ps1_spelling(flag)).collect();
            assert_declared(&params, case.name, "the earlier run", &before);
        }
        if case.allow_root_when_root {
            assert_declared(&params, case.name, "the added flag", &["-AllowRoot"]);
        }
    }
}

#[test]
fn the_dry_run_prints_the_whole_plan_and_creates_nothing() {
    ps1_rows("the_dry_run_prints_the_whole_plan_and_creates_nothing");
}

const GUARD_DIR_REFUSED: &str =
    "a_guard_dir_the_scheduled_task_cannot_carry_exits_2_before_writing_anything";

/// A dry run with `COYOTE_CONFIG_DIR` set to `dir`, which the refusal must name. The
/// join to `mesh\rnsd-guard` is left out of the needle: off Windows it takes a `/`.
const fn guard_dir_row(
    name: &'static str,
    dir: &'static [(&'static str, &'static str)],
    named: &'static [&'static str],
) -> RelayCase {
    RelayCase {
        test: GUARD_DIR_REFUSED,
        name,
        flags_ps1: Ps1Flags::Mapped(&["-DryRun"]),
        env: dir,
        exit: 2,
        stderr_substrings: named,
        stdout_absent: &["Dry run: nothing will be written"],
        entries: Entries::Unchanged,
        ..BLANK
    }
}

/// PYTHONPATH splits on `;`, and cmd.exe reads `"`, `%` and `&` in the Scheduled Task's
/// command line as syntax, so a coyote config dir holding one is refused with exit 2
/// before anything is written, on a dry run too.
#[test]
fn a_guard_dir_the_scheduled_task_cannot_carry_exits_2_before_writing_anything() {
    const REASON: &str = ", and the Scheduled Task cannot carry a path holding a semicolon, a double quote, a percent sign or an ampersand; set COYOTE_CONFIG_DIR to a directory without them";
    static ROWS: [RelayCase; 4] = [
        guard_dir_row(
            "guard-dir-semicolon",
            &[("COYOTE_CONFIG_DIR", "{home}/co;yote")],
            &[
                "[coyote-mesh] Error: the mesh service guard would live in {home}/co;yote",
                REASON,
            ],
        ),
        guard_dir_row(
            "guard-dir-quote",
            &[("COYOTE_CONFIG_DIR", "{home}/co\"yote")],
            &[
                "[coyote-mesh] Error: the mesh service guard would live in {home}/co\"yote",
                REASON,
            ],
        ),
        guard_dir_row(
            "guard-dir-percent",
            &[("COYOTE_CONFIG_DIR", "{home}/co%yote")],
            &[
                "[coyote-mesh] Error: the mesh service guard would live in {home}/co%yote",
                REASON,
            ],
        ),
        guard_dir_row(
            "guard-dir-ampersand",
            &[("COYOTE_CONFIG_DIR", "{home}/co&yote")],
            &[
                "[coyote-mesh] Error: the mesh service guard would live in {home}/co&yote",
                REASON,
            ],
        ),
    ];
    let Some(pwsh) = support::script::pwsh() else {
        eprintln!("skipping: no pwsh on PATH");
        return;
    };
    for row in &ROWS {
        run_case(&pwsh, row);
    }
}

/// The heartbeat comment reaches the config the ps1 writes, and its dry-run plan, byte
/// for byte as the rendered `scripts/reticulum.config.tmpl` carries it, right under
/// `enable_transport = True`; and neither output sets an announce-rate key.
#[test]
fn the_written_config_carries_the_heartbeat_comment_and_leaves_the_announce_rate_alone() {
    for outcome in ps1_rows(
        "the_written_config_carries_the_heartbeat_comment_and_leaves_the_announce_rate_alone",
    ) {
        let (text, what) = if outcome.flags.contains(&"-DryRun") {
            (outcome.stdout.clone(), "dry-run plan")
        } else {
            (
                fs::read_to_string(outcome.config()).unwrap(),
                "written config",
            )
        };
        let what = format!("{what} of row {}", outcome.case.name);
        assert_heartbeat_block_matches_the_template(&text, &what);
        assert_no_announce_rate_setting(&text, &what);
    }
}

/// The template the configs are held to, rendered as the entrypoint renders it: the
/// `#@if lan` block is the AutoInterface stanza with its comment and the blank line after
/// it, and lan=0 renders the lan=1 text without exactly that; the Team Relay stanza
/// appears, host and port filled in, only for a relay host; no marker or placeholder is
/// left in a render; and a CRLF checkout renders the same text.
#[test]
fn the_template_renders_the_lan_and_relay_blocks_as_the_entrypoint_does() {
    let template = reticulum_template();
    for (host, port) in [("", ""), ("relay.example", "4242")] {
        let lan = render_template(&template, true, host, port);
        let no_lan = render_template(&template, false, host, port);
        let lan_lines: Vec<&str> = lan.split_inclusive('\n').collect();
        let no_lan_lines: Vec<&str> = no_lan.split_inclusive('\n').collect();
        let at = lan_lines
            .iter()
            .zip(&no_lan_lines)
            .take_while(|(with, without)| with == without)
            .count();
        let removed = lan_lines.len().saturating_sub(no_lan_lines.len());
        let lan_only = "lan=0 must drop the AutoInterface stanza, its comment and the blank line after it, and nothing else first";
        let (Some(dropped), Some(after)) = (
            lan_lines.get(at..at + removed),
            lan_lines.get(at + removed..),
        ) else {
            panic!(
                "relay {host:?}: {lan_only}, but the lan=0 render parts from the lan=1 render at line {} of {}, {removed} lines short:\n{no_lan}",
                at + 1,
                lan_lines.len()
            );
        };
        let stanza: Vec<&str> = dropped.iter().map(|line| line.trim()).collect();
        assert!(
            matches!(
                stanza.as_slice(),
                [comment, "[[Coyote Local]]", "type = AutoInterface", "enabled = Yes", ""]
                    if comment.starts_with('#')
            ),
            "relay {host:?}: {lan_only}: {stanza:?}"
        );
        assert_same_lines(
            &no_lan_lines,
            &[&lan_lines[..at], after].concat(),
            &format!(
                "relay {host:?}: the lan=0 render against the lan=1 render minus the LAN stanza"
            ),
        );
        for (render, which) in [(&lan, "lan=1"), (&no_lan, "lan=0")] {
            assert!(
                !render.contains("@RELAY_") && !render.contains("#@"),
                "the {which} render for relay {host:?} keeps a placeholder or a marker line:\n{render}"
            );
            if host.is_empty() {
                assert!(
                    !render.contains("[[Team Relay]]"),
                    "the {which} render without a relay has a Team Relay stanza:\n{render}"
                );
            } else {
                for needle in [
                    "  [[Team Relay]]\n",
                    "    target_host = relay.example\n",
                    "    target_port = 4242\n",
                ] {
                    assert!(
                        render.contains(needle),
                        "the {which} render for relay.example:4242 lacks {needle:?}:\n{render}"
                    );
                }
            }
        }
    }
    assert_eq!(
        render_template(
            &template.replace("\r\n", "\n").replace('\n', "\r\n"),
            true,
            "relay.example",
            "4242"
        ),
        render_template(&template, true, "relay.example", "4242"),
        "a CRLF checkout of the template renders a different config"
    );
}

/// The config the ps1 writes is, byte for byte after the first line (which names the
/// script that wrote it), what `config_text` in `scripts/mesh-relay.sh` prints, with and
/// without a relay; the sh's `write_config` writes that output verbatim
/// (`config_text > "$TMP_FILE"`). Unix only because the sh side needs a bash; on Windows
/// the ps1 executor still holds the real script's config to the template.
#[cfg(unix)]
#[test]
fn the_ps1_writes_the_config_the_sh_writes_but_for_the_first_line() {
    let Some(bash) = rows_bash() else {
        return;
    };
    if support::script::pwsh().is_none() {
        eprintln!("skipping: no pwsh on PATH");
        return;
    }
    for (test, name, host, port) in [
        (HEARTBEAT, "heartbeat-comment", "", ""),
        (RELAY_LANDS, "relay", "relay.example", "4242"),
    ] {
        let outcomes = ps1_rows(test);
        assert!(
            !outcomes.is_empty(),
            "pwsh is on PATH, yet {test} ran no rows"
        );
        let outcome = outcomes
            .iter()
            .find(|outcome| outcome.case.name == name)
            .unwrap_or_else(|| panic!("{test} ran no row named {name}"));
        let ps1 = fs::read_to_string(outcome.config()).unwrap();
        let sh = sh_config_text(&bash, host, port);
        assert_eq!(
            ps1.contains("[[Team Relay]]"),
            !host.is_empty(),
            "{name}: the ps1 config has a Team Relay stanza only for a relay:\n{ps1}"
        );
        let (sh_first, sh_rest) = sh.split_once('\n').unwrap();
        let (ps1_first, ps1_rest) = ps1.split_once('\n').unwrap();
        assert_eq!(
            ps1_first,
            sh_first.replace("mesh-relay.sh", "mesh-relay.ps1"),
            "{name}: the first lines differ in more than the script's name"
        );
        assert_same_lines(
            &ps1_rest.split_inclusive('\n').collect::<Vec<_>>(),
            &sh_rest.split_inclusive('\n').collect::<Vec<_>>(),
            &format!("{name}: the ps1 config after line 1 against the sh config's"),
        );
    }
}

/// What `config_text` in `scripts/mesh-relay.sh` prints for the relay `host:port`, none
/// when `host` is empty: it and the two functions it calls, cut from the script by name
/// and run under `bash` on their own, with `set -u` so an unset variable fails the run.
#[cfg(unix)]
fn sh_config_text(bash: &Path, host: &str, port: &str) -> String {
    let script = fs::read_to_string(repo_root().join("scripts").join("mesh-relay.sh")).unwrap();
    let functions: String = ["interfaces_text", "settings_text", "config_text"]
        .iter()
        .map(|name| {
            let header = format!("\n{name}() {{\n");
            let start = script
                .find(&header)
                .unwrap_or_else(|| panic!("mesh-relay.sh has no {name}() at the start of a line"))
                + 1;
            let end = script[start..].find("\n}\n").unwrap_or_else(|| {
                panic!("{name}() in mesh-relay.sh has no closing brace at the start of a line")
            });
            &script[start..start + end + "\n}\n".len()]
        })
        .collect();
    let output = Command::new(bash)
        .arg("-c")
        .arg(format!("set -u\n{functions}config_text"))
        .env("RELAY_HOST", host)
        .env("RELAY_PORT", port)
        .output()
        .expect("spawn bash");
    assert!(
        output.status.success(),
        "config_text failed under {}: {}",
        bash.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener() {
    for outcome in ps1_rows(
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

#[test]
fn a_config_missing_one_of_the_listener_or_transport_names_only_that_gap() {
    ps1_rows("a_config_missing_one_of_the_listener_or_transport_names_only_that_gap");
}

#[test]
fn a_config_rnsd_reads_as_the_same_listener_and_transport_serves_coyote() {
    ps1_rows("a_config_rnsd_reads_as_the_same_listener_and_transport_serves_coyote");
}

#[test]
fn a_config_that_serves_coyote_proceeds_and_counts_the_public_nodes_it_dials() {
    ps1_rows("a_config_that_serves_coyote_proceeds_and_counts_the_public_nodes_it_dials");
}

#[test]
fn relay_on_a_foreign_config_writes_nothing_and_names_the_path_and_the_restart() {
    ps1_rows("relay_on_a_foreign_config_writes_nothing_and_names_the_path_and_the_restart");
}

#[test]
fn usage_errors_exit_1_on_stderr_and_touch_nothing_while_help_exits_0() {
    ps1_rows("usage_errors_exit_1_on_stderr_and_touch_nothing_while_help_exits_0");
}

#[test]
fn a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only() {
    for outcome in ps1_rows("a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only") {
        match outcome.case.name {
            "reuse" => {
                let home = outcome.profile.home();
                let seeded = outcome.profile.root.join("rnsd-as-seeded.cmd");
                write_echo_command(&seeded, &["rnsd 1.6.2"]);
                assert_eq!(
                    fs::read(home.join("bin").join("rnsd.cmd")).unwrap(),
                    fs::read(&seeded).unwrap(),
                    "the seeded rnsd was replaced"
                );

                // No 0600/0700 mode checks as in the bash test: the ps1 config is guarded
                // by Windows ACLs, not POSIX modes.
                let config = outcome.config();
                let text = fs::read_to_string(&config).unwrap();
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
                assert!(!text.contains("[[Team Relay]]"), "{text}");
                assert_matches_the_template(&text, "", "", "written config");
                assert_heartbeat_block_matches_the_template(&text, "written config");
                let siblings: Vec<String> = fs::read_dir(config.parent().unwrap())
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                assert_eq!(
                    siblings,
                    vec!["config".to_string()],
                    "the atomic write left a temp file behind"
                );
                for rc in [".bashrc", ".profile", ".zshrc", ".bash_profile"] {
                    assert!(
                        !home.join(rc).exists(),
                        "{rc} was created: rc files are never edited"
                    );
                }
            }
            "reuse-again" => {}
            other => panic!("{other}: no residual check is written for this row"),
        }
    }
}

#[test]
fn a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around() {
    for outcome in
        ps1_rows("a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around")
    {
        match outcome.case.name {
            "relay" => {
                let text = fs::read_to_string(outcome.config()).unwrap();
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
                assert_matches_the_template(&text, "relay.example", "4242", "relay config");
                assert_heartbeat_block_matches_the_template(&text, "relay config");
            }
            "relay-replaced" => {
                let text = fs::read_to_string(outcome.config()).unwrap();
                assert!(
                    text.contains("target_host = other.example")
                        && text.contains("target_port = 5000")
                        && !text.contains("relay.example"),
                    "{}\n{text}",
                    outcome.stdout
                );
                assert_matches_the_template(
                    &text,
                    "other.example",
                    "5000",
                    "replaced relay config",
                );
                assert_heartbeat_block_matches_the_template(&text, "replaced relay config");
            }
            "relay-existing" => {}
            other => panic!("{other}: no residual check is written for this row"),
        }
    }
}

#[test]
fn the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd() {
    ps1_rows("the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd");
}

#[test]
fn a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it() {
    ps1_rows("a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it");
}

/// The shared-instance keys Coyote's default `local` entry attaches through sit in the
/// `[reticulum]` section, where rnsd reads them, with Reticulum's default values.
#[test]
fn the_shared_instance_keys_land_in_the_reticulum_section() {
    for outcome in ps1_rows("the_shared_instance_keys_land_in_the_reticulum_section") {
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

/// A listener the planned config offers to other hosts must say it listens on loopback
/// only while `listen_ip` is a loopback address.
#[test]
fn a_listener_advertised_to_other_hosts_is_not_bound_to_loopback_only() {
    assert_the_listener_predicate_judges_its_table();

    for outcome in ps1_rows("a_listener_advertised_to_other_hosts_is_not_bound_to_loopback_only") {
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
                    "The TCP listener other hosts' rnsd dial when this host is their relay. It listens on loopback only:"
                ),
                "the [[Coyote Sessions]] comment does not say the listener is loopback-only while listen_ip = {listen_ip}:\n{out}"
            );
        }
    }
}
