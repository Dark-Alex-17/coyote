//! Runs rows of `CASES` against `scripts/mesh-relay.ps1` the way the bash executor in
//! `tests/mesh_relay_script.rs` runs them against `scripts/mesh-relay.sh`: a child `pwsh`
//! under a throwaway profile, judged by exit code, output and what lands on disk. A row
//! runs with its `flags_ps1` and is held to the row's expectations, with the row's `ps1`
//! swaps applied where the ps1 words a line differently. Stand-ins for `uv`, `pipx` and
//! `py` on PATH give the install ladder something to plan with, and a row that seeds
//! rnsd gets a stand-in `rnsd.cmd` in `BIN_DIR`. `assert_cannot_install_or_register`
//! keeps every run off `Install-Rnsd` and `Install-Service`, so nothing is installed and
//! no Scheduled Task is touched, even on a Windows runner that runs the real script.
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

use support::relay_cases::{CASES, Entries, Ps1Flags, RESIDUAL_CHECK_ROWS, RelayCase, ToolPath};
use support::script::{stand_in_file_name, write_echo_command};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn script() -> PathBuf {
    repo_root().join("scripts").join("mesh-relay.ps1")
}

/// Mapped rows this file does not run yet, each with the reason. Only a row of
/// `RESIDUAL_CHECK_ROWS` may be deferred, as its checks live in the body of its bash
/// test; a row whose ps1 output differs takes a `Ps1Expect` swap or a `NotSupported`
/// reason instead.
const DEFERRED: &[(&str, &str)] = &[
    (
        "heartbeat-comment",
        "the heartbeat-comment check of the written config lives in the bash test body",
    ),
    (
        "heartbeat-comment-dry",
        "the heartbeat-comment check of the dry-run plan lives in the bash test body",
    ),
    (
        "relay",
        "the check of the [[Team Relay]] stanza in the written config lives in the bash test body",
    ),
    (
        "relay-replaced",
        "the check that the second relay replaced the first lives in the bash test body",
    ),
    (
        "remote-listener",
        "the check of the planned listener's comment lives in the bash test body",
    ),
];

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
/// stand-ins and the driver sit beside it, so a check of what the HOME holds sees only
/// what the script wrote.
struct Profile {
    root: PathBuf,
}

impl Profile {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("coyote-mesh-relay-ps1-{label}-{unique}"));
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

    /// Everything under the HOME, relative, `/`-separated, sorted.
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
        out
    }

    /// Sets the variables every pwsh run under this profile gets. pwsh rewrites its
    /// caches, unlocked, as it exits, and the rows run in parallel, so each run keeps its
    /// own (see `tests/mesh_relay_task.rs`).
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

/// A row runs here when it has ps1 flags and is not deferred.
fn runs_here(case: &RelayCase) -> bool {
    matches!(case.flags_ps1, Ps1Flags::Mapped(_))
        && !DEFERRED.iter().any(|(name, _)| *name == case.name)
}

/// Runs the rows of `CASES` that name `test` and run here, each under a profile of its
/// own, and checks what each row states.
fn ps1_rows(test: &str) {
    let cases: Vec<&'static RelayCase> = CASES
        .iter()
        .filter(|case| case.test == test && runs_here(case))
        .collect();
    assert!(!cases.is_empty(), "no row of {test} runs against the ps1");
    let pwsh = pwsh_or_skip!();
    for case in cases {
        run_case(&pwsh, case);
    }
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
/// mapped flags, an outcome stated in the row, and none of the POSIX set-up or readiness
/// waits the bash executor provides.
fn assert_row_shape_runs_here(case: &RelayCase) -> &'static [&'static str] {
    let name = case.name;
    let Ps1Flags::Mapped(flags) = case.flags_ps1 else {
        panic!("{name}: the row has no ps1 flags");
    };
    assert!(
        case.states_an_outcome(),
        "{name}: the row states nothing beyond its exit code; its checks live in its bash test body, so defer it"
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
    flags
}

fn run_case(pwsh: &Path, case: &'static RelayCase) {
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
    let fill = |text: &str| fill(text, &tokens);
    if case.seed_rnsd {
        fs::create_dir_all(&bin_dir).unwrap();
        write_echo_command(&bin_dir.join("rnsd.cmd"), &["rnsd 1.5.2"]);
    }
    if let Some(text) = &case.seed_config {
        write_with_parents(&config, &text.render());
    }
    for (relative, text) in case.seed_files {
        write_with_parents(&under(&home, relative), &fill(text));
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
        cmd.args(flags.iter().map(|flag| fill(flag)));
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
            cmd.env(key, fill(value));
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
            .map(|needle| fill(needle))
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
        .map(|needle| fill(swapped(needle, stdout_swaps)))
    {
        assert!(
            stdout.contains(&needle),
            "{name}: stdout lacks {needle:?}:\n{stdout}"
        );
    }
    for absent in case
        .stdout_absent
        .iter()
        .map(|absent| fill(swapped(absent, stdout_swaps)))
    {
        assert!(
            !stdout.contains(&absent),
            "{name}: stdout holds {absent:?}:\n{stdout}"
        );
    }
    for (needle, times) in case.stdout_counts {
        let needle = fill(swapped(needle, stdout_swaps));
        assert_eq!(
            stdout.matches(&needle).count(),
            *times,
            "{name}: how often stdout holds {needle:?}:\n{stdout}"
        );
    }
    let tail: String = case
        .stdout_tail
        .iter()
        .map(|piece| fill(swapped(piece, stdout_swaps)))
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
        .map(|needle| fill(swapped(needle, stderr_swaps)))
    {
        assert!(
            stderr.contains(&needle),
            "{name}: stderr lacks {needle:?}:\n{stderr}"
        );
    }
    for absent in case
        .stderr_absent
        .iter()
        .map(|absent| fill(swapped(absent, stderr_swaps)))
    {
        assert!(
            !stderr.contains(&absent),
            "{name}: stderr holds {absent:?}:\n{stderr}"
        );
    }
    if let Some(expected) = case.stderr_equals {
        assert_eq!(
            stderr,
            fill(swapped(expected, stderr_swaps)),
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
}

/// Every mapped row is accounted for: a deferred one is a mapped row of `CASES` listed
/// once with a reason that states no outcome of its own, and every other one has a shape
/// this executor runs, is run by the test it names, in this file, through `ps1_rows`, and
/// can neither install nor register. `runs_here` keeps the two apart.
#[test]
fn every_mapped_row_runs_here_or_is_deferred_with_a_reason() {
    for (name, reason) in DEFERRED {
        let case = CASES
            .iter()
            .find(|case| case.name == *name)
            .unwrap_or_else(|| panic!("DEFERRED names {name}, which is no row in CASES"));
        assert!(
            matches!(case.flags_ps1, Ps1Flags::Mapped(_)),
            "{name} is deferred, but the row has no ps1 flags to run"
        );
        assert!(!reason.is_empty(), "{name} is deferred without a reason");
        assert!(
            RESIDUAL_CHECK_ROWS.contains(name) && !case.states_an_outcome(),
            "{name} is deferred, but is no row of RESIDUAL_CHECK_ROWS stating nothing of its own; give it a Ps1Expect swap or a NotSupported reason"
        );
        assert_eq!(
            DEFERRED.iter().filter(|(other, _)| other == name).count(),
            1,
            "DEFERRED lists {name} twice"
        );
    }
    let source = include_str!("mesh_relay_ps1_script.rs");
    for case in CASES.iter().filter(|case| runs_here(case)) {
        assert_row_shape_runs_here(case);
        assert_cannot_install_or_register(case);
        let header = format!("\nfn {}() {{\n", case.test);
        let start = source.find(&header).unwrap_or_else(|| {
            panic!(
                "{}: no fn {} runs the row; add one or defer the row",
                case.name, case.test
            )
        });
        let is_test = source[..start]
            .lines()
            .rev()
            .take_while(|line| line.starts_with("#["))
            .any(|line| line == "#[test]");
        assert!(is_test, "{}: {} is not a #[test]", case.name, case.test);
        let body = &source[start + header.len()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.contains(&format!("ps1_rows(\"{}\")", case.test)),
            "{}: {} does not run its rows",
            case.name,
            case.test
        );
    }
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

#[test]
fn an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener() {
    ps1_rows("an_existing_config_is_told_to_carry_the_shared_instance_keys_and_the_4242_listener");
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
    ps1_rows("a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only");
}

#[test]
fn a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around() {
    ps1_rows("a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around");
}

#[test]
fn the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd() {
    ps1_rows("the_bin_dir_flag_beats_the_environment_and_relative_dirs_resolve_against_the_cwd");
}

#[test]
fn a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it() {
    ps1_rows("a_config_under_dot_config_reticulum_is_the_one_rnsd_reads_and_the_service_pins_it");
}

#[test]
fn the_shared_instance_keys_land_in_the_reticulum_section() {
    ps1_rows("the_shared_instance_keys_land_in_the_reticulum_section");
}
