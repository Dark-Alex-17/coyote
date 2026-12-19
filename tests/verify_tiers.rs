//! Pins for the coder's `verify_tier` variable. The round tier runs the base
//! suite as a background job in a detached worktree of the base commit,
//! verifies each lap with the commands select_checks picked, and writes a
//! verification record keyed by the worktree tree; the finalize gate runs the
//! whole suite against the base record. The default full tier stays as it
//! was. On unix `bash`, `jq`, `git` and `python3` must be on PATH (asserted,
//! so a missing tool cannot hide the pins); elsewhere the pins skip without
//! them.
//!
//! The review side is pinned here too: review-gauntlet's and the adversary's
//! `verification_tier` (a final-tier review needs a green finalize record for
//! the reviewed tree and never re-runs the suite), and step-runner seating its
//! coder at the round tier with its own gates as the step's finalize gate.

use serde_json::{Value, json};

#[path = "common/graph_prompt.rs"]
mod graph_prompt;

use graph_prompt::effective_prompt;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BASELINE: &str = "coder/scripts/baseline_tests.sh";
const VERIFY_TESTS: &str = "coder/scripts/verify_tests.sh";
const SELECT_FAULT: &str = "coder/scripts/select_fault.sh";
const TOOLS: [&str; 3] = ["jq", "git", "python3"];
const CACHE: &str = r#"{"type":"unknown","build":"","test":"","check":"","lint":"","fmt":""}"#;

/// Every variable the coder scripts read, cleared so the host's own run
/// cannot leak into a pin.
const CLEARED: [&str; 23] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GRAPH_STATE",
    "BUILD_CMD",
    "TEST_CMD",
    "TEST_TIMEOUT",
    "FINALIZE_BUDGET_SECS",
    "BUILD_TIMEOUT",
    "COYOTE_GATE_OUTPUT_MAX_BYTES",
    "COYOTE_IMPACT_FACTS_SECS",
    "COYOTE_IMPACT_FACTS_MAX_CHARS",
    "LLM_AGENT_VAR_BUILD_LOCK",
    "LLM_AGENT_VAR_PROJECT_DIR",
    "LLM_AGENT_VAR_TEST_COMMAND",
    "LLM_AGENT_VAR_BUILD_TIMEOUT",
    "LLM_AGENT_VAR_TEST_TIMEOUT",
    "LLM_AGENT_VAR_BASELINE_FLOOR",
    "LLM_AGENT_VAR_VERIFY_TIER",
    "LLM_AGENT_VAR_BASE_ENV",
    "COYOTE_CACHE_DIR",
    "XDG_CACHE_HOME",
];

/// The user cache root every script spawned here keeps its records under:
/// one temp dir for this test process, so no pin touches the real cache.
fn test_cache_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = env::temp_dir().join(format!("coyote-tiers-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    })
}

/// The first bash on PATH outside System32, whose bash is the WSL launcher.
/// Keep in step with the System32 rule in .shared/base_suite.py, src/testing.rs
/// and tests/{agent_gate_scripts,review_lane_grounding,coder_gate_pins}.rs.
fn bash_program() -> Option<PathBuf> {
    which::which_all("bash").ok()?.find(|path| {
        !path
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|part| part.eq_ignore_ascii_case("system32"))
    })
}

fn tools_missing() -> bool {
    if cfg!(unix) {
        assert!(bash_program().is_some(), "bash must resolve on unix");
        for tool in TOOLS {
            assert!(which::which(tool).is_ok(), "{tool} must be on PATH on unix");
        }
    }
    let missing = bash_program().is_none() || TOOLS.iter().any(|t| which::which(t).is_err());
    if missing {
        eprintln!("skipping: bash/jq/git/python3 not available");
    }
    missing
}

fn asset(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents")
        .join(rel)
}

/// A temporary directory whose fixture project is `proj`. Dropping it kills
/// any base suite job the pin left running and removes its worktree.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let proj = self.0.join("proj");
        let store = if proj.join(".git").exists() {
            cache_store(&proj, "coyote-baselines")
        } else {
            None
        };
        let jobs = store.as_ref().map(|s| s.join("jobs"));
        for entry in jobs.into_iter().flat_map(fs::read_dir).flatten().flatten() {
            let Ok(text) = fs::read_to_string(entry.path().join("status.json")) else {
                continue;
            };
            let Ok(status) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            for key in ["pgid", "cmd_pgid"] {
                if let Some(pgid) = status[key].as_i64() {
                    kill_group(pgid);
                }
            }
            if let Some(worktree) = status["worktree"].as_str() {
                let _ = fs::remove_dir_all(worktree);
            }
        }
        let _ = fs::remove_dir_all(&self.0);
        if let Some(repo) = store.as_ref().and_then(|s| s.parent()) {
            let _ = fs::remove_dir_all(repo);
        }
    }
}

fn temp_dir(label: &str) -> TempDirGuard {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("coyote-tiers-{label}-{unique}"));
    fs::create_dir_all(&dir).unwrap();
    TempDirGuard(dir)
}

fn kill_group(pgid: i64) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .output();
}

#[cfg(unix)]
fn alive(pid: i64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Starts `command` as the leader of a new process group, so the whole group
/// can be killed the way a node is reaped.
#[cfg(unix)]
fn own_process_group(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    command.process_group(0)
}

/// Runs git in `dir` without the host's system or global config, so a
/// fixture commit has an author and never tries to sign.
fn git(dir: &Path, args: &[&str]) -> String {
    git_env(dir, args, &[])
}

fn git_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=verify-tiers",
            "-c",
            "user.email=verify-tiers@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .envs(envs.iter().copied())
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A committed project at `root/proj` with a seeded detection cache, so
/// detect_project never reaches the LLM detector. Its own path is committed
/// too, so no two fixtures share a commit and a base worktree path.
fn committed(root: &Path) -> PathBuf {
    let dir = root.join("proj");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("where.txt"), dir.to_string_lossy().as_bytes()).unwrap();
    fs::write(dir.join("src/widget.txt"), "widget\n").unwrap();
    fs::write(dir.join(".gitignore"), "state-*.json\n").unwrap();
    git(&dir, &["init", "-q"]);
    seed_project_cache(&dir, CACHE);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "fixture"]);
    dir
}

/// The detection cache file detect_project reads for `dir`, as
/// `.shared/cache_root.py project-cache` names it under test_cache_root
/// (its directory created).
/// Keep in step with the seeding helpers in tests/{agent_gate_scripts,coder_gate_pins}.rs.
fn project_cache_file(dir: &Path) -> PathBuf {
    let output = scrubbed(Path::new("python3"))
        .arg(asset(".shared/cache_root.py"))
        .arg("project-cache")
        .arg(dir)
        .output()
        .expect("spawn python3");
    assert!(
        output.status.success(),
        "cache_root.py project-cache {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
}

/// Seeds the detection cache of `dir` with `json`.
fn seed_project_cache(dir: &Path, json: &str) {
    fs::write(project_cache_file(dir), json).unwrap();
}

fn commit_file(dir: &Path, file: &str) -> String {
    fs::write(dir.join(file), file).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Commits `file` with a committer date long before any record a pin takes.
fn commit_file_dated_2001(dir: &Path, file: &str) -> String {
    fs::write(dir.join(file), file).unwrap();
    git(dir, &["add", "-A"]);
    git_env(
        dir,
        &["commit", "-q", "-m", file],
        &[("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")],
    );
    git(dir, &["rev-parse", "HEAD"])
}

fn scrubbed(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    // Keeps the scripts' python imports from writing __pycache__ into assets.
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    for name in CLEARED {
        cmd.env_remove(name);
    }
    cmd.env("COYOTE_CACHE_DIR", test_cache_root());
    cmd
}

fn parse(label: &str, output: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("{label} emitted invalid JSON ({e}): {stdout}\nstderr: {stderr}")
    })
}

fn run_script(rel: &str, dir: &Path, state: &Value, envs: &[(&str, &str)]) -> Value {
    let state_file = dir.join(format!("state-{}.json", rel.replace('/', "-")));
    fs::write(&state_file, state.to_string()).unwrap();
    let output = scrubbed(&bash_program().expect("bash resolved by tools_missing"))
        .arg(asset(rel))
        .current_dir(dir)
        .env("GRAPH_STATE_FILE", &state_file)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn bash");
    assert!(
        output.status.success(),
        "{rel} exited {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    parse(rel, &output)
}

/// Runs a `.shared` python script and returns its exit code and JSON.
fn shared_py(script: &str, args: &[&str]) -> (Option<i32>, Value) {
    let output = scrubbed(Path::new("python3"))
        .arg(asset(&format!(".shared/{script}")))
        .args(args)
        .output()
        .expect("spawn python3");
    (output.status.code(), parse(script, &output))
}

fn finalize(dir: &Path, envs: &[(&str, &str)]) -> Value {
    finalize_with(dir, &[], envs)
}

/// Runs the finalize gate on `dir` with `extra` after DIR (WRITER, FLOOR).
fn finalize_with(dir: &Path, extra: &[&str], envs: &[(&str, &str)]) -> Value {
    let output = scrubbed(&bash_program().expect("bash resolved by tools_missing"))
        .arg(asset(".shared/finalize_gate.sh"))
        .arg(dir)
        .args(extra)
        .current_dir(dir)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn bash");
    assert!(
        output.status.success(),
        "finalize_gate.sh exited {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let out = parse("finalize_gate.sh", &output);
    assert_status_has_a_row_behind_it(&out);
    out
}

/// A finalize status other than green must be explained by a row: a red
/// status by a row that neither passes nor hit an infra failure.
fn assert_status_has_a_row_behind_it(out: &Value) {
    const PASSING: [&str; 3] = ["green", "pre-existing", "not_run"];
    let verdicts: Vec<&str> = out["items"]
        .as_array()
        .unwrap_or_else(|| panic!("finalize result has no items: {out}"))
        .iter()
        .map(|item| str_field(item, "verdict"))
        .collect();
    let status = str_field(out, "status");
    if status != "green" {
        assert!(
            verdicts.iter().any(|v| !PASSING.contains(v)),
            "status {status} with only passing rows: {out}"
        );
    }
    if status == "red" {
        assert!(
            verdicts
                .iter()
                .any(|v| !PASSING.contains(v) && *v != "infra_failure"),
            "status red with no red row: {out}"
        );
    }
}

fn str_field<'a>(out: &'a Value, key: &str) -> &'a str {
    out.get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field '{key}' in {out}"))
}

fn graph() -> serde_yaml::Value {
    serde_yaml::from_str(&fs::read_to_string(asset("coder/graph.yaml")).unwrap()).unwrap()
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn project_state(dir: &Path) -> Value {
    json!({ "project_dir": path_str(dir) })
}

fn round(cmd: &str) -> Vec<(&str, &str)> {
    vec![("LLM_AGENT_VAR_VERIFY_TIER", "round"), ("TEST_CMD", cmd)]
}

/// Verify state for a lap that selected `targeted` and `impacted`, carrying
/// what baseline_tests returned.
fn lap_state(dir: &Path, baseline: &Value, targeted: &[&str], impacted: &[&str]) -> Value {
    let mut state = json!({
        "project_dir": path_str(dir),
        "targeted": targeted,
        "impacted": impacted,
        "reason": "pinned selection",
    });
    for key in [
        "baseline_status",
        "baseline_mode",
        "baseline_key",
        "baseline_base",
    ] {
        if let Some(value) = baseline.get(key) {
            state[key] = value.clone();
        }
    }
    state
}

/// The directory the scripts keep `kind` records in for the repository
/// holding `dir`, as .shared/cache_root.py names it (creating it), or None
/// when it cannot say.
fn cache_store(dir: &Path, kind: &str) -> Option<PathBuf> {
    let output = scrubbed(Path::new("python3"))
        .arg(asset(".shared/cache_root.py"))
        .args(["cache-root", path_str(dir), kind])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(PathBuf::from)
}

fn store(dir: &Path) -> PathBuf {
    cache_store(dir, "coyote-baselines").expect("cache_root.py names the baselines store")
}

fn verification_store(dir: &Path) -> PathBuf {
    cache_store(dir, "coyote-verification").expect("cache_root.py names the verification store")
}

#[cfg(unix)]
fn job_status(dir: &Path, key: &str) -> Value {
    let text = fs::read_to_string(store(dir).join("jobs").join(key).join("status.json"))
        .unwrap_or_else(|e| panic!("status.json of job {key}: {e}"));
    serde_json::from_str(&text).unwrap()
}

/// Waits for the base suite job `key` of `dir` to store its record and
/// returns the record.
fn await_base(dir: &Path, key: &str) -> Value {
    let until = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60;
    let (code, out) = shared_py(
        "base_suite.py",
        &[
            "await",
            "--root",
            path_str(dir),
            "--key",
            key,
            "--until",
            &until.to_string(),
        ],
    );
    assert_eq!(code, Some(0), "{out}");
    serde_json::from_str(&fs::read_to_string(str_field(&out, "record")).unwrap()).unwrap()
}

/// The base record of `cmd` that baseline_tests' reply `base` leads to. On
/// unix the background job takes it; elsewhere no job runs, so a lazy run at
/// the same base takes it now, the way verify_tests would on demand.
fn settle_base(dir: &Path, base: &Value, cmd: &str) -> Value {
    let mode = str_field(base, "baseline_mode");
    if cfg!(unix) {
        assert!(mode.starts_with("background"), "{base}");
        return await_base(dir, str_field(base, "baseline_key"));
    }
    assert!(mode.starts_with("lazy ("), "{base}");
    let (code, out) = shared_py(
        "base_suite.py",
        &[
            "run",
            "--root",
            path_str(dir),
            "--base",
            str_field(base, "baseline_base"),
            "--cmd",
            cmd,
        ],
    );
    assert_eq!(code, Some(0), "{out}");
    serde_json::from_str(&fs::read_to_string(str_field(&out, "record")).unwrap()).unwrap()
}

#[cfg(unix)]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
fn worktree_count(dir: &Path) -> usize {
    git(dir, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

fn round_lookup(dir: &Path) -> Value {
    shared_py(
        "verify_record.py",
        &["lookup", "--root", path_str(dir), "--tier", "round"],
    )
    .1
}

/// Runs `verify_record.py` with `args`, feeding it `stdin`.
fn record_cli(args: &[&str], stdin: &str) -> std::process::Output {
    let mut child = scrubbed(Path::new("python3"))
        .arg(asset(".shared/verify_record.py"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait for python3")
}

/// Writes the `tier` record of `results` for the tree of `dir` through the
/// CLI the gates use and returns its path. A finalize record is stamped as
/// the finalize gate's, the only writer whose finalize records count.
fn write_record(dir: &Path, tier: &str, results: &Value) -> String {
    let mut args = vec![
        "write",
        "--root",
        path_str(dir),
        "--tier",
        tier,
        "--writer",
        "verify-tiers",
    ];
    if tier == "finalize" {
        args.extend(["--source", FINALIZE_SOURCE]);
    }
    let output = record_cli(&args, &results.to_string());
    assert!(
        output.status.success(),
        "verify_record.py write exited {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The `lookup` reply for the `tier` record of `dir`, which must exit 0
/// whatever the store holds.
fn lookup_record(dir: &Path, tier: &str) -> Value {
    let output = record_cli(&["lookup", "--root", path_str(dir), "--tier", tier], "");
    assert_eq!(
        output.status.code(),
        Some(0),
        "lookup exited non-zero\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse("verify_record.py lookup", &output)
}

/// Evaluates `expr` with `verify_record` imported as `r`, the record path
/// as `path` and the tier as `tier`, and returns its JSON value.
fn record_py(expr: &str, path: &str, tier: &str) -> Value {
    let program = format!(
        "import json, sys\nsys.path.insert(0, sys.argv[1])\nimport verify_record as r\npath, tier = sys.argv[2], sys.argv[3]\nprint(json.dumps({expr}))"
    );
    let output = scrubbed(Path::new("python3"))
        .args(["-B", "-c", &program])
        .arg(asset(".shared"))
        .args([path, tier])
        .output()
        .expect("spawn python3");
    parse(expr, &output)
}

const IS_GREEN: &str = "r.is_green(json.load(open(path)), tier)";
const READ: &str = "r._read(path, tier)";
const FINALIZE_SOURCE: &str = "finalize_gate";

fn result_item(role: &str, verdict: &str) -> Value {
    json!({
        "role": role,
        "cmd": format!("run {role}"),
        "exit": 0,
        "duration_s": 0,
        "verdict": verdict,
        "note": "",
        "tail": "",
    })
}

/// The tree hash `verify_record.py tree` prints for `dir`.
fn worktree_tree(dir: &Path) -> String {
    let output = scrubbed(Path::new("python3"))
        .arg(asset(".shared/verify_record.py"))
        .args(["tree", "--root", path_str(dir)])
        .output()
        .expect("spawn python3");
    assert!(
        output.status.success(),
        "verify_record.py tree exited {:?}",
        output.status.code()
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn last_line(text: &str) -> &str {
    text.lines().last().unwrap_or("")
}

/// A green lap reads `Tests: passed` and `Tier: round: ...` in the final
/// report, and leaves a green round record for the tree it verified.
#[test]
fn round_green_lap_reports_passed_and_its_tier_and_records_the_tree() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("green-lap");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let state = lap_state(&dir, &base, &["true"], &["echo impacted"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert_eq!(str_field(&out, "_next"), "self_review", "{out}");
    let tier = str_field(&out, "tests_tier");
    assert!(
        tier.starts_with("round: targeted `true`; impacted `echo impacted`;"),
        "{tier}"
    );
    let report = str_field(&out, "baseline_report");
    let rendered = graph()["nodes"]["end_success"]["output"]
        .as_str()
        .unwrap()
        .replace("{{tests_verdict}}", str_field(&out, "tests_verdict"))
        .replace("{{baseline_report}}", report)
        .replace("{{tests_tier}}", tier);
    assert!(rendered.contains("\nTests: passed\n"), "{rendered}");
    assert!(
        rendered.contains(&format!("{report}\nTier: {tier}\nReview: ")),
        "{rendered}"
    );
    let lookup = round_lookup(&dir);
    assert_eq!(str_field(&lookup, "status"), "green", "{lookup}");
    assert!(Path::new(str_field(&lookup, "path")).is_file(), "{lookup}");
    settle_base(&dir, &base, "true");
}

/// A red targeted command that the green base does not share stops the lap:
/// the impacted commands are not run.
#[test]
fn round_red_targeted_command_leaves_the_impacted_commands_unrun() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("targeted-red");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, "true");
    let red = "printf 'test fresh ... FAILED\\n'; exit 101";
    let state = lap_state(&dir, &base, &[red], &["touch impacted.txt"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        "failed (exit 101)",
        "{out}"
    );
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
    assert!(
        str_field(&out, "tests_tier").contains("impacted `touch impacted.txt` (not run)"),
        "{out}"
    );
    assert!(
        str_field(&out, "tests_output").contains("was green, so these failures are new"),
        "{out}"
    );
    assert!(
        !dir.join("impacted.txt").exists(),
        "an impacted command ran"
    );
    assert_eq!(str_field(&round_lookup(&dir), "status"), "red");
}

/// A lap after a red one runs the red command again first, even when its
/// own selection is empty, and a green lap carries nothing forward.
#[test]
fn round_lap_reruns_last_red_command_when_selection_is_empty() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("red-carry");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, "true");
    let red = "echo run >> runs.txt; printf 'test fresh ... FAILED\\n'; exit 101";
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[red], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
    assert_eq!(out["red_carry"], json!([red]), "{out}");

    let mut state = lap_state(&dir, &base, &[], &[]);
    state["red_carry"] = out["red_carry"].clone();
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
    assert!(
        !str_field(&out, "tests_output").contains("GATE NOT RUN"),
        "{out}"
    );
    assert_eq!(lines(&dir.join("runs.txt")).len(), 2, "{out}");
    assert_eq!(out["red_carry"], json!([red]), "{out}");

    let mut state = lap_state(&dir, &base, &[], &["true"]);
    state["red_carry"] = json!(["true"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert!(
        str_field(&out, "tests_tier").starts_with("round: targeted `true`; impacted none;"),
        "{out}"
    );
    assert_eq!(out["red_carry"], json!([]), "{out}");
}

/// A lap killed at its deadline judged nothing, so it keeps the previous
/// lap's carry: the re-run after it, with an empty selection, still runs
/// the red command instead of passing as NOT RUN.
#[test]
fn round_timed_out_lap_keeps_the_previous_red_carry() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("red-carry-timeout");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, "true");
    let red = "echo run >> runs.txt; if [ -f slow ]; then sleep 30; fi; printf 'test fresh ... FAILED\\n'; exit 101";
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[red], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
    assert_eq!(out["red_carry"], json!([red]), "{out}");

    fs::write(dir.join("slow"), "").unwrap();
    let mut timed_envs = envs.clone();
    timed_envs.push(("LLM_AGENT_VAR_TEST_TIMEOUT", "1"));
    let mut state = lap_state(&dir, &base, &[], &[]);
    state["red_carry"] = out["red_carry"].clone();
    let out = run_script(VERIFY_TESTS, &dir, &state, &timed_envs);
    assert_eq!(str_field(&out, "_next"), "verify_build", "{out}");
    assert_eq!(out["red_carry"], json!([red]), "{out}");

    fs::remove_file(dir.join("slow")).unwrap();
    let runs = lines(&dir.join("runs.txt")).len();
    let mut state = lap_state(&dir, &base, &[], &[]);
    state["red_carry"] = out["red_carry"].clone();
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
    assert!(
        !str_field(&out, "tests_output").contains("GATE NOT RUN"),
        "{out}"
    );
    assert_eq!(lines(&dir.join("runs.txt")).len(), runs + 1, "{out}");
}

/// A command narrower than the full suite passes red only when it names
/// its failing tests and every one failed in the base suite.
#[test]
fn round_narrow_command_passes_only_on_identified_base_failures() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("narrow-run");
    let dir = committed(&root.0);
    let full = "printf 'test known_a ... FAILED\\ntest known_b ... FAILED\\n'; exit 101";
    let envs = round(full);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, full);

    let subset = "printf 'test known_a ... FAILED\\n'; exit 1";
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[subset], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        "red, matches the pre-run baseline (exit 1); accepted pre-existing failures: known_a",
        "{out}"
    );

    let outside = "printf 'test known_a ... FAILED\\ntest other ... FAILED\\n'; exit 101";
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[outside], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert!(
        str_field(&out, "tests_output").contains("New failures: other"),
        "{out}"
    );

    let unidentified = "printf 'boom\\n=== 1 failed in 0.10s ===\\n'; exit 101";
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[unidentified], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert!(
        str_field(&out, "tests_output").contains("No failing test could be identified"),
        "{out}"
    );
}

/// When impact_facts or select_checks dies, select_fault selects the full
/// test command and the lap says why.
#[test]
fn select_fault_runs_the_full_suite_and_says_why() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("select-fault");
    let dir = committed(&root.0);
    let full = "printf 'test known ... FAILED\\n'; exit 101";
    let envs = round(full);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);

    let mut state = project_state(&dir);
    state["selection_output"] = json!("select_checks failed: provider error\nsecond line");
    let picked = run_script(SELECT_FAULT, &dir, &state, &envs);
    assert_eq!(picked["targeted"], json!([full]), "{picked}");
    assert_eq!(picked["impacted"], json!([]), "{picked}");
    assert_eq!(str_field(&picked, "_next"), "verify_tests", "{picked}");
    let reason = str_field(&picked, "reason");
    assert!(
        reason.contains("(select_checks failed: provider error second line)"),
        "{reason}"
    );
    assert!(
        reason.contains("the full test command runs instead"),
        "{reason}"
    );

    state["last_script_error"] = json!("script 'impact_facts' failed: exit 1");
    let crashed = run_script(SELECT_FAULT, &dir, &state, &envs);
    assert!(
        str_field(&crashed, "reason").contains("(script 'impact_facts' failed: exit 1)"),
        "{crashed}"
    );
    assert_eq!(str_field(&crashed, "last_script_error"), "", "{crashed}");

    let mut lap = lap_state(&dir, &base, &[], &[]);
    for key in ["targeted", "impacted", "reason"] {
        lap[key] = picked[key].clone();
    }
    let out = run_script(VERIFY_TESTS, &dir, &lap, &envs);
    assert!(
        str_field(&out, "tests_output").starts_with(&format!("Ran: {full} (targeted)\n")),
        "{out}"
    );
    assert!(
        str_field(&out, "tests_tier").ends_with(&format!("selection: {reason}")),
        "{out}"
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
}

/// A selected command that fails before running any test (here a target
/// the package does not have) is a selection fault, not a red lap: the lap
/// stops, nothing is carried red, and select_fault quotes the finding and
/// runs the full test command. The same output from the full command
/// itself is judged against the base suite as usual.
#[test]
fn round_selected_command_that_runs_no_test_is_a_selection_fault() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("select-no-target");
    let dir = committed(&root.0);
    let full = "printf 'test known ... ok\\n'";
    let envs = round(full);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, full);

    let missing = "echo 'error: no test target named `missing` in this package' >&2; exit 1";
    let state = lap_state(&dir, &base, &[missing], &["touch impacted.txt"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(str_field(&out, "_next"), "select_fault", "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        format!("SELECTION FAULT: `{missing}` exited 1 without running any test"),
        "{out}"
    );
    assert_eq!(out["red_carry"], json!([]), "{out}");
    assert!(out.get("fix_attempts").is_none(), "{out}");
    assert!(
        !dir.join("impacted.txt").exists(),
        "an impacted command ran"
    );
    let error = str_field(&out, "last_script_error");
    assert!(error.starts_with("script 'verify_tests' "), "{out}");

    let mut lap = state.clone();
    lap["last_script_error"] = json!(error);
    let picked = run_script(SELECT_FAULT, &dir, &lap, &envs);
    assert_eq!(picked["targeted"], json!([full]), "{picked}");
    assert!(
        str_field(&picked, "reason").contains(&format!("({error})")),
        "{picked}"
    );
    assert_eq!(str_field(&picked, "last_script_error"), "", "{picked}");
    for key in ["targeted", "impacted", "reason"] {
        lap[key] = picked[key].clone();
    }
    let out = run_script(VERIFY_TESTS, &dir, &lap, &envs);
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");

    let envs = round(missing);
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[missing], &[]),
        &envs,
    );
    assert_ne!(str_field(&out, "_next"), "select_fault", "{out}");
    assert!(
        !str_field(&out, "tests_verdict").starts_with("SELECTION FAULT"),
        "{out}"
    );
}

/// A selected command that fails with output no parser reads (here a
/// coverage threshold) goes to select_fault, and when the full test command
/// then passes, the verdict and both reports still name the command and its
/// exit code. The next lap that judges its commands clears the finding.
#[test]
fn round_selection_fault_stays_named_after_the_full_command_passes() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("select-fault-named");
    let dir = committed(&root.0);
    let full = "printf 'test known ... ok\\n'";
    let envs = round(full);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, full);

    let unread = "echo 'coverage 42% is below the 80% threshold'; exit 2";
    let mut lap = lap_state(&dir, &base, &[unread], &[]);
    let out = run_script(VERIFY_TESTS, &dir, &lap, &envs);
    assert_eq!(str_field(&out, "_next"), "select_fault", "{out}");
    for key in ["last_script_error", "selection_fault"] {
        lap[key] = out[key].clone();
    }
    let picked = run_script(SELECT_FAULT, &dir, &lap, &envs);
    for key in ["targeted", "impacted", "reason", "last_script_error"] {
        lap[key] = picked[key].clone();
    }
    let out = run_script(VERIFY_TESTS, &dir, &lap, &envs);
    let fault = format!("selected `{unread}` exited 2 without a readable test result");
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        format!("passed (full test command); {fault}"),
        "{out}"
    );
    let line = format!("Selection fault: {fault}.");
    assert!(
        str_field(&out, "baseline_report").starts_with(&format!("\n{line}\n")),
        "{out}"
    );
    assert!(
        str_field(&out, "tests_output").starts_with(&format!("{line}\n\n")),
        "{out}"
    );
    let rendered = graph()["nodes"]["end_success"]["output"]
        .as_str()
        .unwrap()
        .replace("{{tests_verdict}}", str_field(&out, "tests_verdict"))
        .replace("{{baseline_report}}", str_field(&out, "baseline_report"));
    assert!(
        rendered.contains(&format!(
            "Tests: passed (full test command); {fault}\n{line}\n"
        )),
        "{rendered}"
    );
    assert_eq!(str_field(&out, "selection_fault"), "", "{out}");
}

/// An empty selection runs nothing and reports NOT RUN, never passed.
#[test]
fn round_empty_selection_is_not_run() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("empty-selection");
    let dir = committed(&root.0);
    let envs = round("touch ran.txt");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let mut state = lap_state(&dir, &base, &[], &[]);
    state["reason"] = json!("only docs changed");
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(
        str_field(&out, "tests_verdict"),
        "NOT RUN: no targeted or impacted tests selected: only docs changed",
        "{out}"
    );
    assert!(
        str_field(&out, "tests_output").contains("GATE NOT RUN"),
        "{out}"
    );
    assert_eq!(str_field(&out, "_next"), "self_review", "{out}");
    assert!(
        last_line(str_field(&out, "baseline_report")).starts_with("Baseline mode: "),
        "{out}"
    );
    assert!(!dir.join("ran.txt").exists(), "a test ran in the live tree");
    settle_base(&dir, &base, "touch ran.txt");
}

/// verify_tier defaults to full; any other value than round runs the full
/// tier and resolve_paths says so on the Tier line. The round route and
/// its LLM node are declared as the tier needs them.
#[test]
fn verify_tier_defaults_to_full_and_declares_the_round_route() {
    let graph = graph();
    let tier = graph["variables"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|v| v["name"].as_str() == Some("verify_tier"))
        .expect("verify_tier variable");
    assert_eq!(tier["default"].as_str(), Some("full"));
    let initial = &graph["initial_state"];
    assert_eq!(initial["tests_tier"].as_str(), Some("full"));
    for key in ["baseline_mode", "baseline_key", "baseline_base"] {
        assert_eq!(initial[key].as_str(), Some(""), "initial_state.{key}");
    }
    let output = graph["nodes"]["end_success"]["output"].as_str().unwrap();
    assert!(
        output.contains(
            "\nTests: {{tests_verdict}}{{baseline_report}}\nTier: {{tests_tier}}\nReview: "
        ),
        "{output}"
    );
    let nodes = &graph["nodes"];
    assert_eq!(
        nodes["impact_facts"]["next"].as_str(),
        Some("select_checks")
    );
    assert_eq!(
        nodes["impact_facts"]["fallback"].as_str(),
        Some("select_fault")
    );
    let select = &nodes["select_checks"];
    assert_eq!(select["type"].as_str(), Some("llm"));
    assert_eq!(select["max_iterations"].as_u64(), Some(30));
    assert_eq!(select["timeout"].as_u64(), Some(600));
    assert_eq!(select["fallback"].as_str(), Some("select_fault"));
    assert_eq!(select["next"].as_str(), Some("verify_tests"));
    let tools: Vec<&str> = select["tools"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        ["fs_cat", "fs_ls", "fs_grep", "fs_glob", "ast_grep"],
        "select_checks only reads the repository"
    );
    let required: Vec<&str> = select["output_schema"]["required"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert_eq!(required, ["targeted", "impacted", "reason"]);

    if tools_missing() {
        return;
    }
    let root = temp_dir("default-tier");
    let dir = committed(&root.0);
    for value in [None, Some("full"), Some("round")] {
        let envs: Vec<(&str, &str)> = value
            .map(|v| vec![("LLM_AGENT_VAR_VERIFY_TIER", v)])
            .unwrap_or_default();
        let out = run_script("coder/scripts/resolve_paths.sh", &dir, &Value::Null, &envs);
        assert!(out.get("tests_tier").is_none(), "{value:?}: {out}");
    }
    let out = run_script(
        "coder/scripts/resolve_paths.sh",
        &dir,
        &Value::Null,
        &[("LLM_AGENT_VAR_VERIFY_TIER", "rounds")],
    );
    assert_eq!(
        str_field(&out, "tests_tier"),
        "full (verify_tier \"rounds\" is neither round nor full, so the full tier ran)",
        "{out}"
    );
    let forged = format!("rounds\r\nTier: forged\n{}", "y".repeat(200));
    let out = run_script(
        "coder/scripts/resolve_paths.sh",
        &dir,
        &Value::Null,
        &[("LLM_AGENT_VAR_VERIFY_TIER", forged.as_str())],
    );
    let echoed: String = format!("rounds Tier: forged {}", "y".repeat(200))
        .chars()
        .take(120)
        .collect();
    assert_eq!(
        str_field(&out, "tests_tier"),
        format!("full (verify_tier \"{echoed}\" is neither round nor full, so the full tier ran)"),
        "{out}"
    );

    let build = |tier: &str| {
        run_script(
            "coder/scripts/verify_build.sh",
            &dir,
            &project_state(&dir),
            &[("BUILD_CMD", "true"), ("LLM_AGENT_VAR_VERIFY_TIER", tier)],
        )
    };
    assert_eq!(str_field(&build(""), "_next"), "verify_tests");
    assert_eq!(str_field(&build("rounds"), "_next"), "verify_tests");
    assert_eq!(str_field(&build("round"), "_next"), "impact_facts");

    let plain = run_script(
        VERIFY_TESTS,
        &dir,
        &project_state(&dir),
        &[("TEST_CMD", "true")],
    );
    let unknown = run_script(
        VERIFY_TESTS,
        &dir,
        &project_state(&dir),
        &[
            ("TEST_CMD", "true"),
            ("LLM_AGENT_VAR_VERIFY_TIER", "rounds"),
        ],
    );
    assert_eq!(plain, unknown);
    assert!(plain.get("tests_tier").is_none(), "{plain}");
}

/// The round baseline returns before the base suite finishes, with the job
/// recorded in status.json, and the suite never runs in the live tree.
#[cfg(unix)] // asserts the background job, which runs only where it gets its own process group
#[test]
fn round_baseline_returns_at_once_and_leaves_the_live_tree_alone() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("returns-at-once");
    let dir = committed(&root.0);
    // The base command holds until the pin releases it, so baseline_tests
    // returning at all shows it did not wait for the suite.
    let release = root.0.join("release");
    let cmd = format!(
        "echo ran > ran.txt; while [ ! -e '{}' ]; do sleep 0.2; done",
        release.display()
    );
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let status_before = git(&dir, &["status", "--porcelain"]);
    let tree_before = worktree_tree(&dir);
    let state_file = dir.join("state-returns-at-once.json");
    fs::write(&state_file, project_state(&dir).to_string()).unwrap();
    let mut child = scrubbed(&bash_program().expect("bash resolved by tools_missing"))
        .arg(asset(BASELINE))
        .current_dir(&dir)
        .env("GRAPH_STATE_FILE", &state_file)
        .envs(round(&cmd))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bash");
    wait_for("baseline_tests to return while the base suite runs", || {
        child.try_wait().unwrap().is_some()
    });
    let output = child.wait_with_output().expect("wait for bash");
    assert!(output.status.success(), "{output:?}");
    let out = parse(BASELINE, &output);
    assert_eq!(
        str_field(&out, "baseline_mode"),
        "background (pending)",
        "{out}"
    );
    assert_eq!(str_field(&out, "baseline_status"), "pending", "{out}");
    assert_eq!(str_field(&out, "baseline_base"), head, "{out}");
    let key = str_field(&out, "baseline_key");
    assert_eq!(key.len(), 16, "{out}");
    let status = job_status(&dir, key);
    assert_eq!(str_field(&status, "base"), head, "{status}");

    fs::write(&release, "").unwrap();
    let record = await_base(&dir, key);
    assert_eq!(str_field(&record, "status"), "green", "{record}");
    assert!(
        !dir.join("ran.txt").exists(),
        "the suite ran in the live tree"
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), status_before);
    let tree_after = worktree_tree(&dir);
    assert_eq!(tree_before, tree_after);
}

/// An edit already in the tree does not reach the base suite: it runs in a
/// detached worktree of HEAD, which the record names.
#[cfg(unix)] // asserts the background job, which runs only where it gets its own process group
#[test]
fn round_baseline_on_a_dirty_tree_records_the_green_base() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("dirty-tree");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let envs = round("if [ -e broken.txt ]; then printf 'test edited ... FAILED\\n'; exit 101; fi");
    fs::write(dir.join("broken.txt"), "edit").unwrap();
    let out = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(
        str_field(&out, "baseline_mode"),
        "background (pending)",
        "{out}"
    );
    let record = await_base(&dir, str_field(&out, "baseline_key"));
    assert_eq!(str_field(&record, "status"), "green", "{record}");
    assert_eq!(
        str_field(&record, "ran_in"),
        format!("detached worktree at {}", &head[..7]),
        "{record}"
    );
}

/// A second start while the job runs attaches to it; once it is done the
/// record is reused.
#[cfg(unix)] // asserts attaching to the background job, which runs only where it gets its own process group
#[test]
fn round_baseline_attaches_to_a_running_job_then_reuses_its_record() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("attach");
    let dir = committed(&root.0);
    let envs = round("sleep 30");
    let first = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let key = str_field(&first, "baseline_key").to_string();
    let pid = job_status(&dir, &key)["pid"].clone();
    let second = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(str_field(&second, "baseline_key"), key, "{second}");
    assert_eq!(
        str_field(&second, "baseline_mode"),
        "background (pending)",
        "{second}"
    );
    assert_eq!(fs::read_dir(store(&dir).join("jobs")).unwrap().count(), 1);
    assert_eq!(job_status(&dir, &key)["pid"], pid);
    await_base(&dir, &key);
    let third = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(str_field(&third, "baseline_mode"), "reused", "{third}");
    assert_eq!(str_field(&third, "baseline_status"), "green", "{third}");
}

/// A red command while the base suite still runs waits for it, and a
/// failure the base shares is pre-existing.
#[cfg(unix)] // asserts waiting on the background job, which runs only where it gets its own process group
#[test]
fn round_red_run_while_pending_waits_and_classifies_pre_existing() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("pending-wait");
    let dir = committed(&root.0);
    let full =
        "if [ ! -e live.txt ]; then sleep 15; fi; printf 'test known ... FAILED\\n'; exit 101";
    let envs = round(full);
    fs::write(dir.join("live.txt"), "live").unwrap();
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[full], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        "red, matches the pre-run baseline (exit 101); accepted pre-existing failures: known",
        "{out}"
    );
    assert_eq!(
        str_field(&out, "baseline_report"),
        "\nPre-existing failures: known\nBaseline mode: background",
        "{out}"
    );
}

/// A job killed before it stored a record is never restarted: only the red
/// command is re-run at the base, and the report says the job was killed.
#[cfg(unix)]
#[test]
fn round_killed_job_reruns_only_the_red_command_at_the_base() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("killed-job");
    let dir = committed(&root.0);
    let full_runs = root.0.join("full-runs.txt");
    let narrow_runs = root.0.join("narrow-runs.txt");
    let full = format!("echo f >> '{}'; sleep 30", full_runs.display());
    let narrow = format!(
        "echo n >> '{}'; printf 'test known ... FAILED\\n'; exit 101",
        narrow_runs.display()
    );
    let envs = round(&full);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let key = str_field(&base, "baseline_key").to_string();
    wait_for("the base command to start", || {
        job_status(&dir, &key)["cmd_pgid"].is_i64()
    });
    let status = job_status(&dir, &key);
    let pid = status["pid"].as_i64().unwrap();
    kill_group(status["pgid"].as_i64().unwrap());
    wait_for("the job to die", || !alive(pid));

    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[&narrow], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    assert!(
        last_line(str_field(&out, "baseline_report"))
            .starts_with("Baseline mode: lazy (background job killed"),
        "{out}"
    );
    assert_eq!(lines(&full_runs).len(), 1, "the full suite ran again");
    assert_eq!(lines(&narrow_runs).len(), 2, "live run plus one base run");
    assert_eq!(str_field(&job_status(&dir, &key), "state"), "killed");
}

/// A base suite still running at the lap's deadline leaves a red command
/// unclassified, which is red, never passed.
#[cfg(unix)] // asserts the deadline of the background job, which runs only where it gets its own process group
#[test]
fn round_deadline_while_pending_leaves_red_unclassified() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("deadline");
    let dir = committed(&root.0);
    let full =
        "if [ ! -e live.txt ]; then sleep 30; fi; printf 'test known ... FAILED\\n'; exit 101";
    let mut envs = round(full);
    envs.push(("LLM_AGENT_VAR_TEST_TIMEOUT", "33"));
    fs::write(dir.join("live.txt"), "live").unwrap();
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[full], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        "failed (exit 101)",
        "{out}"
    );
    assert!(
        str_field(&out, "tests_output").contains("Baseline still running; failures not classified"),
        "{out}"
    );
    assert_eq!(
        last_line(str_field(&out, "baseline_report")),
        "Baseline mode: background (pending)",
        "{out}"
    );
}

/// The job keeps running after the node that started it has exited, and a
/// kill of that node's whole process group does not reach it.
#[cfg(unix)]
#[test]
fn round_base_job_outlives_the_node_that_started_it() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("outlives-node");
    let dir = committed(&root.0);
    let state_file = dir.join("state-outlives.json");
    fs::write(&state_file, project_state(&dir).to_string()).unwrap();
    let mut node = scrubbed(&bash_program().expect("bash resolved by tools_missing"));
    node.arg(asset(BASELINE))
        .current_dir(&dir)
        .env("GRAPH_STATE_FILE", &state_file)
        .envs(round("sleep 3"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let node = own_process_group(&mut node).spawn().expect("spawn bash");
    let node_group = i64::from(node.id());
    let output = node.wait_with_output().expect("wait for bash");
    assert!(
        output.status.success(),
        "{BASELINE} exited {:?}",
        output.status.code()
    );
    kill_group(node_group);
    let out = parse(BASELINE, &output);
    let key = str_field(&out, "baseline_key");
    let pid = job_status(&dir, key)["pid"].as_i64().unwrap();
    assert!(
        alive(pid),
        "the job died with the process group of baseline_tests"
    );
    await_base(&dir, key);
    wait_for("the job to mark itself done", || {
        job_status(&dir, key)["state"] == "done"
    });
}

/// A finished job leaves no base worktree behind, and a sweep after a dead
/// job removes the one it left.
#[cfg(unix)]
#[test]
fn round_base_worktrees_are_removed_and_swept_after_a_dead_job() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("sweep");
    let dir = committed(&root.0);
    let out = run_script(BASELINE, &dir, &project_state(&dir), &round("true"));
    let key = str_field(&out, "baseline_key").to_string();
    await_base(&dir, &key);
    wait_for("the job to mark itself done", || {
        job_status(&dir, &key)["state"] == "done"
    });
    let worktree = str_field(&job_status(&dir, &key), "worktree").to_string();
    assert!(worktree.contains("coyote-base-"), "{worktree}");
    let worktrees = fs::canonicalize(store(&dir)).unwrap().join("worktrees");
    assert!(Path::new(&worktree).starts_with(&worktrees), "{worktree}");
    assert!(
        Path::new(&worktree).starts_with(fs::canonicalize(test_cache_root()).unwrap()),
        "{worktree} is not under the cache root"
    );
    assert!(!Path::new(&worktree).exists(), "{worktree} left behind");
    assert_eq!(worktree_count(&dir), 1);

    commit_file(&dir, "next.txt");
    let out = run_script(BASELINE, &dir, &project_state(&dir), &round("sleep 30"));
    let key = str_field(&out, "baseline_key").to_string();
    wait_for("the base command to start", || {
        job_status(&dir, &key)["cmd_pgid"].is_i64()
    });
    let status = job_status(&dir, &key);
    let pid = status["pid"].as_i64().unwrap();
    kill_group(status["pgid"].as_i64().unwrap());
    kill_group(status["cmd_pgid"].as_i64().unwrap());
    wait_for("the job to die", || !alive(pid));
    let worktree = str_field(&status, "worktree").to_string();
    assert!(Path::new(&worktree).exists(), "{worktree}");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&worktree).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{worktree}");
    }

    let (code, swept) = shared_py("base_suite.py", &["sweep", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{swept}");
    assert_eq!(swept["swept"], json!([key]), "{swept}");
    assert_eq!(str_field(&job_status(&dir, &key), "state"), "killed");
    assert!(!Path::new(&worktree).exists(), "{worktree} not swept");
    assert_eq!(worktree_count(&dir), 1);
}

/// The absolute common git dir of the repository holding `dir`.
fn common_git_dir(dir: &Path) -> PathBuf {
    dunce::canonicalize(git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ))
    .unwrap()
}

/// The entries of the common git dir of `dir` named `coyote-*`.
fn coyote_dirs_in_git(dir: &Path) -> Vec<String> {
    fs::read_dir(common_git_dir(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("coyote-"))
        .collect()
}

/// The names of the files in `dir`, sorted; none when it does not exist.
fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap())
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The repo id cache_root.py should give the repository of `dir`, computed
/// here on its own: the first 16 hex digits of the sha256 of the real path
/// of its common git dir, then `-` and the repository's directory name.
fn expected_repo_id(dir: &Path, name: &str) -> String {
    let common = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let output = Command::new("python3")
        .args([
            "-c",
            "import hashlib, os, sys; print(hashlib.sha256(os.path.realpath(sys.argv[1]).encode()).hexdigest()[:16])",
            common.as_str(),
        ])
        .output()
        .expect("spawn python3");
    format!("{}-{name}", String::from_utf8_lossy(&output.stdout).trim())
}

/// The baseline and the finalize record land in the cache root under the
/// repository's id, in 0700 directories, and nothing appears in git.
#[test]
fn records_land_under_the_cache_root_and_never_in_git() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("cache-writes");
    let dir = committed(&root.0);
    let cache = root.0.join("cache");
    let envs = [("COYOTE_CACHE_DIR", path_str(&cache)), ("TEST_CMD", "true")];
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(str_field(&base, "baseline_status"), "green", "{base}");
    let out = finalize(&dir, &envs);
    assert_eq!(str_field(&out, "status"), "green", "{out}");

    let repo = fs::canonicalize(&cache)
        .unwrap()
        .join(expected_repo_id(&dir, "proj"));
    let verification = file_names(&repo.join("coyote-verification"));
    assert!(
        verification.len() == 1 && verification[0].ends_with("-finalize.json"),
        "{verification:?} in {}",
        repo.display()
    );
    let baselines = file_names(&repo.join("coyote-baselines"));
    assert!(
        baselines.len() == 1 && baselines[0].starts_with("tests-"),
        "{baselines:?} in {}",
        repo.display()
    );
    assert_eq!(coyote_dirs_in_git(&dir), Vec::<String>::new());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for private in [
            repo.clone(),
            repo.join("coyote-verification"),
            repo.join("coyote-baselines"),
        ] {
            let mode = fs::metadata(&private).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", private.display());
        }
    }
}

/// Records older runs wrote under the common git dir are still read where
/// the cache root has none, and are not copied into it.
#[test]
fn records_left_in_the_common_git_dir_are_still_read() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("legacy-common");
    let dir = committed(&root.0);
    let cmd = "printf 'test known ... FAILED\\n'; exit 101";
    let first = run_script(BASELINE, &dir, &project_state(&dir), &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&first, "baseline_status"), "red", "{first}");
    write_record(&dir, "round", &json!([result_item("test", "green")]));
    let common = common_git_dir(&dir);
    for kind in ["coyote-baselines", "coyote-verification"] {
        let old = common.join(kind);
        fs::create_dir_all(&old).unwrap();
        let new = cache_store(&dir, kind).unwrap();
        let names = file_names(&new);
        assert_eq!(names.len(), 1, "{kind}: {names:?}");
        fs::rename(new.join(&names[0]), old.join(&names[0])).unwrap();
    }

    let reused = run_script(BASELINE, &dir, &project_state(&dir), &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&reused, "baseline_status"), "red", "{reused}");
    assert!(
        str_field(&reused, "baseline_note").contains("reused"),
        "{reused}"
    );
    let found = lookup_record(&dir, "round");
    assert_eq!(found["status"], "green", "{found}");
    assert!(
        dunce::canonicalize(str_field(&found, "path"))
            .unwrap()
            .starts_with(common.join("coyote-verification")),
        "{found}"
    );
    assert_eq!(file_names(&store(&dir)), Vec::<String>::new());
    assert_eq!(file_names(&verification_store(&dir)), Vec::<String>::new());
}

/// Two linked worktrees of one repository share its store in the cache
/// root; another repository gets its own.
#[test]
fn linked_worktrees_share_a_repo_id_and_repositories_do_not() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("repo-id");
    let main = committed(&root.0);
    let linked = root.0.join("linked");
    git(
        &main,
        &["worktree", "add", "-q", "--detach", path_str(&linked)],
    );
    let other_root = temp_dir("repo-id-other");
    let other = committed(&other_root.0);

    let shared = cache_store(&main, "coyote-verification").unwrap();
    assert_eq!(cache_store(&linked, "coyote-verification").unwrap(), shared);
    assert_eq!(
        shared
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
        expected_repo_id(&main, "proj")
    );
    let apart = cache_store(&other, "coyote-verification").unwrap();
    assert_ne!(apart, shared);
    assert_eq!(
        apart
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
        expected_repo_id(&other, "proj")
    );
    assert_eq!(
        apart.parent().unwrap().parent(),
        shared.parent().unwrap().parent()
    );
}

/// A base worktree an older run left in the in-git store is removed by the
/// sweep once its job has ended, and the job's status there is not rewritten.
#[test]
fn sweep_removes_base_worktrees_older_runs_left_in_git() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("legacy-sweep");
    let dir = committed(&root.0);
    let legacy = common_git_dir(&dir).join("coyote-baselines");
    let worktree = legacy.join("worktrees").join("coyote-base-old");
    fs::create_dir_all(worktree.parent().unwrap()).unwrap();
    git(
        &dir,
        &["worktree", "add", "-q", "--detach", path_str(&worktree)],
    );
    let job = legacy.join("jobs").join("0123456789abcdef");
    fs::create_dir_all(&job).unwrap();
    let status = json!({
        "version": 1,
        "key": "0123456789abcdef",
        "state": "done",
        "worktree": path_str(&worktree),
    })
    .to_string();
    fs::write(job.join("status.json"), &status).unwrap();

    let (code, swept) = shared_py("base_suite.py", &["sweep", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{swept}");
    assert!(!worktree.exists(), "{} not swept", worktree.display());
    assert!(
        !git(&dir, &["worktree", "list", "--porcelain"]).contains("coyote-base-old"),
        "the old worktree is still registered"
    );
    assert_eq!(fs::read_to_string(job.join("status.json")).unwrap(), status);
}

/// Under build_lock the job starts only after the lap's selected commands,
/// and its command runs under the same prefix.
#[test]
fn round_base_job_waits_for_the_selected_commands_under_build_lock() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("build-lock");
    let dir = committed(&root.0);
    let log = root.0.join("lock.log");
    let wrapper = root.0.join("wrap.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" >> '{}'\nexec \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", path_str(&wrapper)])
        .status()
        .unwrap();
    // run_gate evals build_lock as shell words, which would drop the
    // backslashes of a Windows path.
    let lock = path_str(&wrapper).replace('\\', "/");
    let mut envs = round("true");
    envs.push(("LLM_AGENT_VAR_BUILD_LOCK", &lock));
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(
        str_field(&base, "baseline_mode"),
        "background (deferred: build_lock)",
        "{base}"
    );
    assert!(!store(&dir).join("jobs").exists(), "the job started early");
    assert!(!log.exists(), "baseline_tests ran under the lock");

    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &["echo targeted"], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    let report = str_field(&out, "baseline_report");
    if !cfg!(unix) {
        // The deferred job needs its own process group, so none starts here.
        assert!(
            last_line(report).starts_with("Baseline mode: lazy ("),
            "{report}"
        );
        return;
    }
    assert!(
        report.contains(&format!("Base suite runs under build_lock `{lock}`")),
        "{report}"
    );
    assert_eq!(
        last_line(report),
        "Baseline mode: background (deferred: build_lock)",
        "{report}"
    );
    let key = fs::read_dir(store(&dir).join("jobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    let record = await_base(&dir, &key);
    assert_eq!(str_field(&record, "lock_prefix"), lock, "{record}");
    let ran = lines(&log);
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(!ran[0].contains("coyote-base-"), "{ran:?}");
    assert!(ran[1].contains("coyote-base-"), "{ran:?}");
}

/// A selected command that already starts with the build_lock prefix runs
/// under it once: one wrapper call for the command and one for the base job.
#[test]
fn round_selected_command_holding_the_build_lock_prefix_runs_under_it_once() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("build-lock-prefixed");
    let dir = committed(&root.0);
    let log = root.0.join("lock.log");
    let wrapper = root.0.join("wrap.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" >> '{}'\nexec \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", path_str(&wrapper)])
        .status()
        .unwrap();
    let lock = path_str(&wrapper).replace('\\', "/");
    let mut envs = round("true");
    envs.push(("LLM_AGENT_VAR_BUILD_LOCK", &lock));
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let selected = format!("{lock} echo targeted");
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[&selected], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert!(
        str_field(&out, "tests_output").contains(&format!("Ran: {lock} echo targeted (targeted)")),
        "{out}"
    );
    if !cfg!(unix) {
        assert_eq!(lines(&log).len(), 1, "{:?}", lines(&log));
        return;
    }
    let key = fs::read_dir(store(&dir).join("jobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    await_base(&dir, &key);
    let ran = lines(&log);
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(!ran[0].contains("coyote-base-"), "{ran:?}");
    assert!(ran[1].contains("coyote-base-"), "{ran:?}");
}

/// A base record taken from a linked worktree is in the store the whole
/// repository shares, so the main worktree reuses it.
#[test]
fn round_record_from_a_linked_worktree_is_reused_by_the_main_one() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("linked-worktree");
    let main = committed(&root.0);
    let linked = root.0.join("linked");
    git(
        &main,
        &["worktree", "add", "-q", "--detach", path_str(&linked)],
    );
    let envs = round("true");
    let out = run_script(BASELINE, &linked, &project_state(&linked), &envs);
    let key = str_field(&out, "baseline_key").to_string();
    settle_base(&linked, &out, "true");
    let common = store(&main);
    assert_eq!(store(&linked), common);
    assert!(
        common.join(format!("tests-{key}.json")).is_file(),
        "no record for {key} in {}",
        common.display()
    );
    let reused = run_script(BASELINE, &main, &project_state(&main), &envs);
    assert_eq!(str_field(&reused, "baseline_mode"), "reused", "{reused}");
    assert_eq!(str_field(&reused, "baseline_key"), key, "{reused}");
}

/// A record a synchronous full-tier baseline stored at the floor is reused
/// by the round tier, also from the per-worktree directory older runs wrote
/// to, which both tiers read and neither writes.
#[test]
fn round_baseline_reuses_a_synchronous_record_at_the_floor() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("floor-reuse");
    let dir = committed(&root.0);
    let cmd = "printf 'test known ... FAILED\\n'; exit 101";
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let sync = run_script(BASELINE, &dir, &project_state(&dir), &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&sync, "baseline_status"), "red", "{sync}");
    commit_file(&dir, "later.txt");
    let mut envs = round(cmd);
    envs.push(("LLM_AGENT_VAR_BASELINE_FLOOR", &floor));
    let out = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(str_field(&out, "baseline_mode"), "reused", "{out}");
    assert_eq!(str_field(&out, "baseline_status"), "red", "{out}");
    assert_eq!(str_field(&out, "baseline_base"), floor, "{out}");
    assert_eq!(out["baseline_failures"], json!(["known"]), "{out}");
    assert!(!store(&dir).join("jobs").exists(), "a job started");

    let linked = root.0.join("linked");
    git(
        &dir,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path_str(&linked),
            &floor,
        ],
    );
    let legacy = PathBuf::from(git(
        &linked,
        &["rev-parse", "--git-path", "coyote-baselines"],
    ));
    let legacy = if legacy.is_absolute() {
        legacy
    } else {
        linked.join(legacy)
    };
    fs::create_dir_all(&legacy).unwrap();
    let records: Vec<PathBuf> = fs::read_dir(store(&dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let moved = legacy.join(records[0].file_name().unwrap());
    fs::rename(&records[0], &moved).unwrap();

    let full = run_script(
        BASELINE,
        &linked,
        &project_state(&linked),
        &[("TEST_CMD", cmd)],
    );
    assert_eq!(str_field(&full, "baseline_status"), "red", "{full}");
    assert!(
        str_field(&full, "baseline_note").contains("reused"),
        "{full}"
    );
    let round_out = run_script(BASELINE, &linked, &project_state(&linked), &round(cmd));
    assert_eq!(
        str_field(&round_out, "baseline_mode"),
        "reused",
        "{round_out}"
    );
    assert_eq!(fs::read_dir(&legacy).unwrap().count(), 1);
    assert!(
        !records[0].exists(),
        "a reused legacy record was written to the shared store"
    );
}

/// The key base_suite.py stores HEAD's record of `cmd` in `dir` under.
fn head_key(dir: &Path, cmd: &str) -> String {
    let head = git(dir, &["rev-parse", "HEAD"]);
    let output = Command::new("python3")
        .args([
            "-c",
            "import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest()[:16])",
            &format!("{head}\n.\n{cmd}"),
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// With no floor, or one naming HEAD, the round tier's base is the nearest
/// commit on HEAD's first-parent chain with a base record, and the note says
/// the implicit rule chose it.
#[test]
fn round_baseline_with_an_implicit_floor_takes_the_nearest_recorded_base() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("implicit-floor");
    let dir = committed(&root.0);
    let cmd = "true";
    let recorded = git(&dir, &["rev-parse", "HEAD"]);
    let first = run_script(BASELINE, &dir, &project_state(&dir), &round(cmd));
    settle_base(&dir, &first, cmd);
    let head = commit_file(&dir, "later.txt");
    for floor in ["", head.as_str()] {
        let mut envs = round(cmd);
        envs.push(("LLM_AGENT_VAR_BASELINE_FLOOR", floor));
        let out = run_script(BASELINE, &dir, &project_state(&dir), &envs);
        assert_eq!(str_field(&out, "baseline_base"), recorded, "{floor}: {out}");
        assert_eq!(str_field(&out, "baseline_mode"), "reused", "{out}");
        assert!(
            str_field(&out, "baseline_note").ends_with(&format!(
                "No baseline_floor named this run's base, so the base is {}, the nearest commit on HEAD's first-parent chain with a base suite record or job, 1 commit(s) before HEAD.",
                &recorded[..7]
            )),
            "{out}"
        );
    }
}

/// The implicit base keeps the date rule: the recorded base stands until a
/// commit older than its record lands, and then the base is HEAD.
#[test]
fn round_baseline_with_an_implicit_floor_stays_on_head_past_an_older_commit() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("implicit-floor-older");
    let dir = committed(&root.0);
    let cmd = "true";
    let recorded = git(&dir, &["rev-parse", "HEAD"]);
    let first = run_script(BASELINE, &dir, &project_state(&dir), &round(cmd));
    settle_base(&dir, &first, cmd);
    commit_file(&dir, "later.txt");
    let reused = run_script(BASELINE, &dir, &project_state(&dir), &round(cmd));
    assert_eq!(str_field(&reused, "baseline_base"), recorded, "{reused}");
    let head = commit_file_dated_2001(&dir, "old.txt");
    let out = run_script(BASELINE, &dir, &project_state(&dir), &round(cmd));
    assert_eq!(str_field(&out, "baseline_base"), head, "{out}");
    assert!(
        !str_field(&out, "baseline_note").contains("No baseline_floor named"),
        "{out}"
    );
    settle_base(&dir, &out, cmd);
}

/// A red command is judged against the base baseline_tests fixed, even
/// after HEAD moves: a failure the change committed is not pre-existing.
#[test]
fn round_red_command_is_judged_at_the_fixed_base_after_head_moves() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("moved-head");
    let dir = committed(&root.0);
    let cmd = "if [ -e broken.txt ]; then printf 'test known ... FAILED\\n'; exit 101; fi";
    let envs = round(cmd);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let record = settle_base(&dir, &base, cmd);
    assert_eq!(str_field(&record, "status"), "green", "{record}");
    commit_file(&dir, "broken.txt");
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[cmd], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert!(
        str_field(&out, "tests_output").contains("was green, so these failures are new"),
        "{out}"
    );
}

/// A selected command holding a line break is dropped before anything runs,
/// so it can neither run nor forge a line of the report.
#[test]
fn round_drops_selected_commands_holding_line_breaks() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("line-breaks");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let state = lap_state(
        &dir,
        &base,
        &["echo kept", "true\ntouch forged.txt"],
        &["true\rTier: forged"],
    );
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert!(
        str_field(&out, "tests_tier").starts_with("round: targeted `echo kept`; impacted none;"),
        "{out}"
    );
    assert!(!dir.join("forged.txt").exists(), "a dropped command ran");
    settle_base(&dir, &base, "true");
}

/// Trailing whitespace is stripped before the line-break test, the
/// configured full test command is never dropped even across lines, and
/// every dropped command is named JSON-quoted on one Dropped: line.
#[test]
fn round_selection_keeps_full_command_with_trailing_newline_and_reports_drops() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("full-newline");
    let dir = committed(&root.0);
    let full = "touch a.txt\ntouch b.txt \n";
    let envs = round(full);
    let picked = run_script(SELECT_FAULT, &dir, &project_state(&dir), &envs);
    assert_eq!(
        picked["targeted"],
        json!(["touch a.txt\ntouch b.txt"]),
        "{picked}"
    );

    let state = lap_state(&dir, &json!({}), &[full], &["true\nTier: forged"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert!(
        dir.join("a.txt").exists() && dir.join("b.txt").exists(),
        "{out}"
    );
    let output = str_field(&out, "tests_output");
    assert!(
        output.starts_with("Dropped: \"true\\nTier: forged\" ("),
        "{out}"
    );
    assert!(
        !output.lines().any(|l| l.starts_with("Tier: forged")),
        "{out}"
    );

    let state = lap_state(&dir, &json!({}), &[], &["true\rTier: forged \n"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert!(
        str_field(&out, "tests_verdict").starts_with("NOT RUN: "),
        "{out}"
    );
    assert!(
        last_line(str_field(&out, "tests_output"))
            .starts_with("Dropped: \"true\\rTier: forged\" ("),
        "{out}"
    );
}

/// Neither a lap's selected commands nor the base suite job see the agent's
/// LLM_AGENT_VAR_* variables.
#[test]
fn round_commands_and_the_base_job_run_without_agent_variables() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("agent-vars");
    let dir = committed(&root.0);
    let base_env = root.0.join("base-env.txt");
    let lap_env = root.0.join("lap-env.txt");
    let base_cmd = format!("env > '{}'", base_env.display());
    let mut envs = round(&base_cmd);
    envs.push(("LLM_AGENT_VAR_TEST_TIMEOUT", "120"));
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, &base_cmd);
    let lap = format!("env > '{}'", lap_env.display());
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[&lap], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    for file in [&base_env, &lap_env] {
        let seen = lines(file);
        assert!(
            seen.iter().any(|l| l.starts_with("PATH=")),
            "{}: {seen:?}",
            file.display()
        );
        let leaked: Vec<&String> = seen
            .iter()
            .filter(|l| l.starts_with("LLM_AGENT_VAR_"))
            .collect();
        assert!(leaked.is_empty(), "{}: {leaked:?}", file.display());
    }
}

/// base_env runs before the base suite command only: the base job sees the
/// build output dir it sets, while the lap's own commands keep the shared
/// one from the environment.
#[test]
fn base_env_reaches_the_base_job_and_not_the_lap_commands() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("base-env");
    let dir = committed(&root.0);
    let base_seen = root.0.join("base-env.txt");
    let lap_seen = root.0.join("lap-env.txt");
    let base_cmd = format!("env > '{}'", base_seen.display());
    let mut envs = round(&base_cmd);
    envs.push(("GATE_SHARED_OUT", "/shared/out"));
    envs.push((
        "LLM_AGENT_VAR_BASE_ENV",
        r#"export GATE_SHARED_OUT="$PWD/out""#,
    ));
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let lap = format!("env > '{}'", lap_seen.display());
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[&lap], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    let shared = |file: &Path| {
        lines(file)
            .into_iter()
            .find_map(|l| l.strip_prefix("GATE_SHARED_OUT=").map(str::to_string))
            .unwrap_or_else(|| panic!("{}: no GATE_SHARED_OUT", file.display()))
    };
    assert_eq!(shared(&lap_seen), "/shared/out");
    if !cfg!(unix) {
        // The base job needs its own process group, so none starts here.
        return;
    }
    settle_base(&dir, &base, &base_cmd);
    let seen = shared(&base_seen);
    assert!(
        seen.contains("coyote-base-") && seen.ends_with("/out"),
        "{seen}"
    );
    assert!(
        !lines(&base_seen)
            .iter()
            .any(|l| l.starts_with("LLM_AGENT_VAR_") || l.starts_with("GATE_BASE_")),
        "{:?}",
        lines(&base_seen)
    );
}

fn utc_now() -> String {
    let output = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn epoch_in(secs: u64) -> String {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + secs)
        .to_string()
}

/// A job whose pid exists but whose heartbeat went stale is dead, so a
/// reused pid never keeps a job alive; a fresh heartbeat does.
#[test]
fn base_job_with_a_stale_heartbeat_is_not_alive() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("stale-heartbeat");
    let dir = committed(&root.0);
    let key = "0123456789abcdef";
    let job = store(&dir).join("jobs").join(key);
    fs::create_dir_all(&job).unwrap();
    let status = |heartbeat: &str| {
        json!({
            "version": 1, "key": key, "base": git(&dir, &["rev-parse", "HEAD"]),
            "state": "running", "pid": std::process::id(), "pgid": null, "cmd_pgid": null,
            "timeout": 0, "started_at": heartbeat, "heartbeat_at": heartbeat,
            "worktree": null, "error": "",
        })
    };
    let await_job = |secs: u64| {
        shared_py(
            "base_suite.py",
            &[
                "await",
                "--root",
                path_str(&dir),
                "--key",
                key,
                "--until",
                &epoch_in(secs),
            ],
        )
    };

    fs::write(job.join("status.json"), status(&utc_now()).to_string()).unwrap();
    let (code, out) = await_job(1);
    assert_eq!(code, Some(4), "a live job with a fresh heartbeat: {out}");

    fs::write(
        job.join("status.json"),
        status("2001-01-01T00:00:00Z").to_string(),
    )
    .unwrap();
    let (code, out) = await_job(30);
    assert_eq!(code, Some(3), "{out}");
    assert_eq!(str_field(&out, "state"), "killed", "{out}");
}

/// Two lazy runs of one command at one base share the job claim: the
/// command runs once and both get its record.
#[test]
fn concurrent_lazy_runs_at_one_base_run_the_command_once() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("lazy-claim");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let runs = root.0.join("runs.txt");
    let cmd = format!("echo ran >> '{}'; sleep 2", runs.display());
    let spawn = || {
        scrubbed(Path::new("python3"))
            .arg(asset(".shared/base_suite.py"))
            .args([
                "run",
                "--root",
                path_str(&dir),
                "--base",
                &head,
                "--cmd",
                &cmd,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3")
    };
    let first = spawn();
    let second = spawn();
    let outs: Vec<Value> = [first, second]
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            parse("base_suite.py run", &output)
        })
        .collect();
    assert_eq!(outs[0]["record"], outs[1]["record"], "{outs:?}");
    assert_eq!(lines(&runs).len(), 1, "the command ran more than once");
}

/// Two lazy runs at a key whose job already ended without a record take the
/// claim over between them: the command still runs once.
#[test]
fn concurrent_lazy_runs_take_over_the_claim_of_an_ended_job() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("lazy-takeover");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let runs = root.0.join("runs.txt");
    let cmd = format!("echo ran >> '{}'; sleep 2", runs.display());
    let key = head_key(&dir, &cmd);
    let job = store(&dir).join("jobs").join(&key);
    fs::create_dir_all(&job).unwrap();
    let ended = json!({
        "version": 1, "key": key, "base": head, "state": "cancelled", "pid": null,
        "pgid": null, "cmd_pgid": null, "timeout": 0, "started_at": "2001-01-01T00:00:00Z",
        "heartbeat_at": "2001-01-01T00:00:00Z", "worktree": null, "error": "cancelled",
    });
    fs::write(job.join("status.json"), ended.to_string()).unwrap();
    let spawn = || {
        scrubbed(Path::new("python3"))
            .arg(asset(".shared/base_suite.py"))
            .args([
                "run",
                "--root",
                path_str(&dir),
                "--base",
                &head,
                "--cmd",
                &cmd,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3")
    };
    let first = spawn();
    let second = spawn();
    let outs: Vec<Value> = [first, second]
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            parse("base_suite.py run", &output)
        })
        .collect();
    assert_eq!(outs[0]["record"], outs[1]["record"], "{outs:?}");
    assert_eq!(lines(&runs).len(), 1, "the command ran more than once");
    assert_eq!(
        fs::read_dir(store(&dir).join("jobs")).unwrap().count(),
        1,
        "the old claim or the takeover lock was left behind"
    );
}

/// A lazy run that finds an ended claim while another caller holds its
/// takeover lock waits for that takeover and then runs under the claim.
#[test]
fn lazy_run_waits_out_another_callers_takeover_of_an_ended_claim() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("lazy-takeover-wait");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let runs = root.0.join("runs.txt");
    let cmd = format!("echo ran >> '{}'; sleep 1", runs.display());
    let key = head_key(&dir, &cmd);
    let jobs = store(&dir).join("jobs");
    let job = jobs.join(&key);
    fs::create_dir_all(&job).unwrap();
    let ended = json!({
        "version": 1, "key": key, "base": head, "state": "failed", "pid": null,
        "pgid": null, "cmd_pgid": null, "timeout": 0, "started_at": "2001-01-01T00:00:00Z",
        "heartbeat_at": "2001-01-01T00:00:00Z", "worktree": null, "error": "failed",
    });
    fs::write(job.join("status.json"), ended.to_string()).unwrap();
    let lock = jobs.join(format!("{key}.takeover"));
    fs::create_dir(&lock).unwrap();
    let child = scrubbed(Path::new("python3"))
        .arg(asset(".shared/base_suite.py"))
        .args([
            "run",
            "--root",
            path_str(&dir),
            "--base",
            &head,
            "--cmd",
            &cmd,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3");
    let pid = child.id();
    thread::sleep(Duration::from_millis(500));
    fs::rename(&job, root.0.join("ended-claim")).unwrap();
    fs::remove_dir(&lock).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let out = parse("base_suite.py run", &output);
    assert!(out["record"].is_string(), "{out}");
    let status: Value = fs::read_to_string(job.join("status.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .expect("the run left no status.json under its claim, so it ran unclaimed");
    assert_eq!(str_field(&status, "state"), "done", "{status}");
    assert_eq!(status["pid"], json!(pid), "{status}");
    assert_eq!(
        lines(&runs).len(),
        1,
        "the command did not run exactly once"
    );
}

/// A run whose worktree vanished stores no record, and a symlinked
/// worktrees directory is refused.
#[cfg(unix)]
#[test]
fn base_run_stores_nothing_from_a_vanished_or_symlinked_worktree() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("vanished");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let run = |cmd: &str| {
        shared_py(
            "base_suite.py",
            &[
                "run",
                "--root",
                path_str(&dir),
                "--base",
                &head,
                "--cmd",
                cmd,
            ],
        )
    };
    let records = || -> usize {
        fs::read_dir(store(&dir))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("tests-"))
                    .count()
            })
            .unwrap_or(0)
    };

    let (code, out) = run("rm -rf \"$PWD\"");
    assert_eq!(code, Some(3), "{out}");
    assert!(
        str_field(&out, "error").contains("vanished during the run, so no record was stored"),
        "{out}"
    );
    assert_eq!(records(), 0);

    let elsewhere = root.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let worktrees = store(&dir).join("worktrees");
    let _ = fs::remove_dir_all(&worktrees);
    std::os::unix::fs::symlink(&elsewhere, &worktrees).unwrap();
    let (code, out) = run("true");
    assert_eq!(code, Some(3), "{out}");
    assert!(str_field(&out, "error").contains("is a symlink"), "{out}");
    assert_eq!(records(), 0);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

/// On Windows, which has no process groups, killing a base run's group
/// ends the whole process tree with taskkill rather than only the bash at
/// its head. The pin stands in os.name and a recording subprocess.run, so
/// every platform takes that branch.
#[test]
fn base_suite_kills_the_process_tree_on_windows() {
    if tools_missing() {
        return;
    }
    let program = "import json, os, sys\n\
        sys.path.insert(0, sys.argv[1])\n\
        import base_suite\n\
        calls = []\n\
        base_suite.subprocess.run = lambda argv, **kw: calls.append(argv)\n\
        base_suite.os.kill = lambda *a: calls.append(['os.kill', *map(str, a)])\n\
        if hasattr(os, 'killpg'):\n    del os.killpg\n\
        os.name = 'nt'\n\
        base_suite.kill_group(4242)\n\
        print(json.dumps(calls))";
    let output = scrubbed(Path::new("python3"))
        .args(["-B", "-c", program])
        .arg(asset(".shared"))
        .output()
        .expect("spawn python3");
    assert_eq!(
        parse("base_suite kill_group", &output),
        json!([["taskkill", "/T", "/F", "/PID", "4242"]]),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Where the platform has no process groups, base_suite.py imports and kills
/// nothing, and the round tier starts no job: baseline_tests and a deferred
/// start in verify_tests report the lazy mode with the reason. A
/// sitecustomize strips the process group calls, so unix runs the branch
/// Windows takes.
#[test]
fn base_suite_imports_without_process_groups() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("no-groups");
    let dir = committed(&root.0);
    let site = root.0.join("site");
    fs::create_dir_all(&site).unwrap();
    fs::write(
        site.join("sitecustomize.py"),
        "import os, signal\n\
         for name in ('getpgid', 'killpg'):\n    if hasattr(os, name):\n        delattr(os, name)\n\
         if hasattr(signal, 'SIGKILL'):\n    del signal.SIGKILL\n",
    )
    .unwrap();
    let program = "import json, sys\n\
        sys.path.insert(0, sys.argv[1])\n\
        import base_suite\n\
        base_suite.kill_group(999999999)\n\
        print(json.dumps([base_suite.own_group(), base_suite.start(sys.argv[2], 'true')]))";
    let output = scrubbed(Path::new("python3"))
        .args(["-B", "-c", program])
        .arg(asset(".shared"))
        .arg(&dir)
        .env("PYTHONPATH", &site)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let reason =
        "this platform has no process groups, so the base suite cannot run as a background job";
    assert_eq!(
        parse("base_suite import", &output),
        json!([null, {
            "key": head_key(&dir, "true"),
            "base": head,
            "mode": "lazy",
            "state": "unsupported",
            "error": reason,
        }]),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!store(&dir).join("jobs").exists(), "a job was claimed");

    let site = path_str(&site);
    let mut envs = round("true");
    envs.extend([("PYTHONPATH", site), ("PYTHONDONTWRITEBYTECODE", "1")]);
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let mode = format!("lazy ({reason})");
    assert_eq!(str_field(&base, "baseline_mode"), mode, "{base}");
    assert!(
        str_field(&base, "baseline_note").starts_with("No background base suite was started"),
        "{base}"
    );
    assert!(!store(&dir).join("jobs").exists(), "a job was claimed");

    envs.push(("LLM_AGENT_VAR_BUILD_LOCK", "env"));
    let deferred = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &deferred, &["true"], &[]),
        &envs,
    );
    assert_eq!(str_field(&out, "tests_verdict"), "passed", "{out}");
    assert_eq!(str_field(&out, "baseline_mode"), mode, "{out}");
    let report = str_field(&out, "baseline_report");
    assert!(
        report.contains(&format!("No background base suite was started ({reason})")),
        "{report}"
    );
    assert!(
        !report.contains("Base suite runs under build_lock"),
        "{report}"
    );
    assert!(!store(&dir).join("jobs").exists(), "a job was claimed");
}

/// cancel kills the live base suite jobs started from this worktree and
/// removes their worktrees, leaving another worktree's job alone;
/// step-runner's format gate calls it first and says so.
#[cfg(unix)]
#[test]
fn base_suite_cancel_stops_this_worktrees_jobs_before_the_step_gates() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("cancel");
    let dir = committed(&root.0);
    let linked = root.0.join("linked");
    git(
        &dir,
        &["worktree", "add", "-q", "--detach", path_str(&linked)],
    );
    let started = |at: &Path, cmd: &str| {
        let out = run_script(BASELINE, at, &project_state(at), &round(cmd));
        let key = str_field(&out, "baseline_key").to_string();
        wait_for("the base command to start", || {
            job_status(&dir, &key)["cmd_pgid"].is_i64()
        });
        key
    };
    // Each command runs until its release file appears, which it never does,
    // so neither job can finish on its own however slow the host is.
    let held = |name: &str| {
        let release = root.0.join(name);
        format!("while [ ! -e '{}' ]; do sleep 0.2; done", release.display())
    };
    let ours = started(&dir, &held("release-ours"));
    let theirs = started(&linked, &held("release-theirs"));
    let status = job_status(&dir, &ours);
    let pid = status["pid"].as_i64().unwrap();
    let worktree = str_field(&status, "worktree").to_string();
    assert!(Path::new(&worktree).exists(), "{worktree}");

    let gate = run_script(
        "step-runner/scripts/verify_format_lint.sh",
        &dir,
        &project_state(&dir),
        &[("FORMAT_CMD", ""), ("LINT_CMD", "")],
    );
    assert!(
        str_field(&gate, "format_output").starts_with(&format!(
            "Cancelled the coder's base suite jobs for this worktree before the step gates: {ours}\n\n"
        )),
        "{gate}"
    );
    assert_eq!(str_field(&job_status(&dir, &ours), "state"), "cancelled");
    wait_for("the cancelled job to die", || !alive(pid));
    assert!(!Path::new(&worktree).exists(), "{worktree} left behind");
    assert_eq!(str_field(&job_status(&dir, &theirs), "state"), "running");

    let (code, again) = shared_py("base_suite.py", &["cancel", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{again}");
    assert_eq!(again["cancelled"], json!([]), "{again}");
}

/// A base suite job cancelled before the step gates is started again by
/// the next lap's baseline, which then runs in the background rather than
/// lazily for the rest of the run.
#[cfg(unix)] // asserts the background job, which runs only where it gets its own process group
#[test]
fn round_baseline_starts_a_cancelled_base_job_again() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("cancel-restart");
    let dir = committed(&root.0);
    let release = root.0.join("release");
    let cmd = format!("while [ ! -e '{}' ]; do sleep 0.2; done", release.display());
    let first = run_script(BASELINE, &dir, &project_state(&dir), &round(&cmd));
    let key = str_field(&first, "baseline_key").to_string();
    wait_for("the base command to start", || {
        job_status(&dir, &key)["cmd_pgid"].is_i64()
    });
    let (code, cancelled) = shared_py("base_suite.py", &["cancel", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{cancelled}");
    assert_eq!(cancelled["cancelled"], json!([key]), "{cancelled}");

    let again = run_script(BASELINE, &dir, &project_state(&dir), &round(&cmd));
    assert_eq!(str_field(&again, "baseline_key"), key, "{again}");
    assert_eq!(
        str_field(&again, "baseline_mode"),
        "background (pending)",
        "{again}"
    );
    fs::write(&release, "").unwrap();
    let record = await_base(&dir, &key);
    assert_eq!(str_field(&record, "status"), "green", "{record}");
}

/// impact_facts names the changed paths, the test files mentioning a
/// changed file's stem, the test files beside it, the full test command with
/// the base suite, and the previous lap.
#[test]
fn impact_facts_reports_every_section_for_a_changed_source_file() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("impact-facts");
    let dir = committed(&root.0);
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(dir.join("tests/uses.txt"), "checks the widget output\n").unwrap();
    fs::write(dir.join("src/beside_test.txt"), "sits next to it\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "tests"]);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("src/widget.txt"), "edited\n").unwrap();
    let state = json!({
        "project_dir": path_str(&dir),
        "baseline_base": head,
        "baseline_key": "0123456789abcdef",
        "baseline_mode": "background (pending)",
        "tests_tier": "round: targeted `a`",
        "targeted": ["run a"],
        "impacted": [],
        "reason": "pinned",
        "tests_verdict": "passed",
    });
    let out = run_py(
        "coder/scripts/impact_facts.py",
        &dir,
        &state,
        &[("TEST_CMD", "run-suite")],
    );
    assert_eq!(str_field(&out, "_next"), "select_checks", "{out}");
    let facts = str_field(&out, "impact_facts");
    let sections: Vec<&str> = facts.split("\n\n").collect();
    assert_eq!(sections.len(), 5, "{facts}");
    assert_eq!(
        sections[0],
        format!(
            "Changed paths since {} (tests marked [test]):\n  src/widget.txt",
            &head[..12]
        )
    );
    assert_eq!(
        sections[1],
        "Test files mentioning `widget` (stem of src/widget.txt):\n  tests/uses.txt"
    );
    assert_eq!(sections[2], "Test files in src/:\n  src/beside_test.txt");
    let suite: Vec<&str> = sections[3].lines().collect();
    assert_eq!(suite[0], "Full test command and base suite:", "{facts}");
    assert_eq!(suite[1], "  command: run-suite", "{facts}");
    let runs_in = suite[2]
        .strip_prefix("  runs in: ")
        .unwrap_or_else(|| panic!("{facts}"));
    assert!(Path::new(runs_in).ends_with("proj"), "{facts}");
    assert_eq!(
        &suite[3..],
        [
            "  baseline mode: background (pending)",
            "  base suite has not finished, duration unknown"
        ],
        "{facts}"
    );
    assert_eq!(
        sections[4],
        "Previous lap's selection and result:\n  targeted: [\"run a\"]\n  impacted: []\n  reason: pinned\n  result: passed"
    );
}

/// A spent time budget or a character cap stops the per-file sections with
/// a note counting the ones left out; the changed paths, the full test
/// command and the previous lap still print.
#[test]
fn impact_facts_cuts_the_per_file_sections_at_its_time_and_size_limits() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("impact-facts-limits");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("src/widget.txt"), "edited\n").unwrap();
    let state = json!({"project_dir": path_str(&dir), "baseline_base": head});
    for (knob, value, note) in [
        (
            "COYOTE_IMPACT_FACTS_SECS",
            "0",
            "Facts cut short: the 0 s budget ran out, 2 per-file sections not gathered",
        ),
        (
            "COYOTE_IMPACT_FACTS_MAX_CHARS",
            "1",
            "Facts cut short: the 1-character cap left out 2 per-file sections",
        ),
    ] {
        let out = run_py(
            "coder/scripts/impact_facts.py",
            &dir,
            &state,
            &[("TEST_CMD", "run-suite"), (knob, value)],
        );
        let facts = str_field(&out, "impact_facts");
        let sections: Vec<&str> = facts.split("\n\n").collect();
        assert_eq!(sections.len(), 4, "{knob}: {facts}");
        assert!(
            sections[0].starts_with("Changed paths since "),
            "{knob}: {facts}"
        );
        assert_eq!(sections[1], note, "{knob}: {facts}");
        assert!(
            sections[2].starts_with("Full test command and base suite:\n  command: run-suite"),
            "{knob}: {facts}"
        );
        assert!(
            sections[3].starts_with("Previous lap's selection and result:"),
            "{knob}: {facts}"
        );
    }
}

/// impact_facts hands the state to gate_lib through the environment, never
/// as a bash argument, which Git Bash on Windows re-parses and mangles. A
/// state holding a backslash, a double quote and a newline still finds the
/// project dir; on unix a bash shim first on PATH logs every argument, and
/// none may carry the state.
#[test]
fn impact_facts_keeps_the_state_off_the_bash_command_line() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("impact-facts-argv");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let tricky = "back\\slash \"quoted\"\nnext line";
    let state = json!({
        "project_dir": path_str(&dir),
        "baseline_base": head,
        "targeted": [tricky],
        "impacted": [],
        "reason": tricky,
    });
    let argv_log = root.0.join("bash-argv.log");
    let mut path_var = None;
    // Windows finds no extensionless shim through PATHEXT and cannot run a
    // shebang script, so only unix logs the arguments.
    if cfg!(unix) {
        let shims = root.0.join("shims");
        fs::create_dir_all(&shims).unwrap();
        let shim = shims.join("bash");
        let real = bash_program().expect("bash resolved by tools_missing");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" >> '{}'\nexec '{}' \"$@\"\n",
                argv_log.display(),
                real.display()
            ),
        )
        .unwrap();
        Command::new("chmod")
            .args(["+x", path_str(&shim)])
            .status()
            .unwrap();
        let rest = env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(shims).chain(env::split_paths(&rest));
        path_var = Some(env::join_paths(paths).unwrap().into_string().unwrap());
    }
    let mut envs = vec![("TEST_CMD", "run-suite")];
    if let Some(path) = &path_var {
        envs.push(("PATH", path.as_str()));
    }
    let out = run_py("coder/scripts/impact_facts.py", &dir, &state, &envs);
    let facts = str_field(&out, "impact_facts");
    let runs_in = facts
        .lines()
        .find_map(|l| l.strip_prefix("  runs in: "))
        .unwrap_or_else(|| panic!("{facts}"));
    assert!(Path::new(runs_in).ends_with("proj"), "{facts}");
    if cfg!(unix) {
        let logged = fs::read_to_string(&argv_log).expect("the bash shim ran");
        let words: Vec<&str> = logged.split('\0').collect();
        assert!(
            words.iter().all(|w| !w.contains("\"project_dir\"")),
            "the state reached bash as an argument: {words:?}"
        );
    }
}

/// A job status or base record that cannot be read gives a lazy or no
/// baseline, and an unreadable verification record counts as missing;
/// none of them ever passes a red run.
#[test]
fn round_unreadable_status_or_record_is_never_green() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("corrupt");
    let dir = committed(&root.0);
    let cmd = "if [ -e broken.txt ]; then printf 'test edited ... FAILED\\n'; exit 101; fi";
    let envs = round(cmd);
    let key = head_key(&dir, cmd);
    let job = store(&dir).join("jobs").join(&key);
    fs::create_dir_all(&job).unwrap();
    fs::write(job.join("status.json"), "{not json").unwrap();
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    let mode = str_field(&base, "baseline_mode");
    assert!(
        mode == "lazy" || (!cfg!(unix) && mode.starts_with("lazy (")),
        "{base}"
    );
    fs::write(dir.join("broken.txt"), "edit").unwrap();
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[cmd], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert!(
        last_line(str_field(&out, "baseline_report")).starts_with("Baseline mode: lazy"),
        "{out}"
    );

    let round_record = str_field(&round_lookup(&dir), "path").to_string();
    fs::write(&round_record, "{").unwrap();
    assert_eq!(str_field(&round_lookup(&dir), "status"), "missing");

    fs::remove_file(dir.join("broken.txt")).unwrap();
    commit_file(&dir, "next.txt");
    let key = head_key(&dir, cmd);
    fs::write(store(&dir).join(format!("tests-{key}.json")), "garbage").unwrap();
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    assert_eq!(str_field(&base, "baseline_mode"), "none", "{base}");
    assert!(
        str_field(&base, "baseline_note").contains("cannot be read"),
        "{base}"
    );
    fs::write(dir.join("broken.txt"), "edit").unwrap();
    let out = run_script(
        VERIFY_TESTS,
        &dir,
        &lap_state(&dir, &base, &[cmd], &[]),
        &envs,
    );
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert!(
        str_field(&out, "tests_output").contains("No baseline to compare with"),
        "{out}"
    );
}

/// A finalize record is green only when a test result is green or
/// pre-existing: green fmt, check and lint with the suite not run, or with
/// no test result at all, are never green and read as missing, since such a
/// record decides nothing.
#[test]
fn finalize_record_without_a_passing_test_result_is_not_green() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-no-test");
    let dir = committed(&root.0);
    let checks: Vec<Value> = ["fmt", "check", "lint"]
        .into_iter()
        .map(|role| result_item(role, "green"))
        .collect();
    let mut not_run = checks.clone();
    not_run.push(result_item("test", "not_run"));
    for results in [json!(not_run), json!(checks)] {
        let path = write_record(&dir, "finalize", &results);
        let lookup = lookup_record(&dir, "finalize");
        assert_eq!(lookup["path"], Value::Null, "{lookup}");
        assert_eq!(
            str_field(&lookup, "status"),
            "missing",
            "{results}: {lookup}"
        );
        assert_eq!(
            record_py(IS_GREEN, &path, "finalize"),
            json!(false),
            "{results}"
        );
    }

    let mut passing = checks;
    passing.push(result_item("test", "pre-existing"));
    let path = write_record(&dir, "finalize", &json!(passing));
    let lookup = lookup_record(&dir, "finalize");
    assert_eq!(str_field(&lookup, "status"), "green", "{lookup}");
    assert_eq!(record_py(IS_GREEN, &path, "finalize"), json!(true));
}

/// A finalize record another writer stored reads as missing even when every
/// row is green: only the finalize gate runs fmt, check, lint and the suite
/// on one tree, so only its records can be reused or cited.
#[test]
fn finalize_record_counts_only_when_the_finalize_gate_wrote_it() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-source");
    let dir = committed(&root.0);
    let rows: Vec<Value> = ["fmt", "check", "lint", "test"]
        .into_iter()
        .map(|role| result_item(role, "green"))
        .collect();
    let rows = json!(rows);
    let base = [
        "write",
        "--root",
        path_str(&dir),
        "--tier",
        "finalize",
        "--writer",
        "step-runner",
    ];
    for extra in [&[][..], &["--source", "step-runner"][..]] {
        let args: Vec<&str> = base.iter().chain(extra).copied().collect();
        let output = record_cli(&args, &rows.to_string());
        assert!(output.status.success(), "{output:?}");
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let lookup = lookup_record(&dir, "finalize");
        assert_eq!(
            str_field(&lookup, "status"),
            "missing",
            "{extra:?}: {lookup}"
        );
        assert_eq!(
            record_py(IS_GREEN, &path, "finalize"),
            json!(false),
            "{extra:?}"
        );
    }

    let path = write_record(&dir, "finalize", &rows);
    assert_eq!(
        str_field(&lookup_record(&dir, "finalize"), "status"),
        "green"
    );
    assert_eq!(record_py(IS_GREEN, &path, "finalize"), json!(true));
}

/// A round record that ran nothing is not green.
#[test]
fn round_record_with_no_results_is_not_green() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("round-empty-record");
    let dir = committed(&root.0);
    let path = write_record(&dir, "round", &json!([]));
    let lookup = lookup_record(&dir, "round");
    assert_eq!(lookup["path"], json!(path), "{lookup}");
    assert_eq!(str_field(&lookup, "status"), "red", "{lookup}");
    assert_eq!(record_py(IS_GREEN, &path, "round"), json!(false));

    let path = write_record(&dir, "round", &json!([result_item("targeted", "green")]));
    assert_eq!(str_field(&lookup_record(&dir, "round"), "status"), "green");
    assert_eq!(record_py(IS_GREEN, &path, "round"), json!(true));
}

/// A record that is not JSON, has another version or names no tree reads
/// as missing, and lookup still exits 0.
#[test]
fn unreadable_wrong_version_or_treeless_records_read_as_missing() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("bad-record");
    let dir = committed(&root.0);
    let path = write_record(&dir, "round", &json!([result_item("targeted", "green")]));
    assert_eq!(str_field(&lookup_record(&dir, "round"), "status"), "green");
    let good: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let mut version = good.clone();
    version["version"] = json!(2);
    let mut treeless = good;
    treeless["tree"] = json!("");
    for (label, text) in [
        ("garbage", "{not json".to_string()),
        ("version 2", version.to_string()),
        ("empty tree", treeless.to_string()),
    ] {
        fs::write(&path, text).unwrap();
        let lookup = lookup_record(&dir, "round");
        assert_eq!(str_field(&lookup, "status"), "missing", "{label}: {lookup}");
        assert_eq!(record_py(READ, &path, "round"), Value::Null, "{label}");
    }
}

/// The full tier, by default or by name, keeps its synchronous baseline and
/// its output: no job, no tier fields, no verification record.
#[test]
fn full_tier_is_unchanged() {
    if tools_missing() {
        return;
    }
    let baseline_keys = [
        "_next",
        "baseline_exit_code",
        "baseline_failure_hash",
        "baseline_failures",
        "baseline_note",
        "baseline_reused_from",
        "baseline_status",
    ];
    for tier in ["", "full"] {
        let root = temp_dir("full-tier");
        let dir = committed(&root.0);
        let envs = [
            ("TEST_CMD", "printf 'test known ... FAILED\\n'; exit 101"),
            ("LLM_AGENT_VAR_VERIFY_TIER", tier),
        ];
        let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
        let mut keys: Vec<&str> = base
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, baseline_keys, "{base}");
        assert_eq!(str_field(&base, "baseline_status"), "red", "{base}");
        let mut state = base.clone();
        state["project_dir"] = json!(path_str(&dir));
        let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
        assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
        assert!(out.get("tests_tier").is_none(), "{out}");
        assert!(out.get("baseline_mode").is_none(), "{out}");
        assert!(!dir.join(".git/coyote-verification").exists());
        assert_eq!(stored_records(&dir), 0);
        assert!(!store(&dir).join("jobs").exists());
        assert_eq!(fs::read_dir(store(&dir)).unwrap().count(), 1);
    }
}

/// The finalize gate accepts the failures the base suite already had,
/// fails a new one, and is unavailable with no base to compare with. Down
/// the first-parent chain a base record counts only while every commit
/// since it was made after it; a floor names the base exactly.
#[test]
fn finalize_gate_judges_the_full_suite_against_the_base() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let cmd = "if [ -e new.txt ]; then printf 'test fresh ... FAILED\\n'; fi; printf 'test known ... FAILED\\n'; exit 101";
    let sync = run_script(BASELINE, &dir, &project_state(&dir), &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&sync, "baseline_status"), "red", "{sync}");
    let envs = [("TEST_CMD", cmd), ("TEST_TIMEOUT", "60")];
    let test_item = |out: &Value| -> Value {
        out["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["role"] == "test")
            .cloned()
            .unwrap_or_else(|| panic!("no test item: {out}"))
    };

    fs::write(dir.join("src/widget.txt"), "edited\n").unwrap();
    let out = finalize(&dir, &envs);
    assert_eq!(str_field(&out, "status"), "green", "{out}");
    assert_eq!(
        str_field(&test_item(&out), "verdict"),
        "pre-existing",
        "{out}"
    );
    let lookup = shared_py(
        "verify_record.py",
        &["lookup", "--root", path_str(&dir), "--tier", "finalize"],
    )
    .1;
    assert_eq!(str_field(&lookup, "status"), "green", "{lookup}");
    assert_eq!(lookup["record"]["tree"], out["tree"], "{lookup}");

    fs::write(dir.join("new.txt"), "new").unwrap();
    let out = finalize(&dir, &envs);
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    assert!(
        str_field(&test_item(&out), "note").contains("new failures: fresh"),
        "{out}"
    );

    fs::remove_file(dir.join("new.txt")).unwrap();
    commit_file(&dir, "later.txt");
    let out = finalize(&dir, &envs);
    assert_eq!(
        str_field(&out, "status"),
        "green",
        "the parent's record: {out}"
    );
    let floored = finalize_with(&dir, &["verify-tiers", &floor], &envs);
    assert_eq!(str_field(&floored, "status"), "green", "{floored}");
    assert!(
        str_field(&test_item(&floored), "note").ends_with(&format!(
            "(judged against the base suite at {}, reused)",
            &floor[..7]
        )),
        "{floored}"
    );

    let other = [
        ("TEST_CMD", "printf 'test other ... FAILED\\n'; exit 1"),
        ("TEST_TIMEOUT", "60"),
    ];
    let out = finalize(&dir, &other);
    assert_eq!(str_field(&out, "status"), "unavailable", "{out}");
    assert_eq!(str_field(&test_item(&out), "verdict"), "red", "{out}");

    commit_file_dated_2001(&dir, "older.txt");
    let out = finalize(&dir, &envs);
    assert_eq!(str_field(&out, "status"), "unavailable", "{out}");
    assert!(
        str_field(&test_item(&out), "note").contains(
            "is older than the base record there, so the record may not be this run's base"
        ),
        "{out}"
    );
}

const RUN_CHECKS: &str = "adversary/scripts/run_checks.py";

/// Seeds the detection cache of `dir` with `fmt` and `lint` commands, then
/// commits whatever is pending: one commit per call, empty or not.
fn detect_commands(dir: &Path, fmt: &str, lint: &str) {
    let cache = json!({
        "type": "unknown", "build": "", "test": "", "check": "", "lint": lint, "fmt": fmt,
    });
    seed_project_cache(dir, &cache.to_string());
    git(dir, &["add", "-A"]);
    git(
        dir,
        &["commit", "-q", "--allow-empty", "-m", "detected commands"],
    );
}

fn item<'a>(out: &'a Value, role: &str) -> &'a Value {
    out["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["role"] == role)
        .unwrap_or_else(|| panic!("no {role} item: {out}"))
}

/// A misformatted file committed in the change turns fmt red with its path,
/// and gets its committed bytes back; a file outside the change that fmt
/// rewrote is restored and only noted.
#[test]
fn finalize_gate_fails_a_committed_misformatted_file_and_restores_it() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt");
    let dir = committed(&root.0);
    detect_commands(
        &dir,
        "for f in src/*.txt; do tr a-z A-Z < \"$f\" > \"$f.t\" && mv \"$f.t\" \"$f\"; done",
        "",
    );
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    commit_file(&dir, "src/committed.txt");
    let tree = worktree_tree(&dir);
    let out = finalize_with(&dir, &["verify-tiers", &floor], &[("TEST_CMD", "true")]);
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "red", "{out}");
    assert_eq!(
        str_field(fmt, "note"),
        "fmt rewrote files in the change, so they are not formatted: src/committed.txt; each was \
         restored to its submitted bytes; restored files outside the change fmt rewrote: src/widget.txt",
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("src/committed.txt")).unwrap(),
        "src/committed.txt"
    );
    assert_eq!(
        fs::read_to_string(dir.join("src/widget.txt")).unwrap(),
        "widget\n"
    );
    assert_eq!(worktree_tree(&dir), tree);
    assert_eq!(str_field(&out, "tree"), tree, "{out}");
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
}

/// An untracked nested repository shows up as a dirty directory; fmt left it
/// alone, so it is neither reported as rewritten nor removed.
#[test]
fn finalize_gate_does_not_report_an_untouched_nested_repository_as_rewritten() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-dir");
    let dir = committed(&root.0);
    detect_commands(&dir, "true", "");
    let nested = dir.join("nested");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    fs::write(nested.join("inner.txt"), "inner\n").unwrap();
    assert!(git(&dir, &["status", "--porcelain", "-uall"]).contains("nested/"));
    let out = finalize(&dir, &[("TEST_CMD", "true")]);
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "green", "{out}");
    assert_eq!(str_field(fmt, "note"), "", "{out}");
    assert_eq!(
        fs::read_to_string(nested.join("inner.txt")).unwrap(),
        "inner\n"
    );
}

/// Adds a submodule at `dir/sub` holding a committed `inner.txt` and commits
/// `fmt` as the detected fmt command.
fn with_submodule(dir: &Path, fmt: &str) -> PathBuf {
    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    fs::write(sub.join("inner.txt"), "inner\n").unwrap();
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-q", "-m", "inner"]);
    let inner_head = git(&sub, &["rev-parse", "HEAD"]);
    git(
        dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub", inner_head.trim()),
        ],
    );
    detect_commands(dir, fmt, "");
    sub
}

/// A tracked submodule is also a directory path in `git status`, but when fmt
/// dirtied it the gate is red, names it, and resets it to its commit.
#[test]
fn finalize_gate_fails_when_fmt_rewrites_a_tracked_submodule() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-submodule");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let sub = with_submodule(
        &dir,
        "tr a-z A-Z < sub/inner.txt > sub/inner.t && mv sub/inner.t sub/inner.txt && touch sub/made.txt",
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    let out = finalize_with(&dir, &["verify-tiers", &floor], &[("TEST_CMD", "true")]);
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "red", "{out}");
    assert_eq!(
        str_field(fmt, "note"),
        "fmt rewrote files in the change, so they are not formatted: sub; each was restored to \
         its submitted bytes",
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(sub.join("inner.txt")).unwrap(),
        "inner\n"
    );
    assert!(!sub.join("made.txt").exists(), "{out}");
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
}

/// A submodule that was already dirty and that fmt left alone is neither
/// reported as rewritten nor touched.
#[test]
fn finalize_gate_leaves_an_untouched_dirty_submodule_alone() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-dirty-submodule");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let sub = with_submodule(&dir, "true");
    fs::write(sub.join("inner.txt"), "edited\n").unwrap();
    fs::write(sub.join("loose.txt"), "loose\n").unwrap();
    let out = finalize_with(&dir, &["verify-tiers", &floor], &[("TEST_CMD", "true")]);
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "green", "{out}");
    assert_eq!(str_field(fmt, "note"), "", "{out}");
    assert_eq!(
        fs::read_to_string(sub.join("inner.txt")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        fs::read_to_string(sub.join("loose.txt")).unwrap(),
        "loose\n"
    );
}

/// A submodule that was already dirty and that fmt also changed is not reset,
/// since that would wipe the edit and the untracked file fmt did not make;
/// it stays as fmt left it and the gate is red, saying why.
#[test]
fn finalize_gate_keeps_the_work_in_a_dirty_submodule_fmt_touched() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-dirty-touched-submodule");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let sub = with_submodule(&dir, "touch sub/made.txt");
    fs::write(sub.join("inner.txt"), "edited\n").unwrap();
    fs::write(sub.join("loose.txt"), "loose\n").unwrap();
    let out = finalize_with(&dir, &["verify-tiers", &floor], &[("TEST_CMD", "true")]);
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "red", "{out}");
    assert_eq!(
        str_field(fmt, "note"),
        "fmt rewrote submodules that were not restored because they already held uncommitted \
         or untracked work a reset would destroy: sub",
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(sub.join("inner.txt")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        fs::read_to_string(sub.join("loose.txt")).unwrap(),
        "loose\n"
    );
    assert!(sub.join("made.txt").exists(), "{out}");
}

/// A detected lint runs once and lands in the record; a failing lint makes
/// the gate red and blocks the final-tier gauntlet; a lint command that is
/// missing (exit 127) is unavailable, never green.
#[test]
fn finalize_gate_runs_a_detected_lint_once_and_never_passes_a_red_or_missing_one() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-lint");
    let dir = committed(&root.0);
    let runs = root.0.join("lint-runs.txt");
    let lint = format!(
        "echo ran >> '{}'; if [ -e lint-bad.txt ]; then exit 3; fi",
        runs.display()
    );
    detect_commands(&dir, "", &lint);
    let envs = [("TEST_CMD", "true")];

    let out = finalize(&dir, &envs);
    assert_eq!(str_field(&out, "status"), "green", "{out}");
    assert_eq!(str_field(item(&out, "lint"), "verdict"), "green", "{out}");
    assert_eq!(lines(&runs).len(), 1, "the lint did not run exactly once");
    let recorded = finalize_lookup(&dir);
    let lint_result = recorded["record"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "lint")
        .cloned()
        .unwrap_or_else(|| panic!("no lint result: {recorded}"));
    assert_eq!(str_field(&lint_result, "cmd"), lint, "{recorded}");
    assert_eq!(str_field(&lint_result, "verdict"), "green", "{recorded}");

    fs::write(dir.join("lint-bad.txt"), "bad").unwrap();
    let before = worktree_tree(&dir);
    let state = json!({"project_dir": path_str(&dir), "review_tree_before": before});
    let red = run_script(FINALIZE_CHECK, &dir, &state, &envs);
    assert_eq!(
        str_field(&red["full_suite_record"], "status"),
        "red",
        "{red}"
    );
    assert_eq!(lines(&runs).len(), 2);
    let mut lanes = green_lanes(&dir, &before, "final");
    lanes["full_suite_record"] = red["full_suite_record"].clone();
    let (verdict, report) = gauntlet_gate(&dir, &lanes);
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(report.contains(&format!("lint `{lint}` red")), "{report}");

    fs::remove_file(dir.join("lint-bad.txt")).unwrap();
    detect_commands(&dir, "", "no-such-lint-command-anywhere");
    let missing = finalize(&dir, &envs);
    assert_eq!(str_field(&missing, "status"), "red", "{missing}");
    let lint_item = item(&missing, "lint");
    assert_eq!(str_field(lint_item, "verdict"), "unavailable", "{missing}");
    assert_eq!(lint_item["exit"], 127, "{missing}");
    let lookup = finalize_lookup(&dir);
    assert_eq!(str_field(&lookup, "status"), "red", "{lookup}");
}

/// Writes an executable shell script `name` holding `body` into `bin`.
#[cfg(unix)]
fn fake_program(bin: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(bin).unwrap();
    let path = bin.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
fn path_with(bin: &Path) -> String {
    format!("{}:{}", bin.display(), env::var("PATH").unwrap_or_default())
}

/// The default formatter commands detection gives a Go or a Python project
/// hand the formatter this tree's tracked and unignored files only. A fake
/// formatter rewrites every file it is given and walks any directory it is
/// given, as a whole-tree formatter does; an unformatted file in a nested
/// `.worktrees/x` work tree is still byte-unchanged after the gate, as is a
/// .gitignore'd source file, while an uncommitted unignored one is
/// formatted. A tree with no such file never runs the formatter without
/// files (on stdin), with the xargs on PATH and, where it is installed, GNU
/// xargs as `gxargs` too. A tracked file deleted from the work tree and not staged
/// is never handed to the formatter, which fails on a missing file as a
/// real one does.
#[cfg(unix)]
#[test]
fn finalize_gate_default_formatters_leave_nested_work_trees_alone() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-scope");
    let bin = root.0.join("bin");
    let no_files = root.0.join("formatter-ran-without-files");
    let formatter = format!(
        r#"case "$1" in --version) echo fake 1.0; exit 0 ;; check) exit 0 ;; format) shift ;; esac
seen=0
for arg in "$@"; do
  case "$arg" in -*) continue ;; esac
  [ -e "$arg" ] || {{ echo "no such file: $arg"; exit 2; }}
  seen=1
  find "$arg" -type f \( -name '*.go' -o -name '*.py' \) | while IFS= read -r f; do
    printf 'formatted\n' > "$f"
  done
done
[ "$seen" = 1 ] || {{ touch '{}'; exit 2; }}
"#,
        no_files.display()
    );
    fake_program(&bin, "gofmt", &formatter);
    fake_program(&bin, "ruff", &formatter);
    let path = path_with(&bin);
    let envs = [
        ("PATH", path.as_str()),
        ("BUILD_CMD", "true"),
        ("TEST_CMD", "true"),
    ];

    let legs = [
        ("go", "go.mod", "module x\n", "go"),
        (
            "python",
            "pyproject.toml",
            "[project]\nname = \"x\"\n",
            "py",
        ),
    ];
    for (label, marker, manifest, ext) in legs {
        let dir = root.0.join(label);
        let source = format!("main.{ext}");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(marker), manifest).unwrap();
        fs::write(dir.join(&source), "unformatted\n").unwrap();
        let ignored = dir.join(format!("ignored.{ext}"));
        fs::write(dir.join(".gitignore"), format!("ignored.{ext}\n")).unwrap();
        fs::write(&ignored, "unformatted\n").unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "fixture"]);
        let untracked = format!("new.{ext}");
        fs::write(dir.join(&untracked), "unformatted\n").unwrap();
        let nested = dir.join(".worktrees/x");
        fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init", "-q"]);
        let other = nested.join(format!("other.{ext}"));
        fs::write(&other, "unformatted\n").unwrap();

        let out = finalize(&dir, &envs);
        let fmt = item(&out, "fmt");
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "unformatted\n",
            "{label}: {out}"
        );
        assert!(
            str_field(fmt, "cmd").starts_with("git ls-files"),
            "{label}: {out}"
        );
        assert!(
            str_field(fmt, "note").contains(&source),
            "{label}: the formatter never got {source}: {out}"
        );
        assert!(
            str_field(fmt, "note").contains(&untracked),
            "{label}: the formatter never got {untracked}: {out}"
        );
        assert_eq!(
            fs::read_to_string(&ignored).unwrap(),
            "unformatted\n",
            "{label}: {out}"
        );
        assert_eq!(
            fs::read_to_string(dir.join(&source)).unwrap(),
            "unformatted\n"
        );
    }

    let gnu_bin = root.0.join("gnu-xargs");
    let mut xargs_paths = vec![("xargs on PATH", path.clone())];
    if let Ok(gxargs) = which::which("gxargs") {
        fake_program(
            &gnu_bin,
            "xargs",
            &format!("exec '{}' \"$@\"\n", gxargs.display()),
        );
        xargs_paths.push(("gxargs", format!("{}:{path}", gnu_bin.display())));
    }
    for (label, marker, manifest, _) in legs {
        let dir = root.0.join(format!("{label}-empty"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(marker), manifest).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "fixture"]);
        for (xargs, path) in &xargs_paths {
            let envs = [
                ("PATH", path.as_str()),
                ("BUILD_CMD", "true"),
                ("TEST_CMD", "true"),
            ];
            let out = finalize(&dir, &envs);
            assert_eq!(
                str_field(item(&out, "fmt"), "verdict"),
                "green",
                "{label} with {xargs}: {out}"
            );
            assert!(
                !no_files.exists(),
                "{label} with {xargs}: the formatter ran without files"
            );
        }
    }

    for (label, marker, manifest, ext) in legs {
        let dir = root.0.join(format!("{label}-deleted"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(marker), manifest).unwrap();
        fs::write(dir.join(format!("main.{ext}")), "formatted\n").unwrap();
        fs::write(dir.join(format!("gone.{ext}")), "unformatted\n").unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "fixture"]);
        fs::remove_file(dir.join(format!("gone.{ext}"))).unwrap();
        let out = finalize(&dir, &envs);
        assert_eq!(
            str_field(item(&out, "fmt"), "verdict"),
            "green",
            "{label}: {out}"
        );
    }
}

/// The lint item names the program the lint command runs (its first word
/// after any VAR=value assignment), by its absolute path, and the first line
/// of its `--version`. A program whose `--version` fails, or hangs, gets no
/// version, the hung one is killed within seconds, and the lint verdict is
/// unaffected. A program inside the project is never run with `--version`,
/// a red lint run still names its program, and a command that is not found
/// (exit 127) names none.
#[cfg(unix)]
#[test]
fn finalize_gate_records_the_lint_program_and_its_version() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-lint-version");
    let dir = committed(&root.0);
    let bin = root.0.join("bin");
    let legs = [
        (
            "fake-lint",
            "[ \"$1\" = --version ] && printf 'fake-lint 1.2.3\\nsecond line\\n'\nexit 0\n",
            "fake-lint 1.2.3",
        ),
        (
            "failing-lint",
            "[ \"$1\" = --version ] && { echo 'no such flag'; exit 2; }\nexit 0\n",
            "",
        ),
        (
            "hung-lint",
            "[ \"$1\" = --version ] && exec sleep 60\nexit 0\n",
            "",
        ),
    ];
    let path = path_with(&bin);
    let envs = [("PATH", path.as_str()), ("TEST_CMD", "true")];
    for (name, body, version) in legs {
        let program = fake_program(&bin, name, body);
        let lint = format!("LINT_LEVEL=strict {name} --all");
        detect_commands(&dir, "", &lint);
        let started = Instant::now();
        let out = finalize(&dir, &envs);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{name}: the gate waited {:?}",
            started.elapsed()
        );
        assert_eq!(str_field(&out, "status"), "green", "{name}: {out}");
        let lint_item = item(&out, "lint");
        assert_eq!(str_field(lint_item, "verdict"), "green", "{name}: {out}");
        assert_eq!(
            str_field(lint_item, "tool_path"),
            path_str(&program.canonicalize().unwrap()),
            "{name}: {out}"
        );
        assert_eq!(
            str_field(lint_item, "tool_version"),
            version,
            "{name}: {out}"
        );
        let recorded = finalize_lookup(&dir);
        let lint_result = recorded["record"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["role"] == "lint")
            .cloned()
            .unwrap_or_else(|| panic!("no lint result: {recorded}"));
        assert_eq!(
            str_field(&lint_result, "tool_version"),
            version,
            "{name}: {recorded}"
        );
        assert_eq!(
            str_field(&lint_result, "tool_path"),
            path_str(&program.canonicalize().unwrap()),
            "{name}: {recorded}"
        );
    }

    let marker = root.0.join("local-lint-ran-with-version");
    let local = fake_program(
        &dir.join("scripts"),
        "lint.sh",
        &format!(
            "[ \"$1\" = --version ] && {{ touch '{}'; echo 'local-lint 9'; }}\nexit 0\n",
            marker.display()
        ),
    );
    let red = fake_program(
        &bin,
        "red-lint",
        "[ \"$1\" = --version ] && { echo 'red-lint 4.5'; exit 0; }\nexit 1\n",
    );
    let local = local.canonicalize().unwrap();
    let red = red.canonicalize().unwrap();
    let legs = [
        ("./scripts/lint.sh --all", "green", path_str(&local), ""),
        ("red-lint --all", "red", path_str(&red), "red-lint 4.5"),
        ("no-such-lint-program --all", "unavailable", "", ""),
    ];
    for (lint, verdict, tool_path, version) in legs {
        detect_commands(&dir, "", lint);
        let out = finalize(&dir, &envs);
        let lint_item = item(&out, "lint");
        assert_eq!(str_field(lint_item, "verdict"), verdict, "{lint}: {out}");
        assert_eq!(
            str_field(lint_item, "tool_path"),
            tool_path,
            "{lint}: {out}"
        );
        assert_eq!(
            str_field(lint_item, "tool_version"),
            version,
            "{lint}: {out}"
        );
    }
    assert!(
        !marker.exists(),
        "the project's own lint script was run with --version"
    );
}

/// A gate whose step timed out, or whose suite could not be judged, writes
/// no record; a stored record like that reads as missing, so finalize_check
/// runs the gate again instead of trusting it.
#[test]
fn finalize_gate_writes_no_record_that_decides_nothing() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-undecided");
    let dir = committed(&root.0);
    let slow = finalize(&dir, &[("TEST_CMD", "sleep 5"), ("TEST_TIMEOUT", "1")]);
    assert_eq!(str_field(&slow, "status"), "red", "{slow}");
    assert_eq!(str_field(item(&slow, "test"), "verdict"), "timed_out");
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "missing");
    assert_eq!(stored_records(&dir), 0, "a timed-out gate wrote a record");

    let odd = finalize(
        &dir,
        &[("TEST_CMD", "printf 'test odd ... FAILED\\n'; exit 1")],
    );
    assert_eq!(str_field(&odd, "status"), "unavailable", "{odd}");
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "missing");
    assert_eq!(
        stored_records(&dir),
        0,
        "an unavailable gate wrote a record"
    );

    write_finalize(
        &dir,
        test_result(
            "run-suite",
            1,
            "red",
            "not classified: no base suite record",
        ),
    );
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "missing");
    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let state = json!({"project_dir": path_str(&dir), "review_tree_before": worktree_tree(&dir)});
    let checked = run_script(FINALIZE_CHECK, &dir, &state, &[("TEST_CMD", &suite)]);
    assert_eq!(
        str_field(&checked["full_suite_record"], "status"),
        "green",
        "{checked}"
    );
    assert_eq!(lines(&runs).len(), 1, "the undecided record was trusted");
}

/// FINALIZE_BUDGET_SECS bounds the whole gate: a step gets only what is left
/// of it, a step with nothing left is not started, and the gate writes no
/// record, so a caller's node timeout above the budget never kills it first.
#[test]
fn finalize_gate_fits_every_step_inside_one_budget() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-budget");
    let dir = committed(&root.0);
    detect_commands(&dir, "sleep 2", "");
    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let started = Instant::now();
    let out = finalize(
        &dir,
        &[
            ("BUILD_CMD", "sleep 120"),
            ("TEST_CMD", &suite),
            ("TEST_TIMEOUT", "600"),
            ("FINALIZE_BUDGET_SECS", "20"),
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(90),
        "the gate ran past its budget: {elapsed:?}"
    );
    let check = item(&out, "check");
    assert_eq!(str_field(check, "verdict"), "timed_out", "{out}");
    assert!(
        str_field(check, "note").contains("of the gate's 20 s budget"),
        "{out}"
    );
    let test = item(&out, "test");
    assert_eq!(str_field(test, "verdict"), "timed_out", "{out}");
    assert_eq!(
        str_field(test, "note"),
        "not started: the gate's 20 s budget was spent",
        "{out}"
    );
    assert!(!runs.exists(), "a step with no budget left ran");
    assert_eq!(
        stored_records(&dir),
        0,
        "a gate out of budget wrote a record"
    );
}

const INFRA_LINE: &str = "gatewrap: infra-failure no capacity within 600s";

/// A command that appends to `counter` on every run and, for its first
/// `infra_runs` runs, prints INFRA_LINE on stderr and exits 75, standing in
/// for a build_lock wrapper that could not run it.
fn infra_cmd(counter: &Path, infra_runs: usize) -> String {
    let c = counter.display();
    format!(
        "touch '{c}'; n=$(($(wc -l < '{c}'))); echo run >> '{c}'; \
         if [ \"$n\" -lt {infra_runs} ]; then echo '{INFRA_LINE}' >&2; exit 75; fi; echo ok"
    )
}

/// A suite the build_lock wrapper could not run, even once retried, leaves
/// the finalize gate at `infra_failure` with no record written, and the
/// review-gauntlet's finalize check reports it unavailable, not red. A retry
/// that runs is judged as usual.
#[test]
fn finalize_gate_writes_no_record_for_an_infra_failure() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-infra");
    let dir = committed(&root.0);
    let counter = root.0.join("runs.txt");
    let cmd = infra_cmd(&counter, 99);
    let out = finalize(&dir, &[("TEST_CMD", &cmd)]);
    assert_eq!(str_field(&out, "status"), "infra_failure", "{out}");
    let test = item(&out, "test");
    assert_eq!(str_field(test, "verdict"), "infra_failure", "{out}");
    assert!(
        str_field(test, "note").starts_with(&format!("INFRA FAILURE: {INFRA_LINE}")),
        "{out}"
    );
    assert_eq!(
        lines(&counter).len(),
        2,
        "the suite must run exactly once more"
    );
    assert_eq!(stored_records(&dir), 0, "an infra failure wrote a record");
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "missing");

    let state = json!({"project_dir": path_str(&dir), "review_tree_before": worktree_tree(&dir)});
    let checked = run_script(FINALIZE_CHECK, &dir, &state, &[("TEST_CMD", &cmd)]);
    let record = &checked["full_suite_record"];
    assert_eq!(str_field(record, "status"), "unavailable", "{checked}");
    assert!(
        str_field(record, "detail").contains("this is not a red run"),
        "{checked}"
    );
    assert_eq!(stored_records(&dir), 0, "an infra failure wrote a record");

    fs::remove_file(&counter).unwrap();
    let out = finalize(&dir, &[("TEST_CMD", &infra_cmd(&counter, 1))]);
    assert_eq!(str_field(&out, "status"), "green", "{out}");
    assert_eq!(lines(&counter).len(), 2);
    assert_eq!(stored_records(&dir), 1, "the green retry wrote no record");
}

/// In the round tier a selected command the build_lock wrapper could not
/// run, even once retried, ends the run with an INFRA FAILURE gate_error;
/// the commands after it are not run and no fix attempt is spent.
#[test]
fn round_infra_failure_ends_the_run_instead_of_the_fix_loop() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("round-infra");
    let dir = committed(&root.0);
    let envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, "true");
    let counter = root.0.join("runs.txt");
    let cmd = infra_cmd(&counter, 99);
    let state = lap_state(&dir, &base, &[&cmd], &["touch impacted.txt"]);
    let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
    assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
    assert_eq!(
        str_field(&out, "tests_verdict"),
        format!("INFRA FAILURE: {INFRA_LINE}"),
        "{out}"
    );
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
    assert!(
        str_field(&out, "gate_error")
            .contains("This is not a red run; the gate wrapper could not run it"),
        "{out}"
    );
    assert_eq!(
        lines(&counter).len(),
        2,
        "the command must run exactly once more"
    );
    assert!(
        !dir.join("impacted.txt").exists(),
        "an impacted command ran"
    );
}

/// A selected command killed at test_timeout re-runs verification once from
/// verify_build; a second kill in the same cycle ends the run. Neither
/// spends a fix attempt.
#[test]
fn round_deadline_kill_reruns_verification_once_then_ends_the_run() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("round-deadline");
    let dir = committed(&root.0);
    let mut envs = round("true");
    let base = run_script(BASELINE, &dir, &project_state(&dir), &envs);
    settle_base(&dir, &base, "true");
    envs.push(("LLM_AGENT_VAR_TEST_TIMEOUT", "1"));
    for (retries, next) in [(0, "verify_build"), (1, "end_failure")] {
        let mut state = lap_state(&dir, &base, &["sleep 30"], &[]);
        state["gate_retries"] = Value::from(retries);
        let out = run_script(VERIFY_TESTS, &dir, &state, &envs);
        assert_eq!(out["tests_ok"], Value::Bool(false), "{out}");
        assert_eq!(
            str_field(&out, "_next"),
            next,
            "gate_retries {retries}: {out}"
        );
        assert!(
            str_field(&out, "gate_error").starts_with("verify_tests TIMED OUT after 1 s"),
            "{out}"
        );
        assert!(out.get("fix_attempts").is_none(), "{out}");
        if retries == 0 {
            assert_eq!(out["gate_retries"], Value::from(1), "{out}");
        } else {
            assert!(out.get("gate_retries").is_none(), "{out}");
        }
    }
}

/// A base suite run the build_lock wrapper could not run stores no record.
#[test]
fn base_run_stores_nothing_from_an_infra_failure() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("base-infra");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let cmd = format!("echo '{INFRA_LINE}' >&2; exit 255");
    let (code, out) = shared_py(
        "base_suite.py",
        &[
            "run",
            "--root",
            path_str(&dir),
            "--base",
            &head,
            "--cmd",
            &cmd,
        ],
    );
    assert_eq!(code, Some(3), "{out}");
    assert_eq!(str_field(&out, "state"), "infra_failure", "{out}");
    assert!(str_field(&out, "error").contains(INFRA_LINE), "{out}");
    let stored = fs::read_dir(store(&dir))
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("tests-"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(stored, 0, "{out}");
}

/// How many verification records the store of `dir`'s repository holds.
fn stored_records(dir: &Path) -> usize {
    fs::read_dir(verification_store(dir))
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// A red gate whose test could not be classified writes no record, since
/// the record would decide nothing.
#[test]
fn finalize_gate_writes_no_record_with_an_unclassified_test() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-unclassified");
    let dir = committed(&root.0);
    detect_commands(&dir, "", "exit 3");
    let cmd = "printf 'test known ... FAILED\\n'; exit 101";
    let out = finalize_with(
        &dir,
        &["verify-tiers", "no-such-floor"],
        &[("TEST_CMD", cmd)],
    );
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    let test = item(&out, "test");
    assert!(
        str_field(test, "note").starts_with("not classified: "),
        "{out}"
    );
    assert_eq!(stored_records(&dir), 0, "{out}");
}

/// A red suite failing the same tests as the base but with another exit
/// code says it does not match the base, not that it has new failures.
#[test]
fn finalize_gate_notes_a_red_suite_whose_exit_code_differs_from_the_base() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-rc-mismatch");
    let dir = committed(&root.0);
    let cmd = "printf 'test known ... FAILED\\n'; if [ -e alt.txt ]; then exit 1; fi; exit 101";
    let sync = run_script(BASELINE, &dir, &project_state(&dir), &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&sync, "baseline_status"), "red", "{sync}");
    fs::write(dir.join("alt.txt"), "alt").unwrap();
    let out = finalize(&dir, &[("TEST_CMD", cmd)]);
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    let note = str_field(item(&out, "test"), "note");
    assert!(
        note.starts_with("does not match the baseline (exit code or output differs) (judged against the base suite at "),
        "{out}"
    );
}

/// A test the run's first commit broke is red at the second commit's base
/// too. With the floor at the run's start the final gate judges the suite
/// against the green suite there, run on demand, and stays red; without it
/// the second commit's base record would pass the failure as pre-existing.
#[test]
fn finalize_gate_with_a_floor_keeps_an_earlier_commits_regression_red() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-floor");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let cmd = "if [ -e broken.txt ]; then printf 'test known ... FAILED\\n'; exit 101; fi";
    let first = commit_file(&dir, "broken.txt");
    let (code, base) = shared_py(
        "base_suite.py",
        &[
            "run",
            "--root",
            path_str(&dir),
            "--base",
            &first,
            "--cmd",
            cmd,
        ],
    );
    assert_eq!(code, Some(0), "{base}");
    commit_file(&dir, "second.txt");
    let envs = [("TEST_CMD", cmd), ("TEST_TIMEOUT", "60")];
    let test_note = |out: &Value| -> String {
        out["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["role"] == "test")
            .map(|i| str_field(i, "note").to_string())
            .unwrap_or_else(|| panic!("no test item: {out}"))
    };

    let chained = finalize(&dir, &envs);
    assert_eq!(str_field(&chained, "status"), "green", "{chained}");

    let state = json!({
        "project_dir": path_str(&dir),
        "review_tree_before": worktree_tree(&dir),
        "baseline_floor": floor,
    });
    let checked = run_script(FINALIZE_CHECK, &dir, &state, &envs);
    let record = &checked["full_suite_record"];
    assert_eq!(str_field(record, "status"), "red", "{checked}");
    assert!(
        str_field(record, "detail").contains(&format!(
            "the base suite was green, so these failures are new (judged against the base suite at {}, lazy (no base suite record or job at {}))",
            &floor[..7],
            &floor[..7]
        )),
        "{checked}"
    );
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "red");

    let floored = finalize_with(&dir, &["verify-tiers", &floor], &envs);
    assert_eq!(str_field(&floored, "status"), "red", "{floored}");
    assert!(
        test_note(&floored).ends_with(&format!(
            "(judged against the base suite at {}, reused)",
            &floor[..7]
        )),
        "{floored}"
    );
}

const ADVERSARY_VERDICT: &str = "adversary/scripts/verdict.py";
const GAUNTLET_GATE: &str = "review-gauntlet/scripts/verdict_gate.py";
const FINALIZE_CHECK: &str = "review-gauntlet/scripts/finalize_check.sh";
const STEP_VERIFY_TESTS: &str = "step-runner/scripts/verify_tests.sh";
const SUITE_CRITERION: &str = "the full test suite passes";
const DEFERRED: &str = "DEFERRED: full suite runs at the final gate";

fn run_py(rel: &str, dir: &Path, state: &Value, envs: &[(&str, &str)]) -> Value {
    let state_file = dir.join(format!("state-{}.json", rel.replace('/', "-")));
    fs::write(&state_file, state.to_string()).unwrap();
    let output = scrubbed(Path::new("python3"))
        .arg(asset(rel))
        .current_dir(dir)
        .env("GRAPH_STATE_FILE", &state_file)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn python3");
    assert!(
        output.status.success(),
        "{rel} exited {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    parse(rel, &output)
}

fn agent_graph(rel: &str) -> serde_yaml::Value {
    serde_yaml::from_str(&fs::read_to_string(asset(rel)).unwrap()).unwrap()
}

/// Writes the finalize record of the worktree tree of `dir` holding
/// `results`, stamped as the finalize gate's.
fn write_finalize(dir: &Path, results: Value) {
    write_finalize_with_floor(dir, results, "");
}

/// Writes the finalize record of the worktree tree of `dir` holding `results`,
/// measured from `floor`.
fn write_finalize_with_floor(dir: &Path, results: Value, floor: &str) {
    let mut child = scrubbed(Path::new("python3"))
        .arg(asset(".shared/verify_record.py"))
        .args([
            "write",
            "--root",
            path_str(dir),
            "--tier",
            "finalize",
            "--writer",
            "verify-tiers",
            "--floor",
            floor,
            "--source",
            FINALIZE_SOURCE,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn python3");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(results.to_string().as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "verify_record.py write");
}

fn finalize_lookup(dir: &Path) -> Value {
    shared_py(
        "verify_record.py",
        &["lookup", "--root", path_str(dir), "--tier", "finalize"],
    )
    .1
}

fn test_result(cmd: &str, exit: i64, verdict: &str, note: &str) -> Value {
    json!([{
        "role": "test",
        "cmd": cmd,
        "exit": exit,
        "duration_s": 1,
        "verdict": verdict,
        "note": note,
        "tail": "",
    }])
}

/// What run_checks.py records for `dir` at `tier`, with `declared` as the
/// verification_commands.
fn adversary_checks(dir: &Path, tier: &str, declared: &[&str]) -> Value {
    let state = json!({
        "project_dir": path_str(dir),
        "verification_tier": tier,
        "verification_commands": json!(declared).to_string(),
        "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
    });
    let lock = dir.with_file_name("review-stack.lock");
    run_py(
        RUN_CHECKS,
        dir,
        &state,
        &[("ADVERSARY_STACK_LOCK_PATH", path_str(&lock))],
    )
}

fn verdict_of(status: &str, evidence: &str, no_test_reason: &str) -> Value {
    json!([{
        "id": "c1",
        "text": SUITE_CRITERION,
        "status": status,
        "evidence": evidence,
        "complaint": "",
        "no_test_reason": no_test_reason,
    }])
}

/// The adversary report for one criterion judged `verdicts`, over the
/// exec_results and full_suite_record that `checks` recorded.
fn adversary_report(dir: &Path, checks: &Value, verdicts: Value, tier: &str) -> String {
    let mut state = json!({
        "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
        "crit_verdicts": verdicts,
        "verification_tier": tier,
        "verification_commands": "[]",
        "debris_summary": "debris: clean",
    });
    for key in ["exec_results", "full_suite_record"] {
        if let Some(value) = checks.get(key) {
            state[key] = value.clone();
        }
    }
    str_field(&run_py(ADVERSARY_VERDICT, dir, &state, &[]), "adv_report").to_string()
}

fn report_line(report: &str, n: usize) -> &str {
    report.lines().nth(n).unwrap_or("")
}

/// At the final tier a worktree tree with no finalize record diverges, even
/// with every criterion met and the declared command run green. The reason
/// leads exec_results as a note that is not a run.
#[test]
fn final_tier_adversary_without_a_finalize_record_diverges_with_every_criterion_met() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-no-record");
    let dir = committed(&root.0);
    let tree = worktree_tree(&dir);
    let checks = adversary_checks(&dir, "final", &["true"]);
    assert_eq!(checks["full_suite_record"]["status"], "missing", "{checks}");
    let line = str_field(&checks["full_suite_record"], "line");
    assert_eq!(
        line,
        format!("FULL-SUITE RECORD MISSING: no finalize record for the worktree tree {tree}"),
        "{checks}"
    );
    let note = format!("{line}; the finalize gate writes this record");
    assert_eq!(
        checks["exec_results"][0],
        json!({"cmd": "", "skipped": "finalize record", "note": note}),
        "{checks}"
    );
    assert_eq!(checks["exec_results"][1]["cmd"], "true", "{checks}");
    assert_eq!(checks["exec_results"][1]["exit"], 0, "{checks}");

    let met = verdict_of("MET", "the recorded run exits 0", "");
    let report = adversary_report(&dir, &checks, met.clone(), "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: DIVERGES",
        "{report}"
    );
    assert_eq!(report_line(&report, 2), line, "{report}");
    assert!(report.contains(&format!("\n1. {line}\n")), "{report}");
    assert!(report.contains(&format!("\n- {note}\n")), "{report}");
    assert!(!report.contains("not run (deadline)"), "{report}");

    let unchecked = adversary_report(&dir, &json!({}), met, "final");
    assert!(
        unchecked
            .contains("FULL-SUITE RECORD MISSING: run_checks recorded no finalize record lookup"),
        "{unchecked}"
    );
}

/// A finalize record for another tree is stale: once the worktree changes,
/// the review diverges.
#[test]
fn final_tier_adversary_with_a_stale_tree_record_diverges() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-stale");
    let dir = committed(&root.0);
    write_finalize(&dir, test_result("run-suite", 0, "green", ""));
    let met = verdict_of("MET", "finalize record run exits 0", "");
    let fresh = adversary_checks(&dir, "final", &[]);
    assert_eq!(fresh["full_suite_record"]["status"], "green", "{fresh}");
    let report = adversary_report(&dir, &fresh, met.clone(), "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: CONFORMS",
        "{report}"
    );

    fs::write(dir.join("src/widget.txt"), "changed after the gate\n").unwrap();
    let stale = adversary_checks(&dir, "final", &[]);
    assert_eq!(stale["full_suite_record"]["status"], "missing", "{stale}");
    let report = adversary_report(&dir, &stale, met, "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: DIVERGES",
        "{report}"
    );
    assert!(
        report_line(&report, 2).starts_with("FULL-SUITE RECORD MISSING: "),
        "{report}"
    );
}

/// With the reviewed tree named, a file another lane writes after it does
/// not hide that tree's record, and a tree with no record is missing.
#[test]
fn final_tier_adversary_looks_up_the_named_review_tree() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-review-tree");
    let dir = committed(&root.0);
    write_finalize(&dir, test_result("run-suite", 0, "green", ""));
    let reviewed = worktree_tree(&dir);
    fs::write(dir.join("src/probe_test.txt"), "written by another lane\n").unwrap();
    let lock = dir.with_file_name("review-stack.lock");
    let checks_for = |tree: &str| {
        let state = json!({
            "project_dir": path_str(&dir),
            "verification_tier": "final",
            "review_tree": tree,
            "verification_commands": "[]",
            "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
        });
        run_py(
            RUN_CHECKS,
            &dir,
            &state,
            &[("ADVERSARY_STACK_LOCK_PATH", path_str(&lock))],
        )
    };

    let named = checks_for(&reviewed);
    assert_eq!(named["full_suite_record"]["status"], "green", "{named}");
    assert_eq!(str_field(&named["full_suite_record"], "tree"), reviewed);
    let met = verdict_of("MET", "finalize record run exits 0", "");
    let report = adversary_report(&dir, &named, met, "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: CONFORMS",
        "{report}"
    );

    let live = checks_for("");
    assert_eq!(live["full_suite_record"]["status"], "missing", "{live}");

    let other = "0123456789abcdef0123456789abcdef01234567";
    let unknown = checks_for(other);
    assert_eq!(
        str_field(&unknown["full_suite_record"], "line"),
        format!("FULL-SUITE RECORD MISSING: no finalize record for the reviewed tree {other}"),
        "{unknown}"
    );

    let gauntlet = agent_graph("review-gauntlet/graph.yaml");
    assert_eq!(
        gauntlet["nodes"]["run_adversary"]["inputs"]["review_tree"].as_str(),
        Some("{{review_tree_before}}")
    );
}

/// A finalize record counts only when it was written with the baseline
/// floor the review runs with, resolved to a commit; a floor that names no
/// commit is none, as the finalize gate records it.
#[test]
fn final_tier_adversary_reuses_a_record_only_for_the_same_floor() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-floor");
    let dir = committed(&root.0);
    let first = git(&dir, &["rev-parse", "HEAD"]);
    let head = commit_file(&dir, "later.txt");
    write_finalize_with_floor(&dir, test_result("run-suite", 0, "green", ""), &first);
    let tree = worktree_tree(&dir);
    let lock = dir.with_file_name("review-stack.lock");
    let checks_for = |review_tree: &str, floor: &str| {
        let state = json!({
            "project_dir": path_str(&dir),
            "verification_tier": "final",
            "review_tree": review_tree,
            "baseline_floor": floor,
            "verification_commands": "[]",
            "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
        });
        run_py(
            RUN_CHECKS,
            &dir,
            &state,
            &[("ADVERSARY_STACK_LOCK_PATH", path_str(&lock))],
        )
    };

    for review_tree in ["", tree.as_str()] {
        let unfloored = checks_for(review_tree, "");
        assert_eq!(
            str_field(&unfloored["full_suite_record"], "line"),
            format!(
                "FULL-SUITE RECORD MISSING: the finalize record for the tree {tree} was written \
                 with floor {first}, not the baseline_floor (none)"
            ),
            "{unfloored}"
        );
        let other = checks_for(review_tree, &head);
        assert_eq!(other["full_suite_record"]["status"], "missing", "{other}");
        for floor in [first.as_str(), "HEAD~1"] {
            let same = checks_for(review_tree, floor);
            assert_eq!(same["full_suite_record"]["status"], "green", "{same}");
        }
    }

    write_finalize(&dir, test_result("run-suite", 0, "green", ""));
    let unresolvable = checks_for("", "no-such-ref");
    assert_eq!(
        unresolvable["full_suite_record"]["status"], "green",
        "{unresolvable}"
    );

    let gauntlet = agent_graph("review-gauntlet/graph.yaml");
    assert_eq!(
        gauntlet["nodes"]["run_adversary"]["inputs"]["baseline_floor"].as_str(),
        Some("{{baseline_floor}}")
    );
}

/// A record lookup that the file system fails is a missing record naming
/// the error, not a runner error. The dangling link in the store fails the
/// scan for a record that differs only under debris_exclude.
#[cfg(unix)]
#[test]
fn final_tier_adversary_reports_a_failed_record_lookup_as_missing() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-lookup-error");
    let dir = committed(&root.0);
    let gated = worktree_tree(&dir);
    write_finalize(&dir, test_result("run-suite", 0, "green", ""));
    let store = verification_store(&dir);
    let record = fs::read_dir(&store)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with("-finalize.json"))
        .unwrap();
    let suffix = record.strip_prefix(gated.as_str()).unwrap();
    std::os::unix::fs::symlink(
        root.0.join("gone.json"),
        store.join(format!("dangling{suffix}")),
    )
    .unwrap();
    fs::write(dir.join("src/widget.txt"), "changed after the gate\n").unwrap();
    let tree = worktree_tree(&dir);
    let lock = dir.with_file_name("review-stack.lock");
    let state = json!({
        "project_dir": path_str(&dir),
        "verification_tier": "final",
        "debris_exclude": "[\"plans\"]",
        "verification_commands": "[]",
        "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
    });
    let checks = run_py(
        RUN_CHECKS,
        &dir,
        &state,
        &[("ADVERSARY_STACK_LOCK_PATH", path_str(&lock))],
    );
    assert_eq!(checks["full_suite_record"]["status"], "missing", "{checks}");
    assert_eq!(str_field(&checks["full_suite_record"], "tree"), tree);
    assert!(
        str_field(&checks["full_suite_record"], "line").starts_with(
            "FULL-SUITE RECORD MISSING: the finalize record lookup failed: [Errno 2] "
        ),
        "{checks}"
    );
}

/// A record with a new failure diverges with the RED line; one whose only
/// failures already failed on the base passes.
#[test]
fn final_tier_adversary_diverges_on_a_regression_and_passes_pre_existing_failures() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-red");
    let dir = committed(&root.0);
    let met = verdict_of("MET", "finalize record run", "");

    write_finalize(
        &dir,
        test_result("run-suite", 101, "red", "new failures: fresh"),
    );
    let red = adversary_checks(&dir, "final", &[]);
    assert_eq!(red["full_suite_record"]["status"], "red", "{red}");
    let line = str_field(&red["full_suite_record"], "line");
    assert!(
        line.starts_with("FULL-SUITE RECORD RED: finalize record "),
        "{line}"
    );
    assert!(
        line.ends_with(": test `run-suite` red (new failures: fresh)"),
        "{line}"
    );
    let report = adversary_report(&dir, &red, met.clone(), "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: DIVERGES",
        "{report}"
    );
    assert_eq!(report_line(&report, 2), line, "{report}");

    write_finalize(
        &dir,
        test_result(
            "run-suite",
            101,
            "pre-existing",
            "pre-existing failures: known",
        ),
    );
    let old = adversary_checks(&dir, "final", &[]);
    assert_eq!(old["full_suite_record"]["status"], "green", "{old}");
    assert_eq!(
        old["exec_results"][0]["baseline"]["status"], "pre-existing",
        "{old}"
    );
    let report = adversary_report(&dir, &old, met, "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: CONFORMS",
        "{report}"
    );
    assert!(
        report.contains("Pre-existing failures (not blocking):\n- `run-suite` -- exit 101"),
        "{report}"
    );
}

/// A green record is the execution evidence: its runs reach exec_results
/// first, naming the record, and the suite it holds does not run again. The
/// declared commands, which a caller keeps to what the finalize gate does
/// not cover, still run after them.
#[test]
fn final_tier_adversary_cites_a_green_record_and_still_runs_the_declared_commands() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-green");
    let dir = committed(&root.0);
    let sentinel = "touch sentinel.txt";
    let lint = "touch lint-ran.txt";
    write_finalize(&dir, test_result(sentinel, 0, "green", ""));
    let record = finalize_lookup(&dir)["record"].clone();
    let checks = adversary_checks(&dir, "final", &[lint]);
    assert!(!dir.join("sentinel.txt").exists(), "the full command ran");
    assert!(
        dir.join("lint-ran.txt").exists(),
        "the declared command did not run"
    );
    let run = &checks["exec_results"][0];
    assert_eq!(str_field(run, "cmd"), sentinel, "{checks}");
    assert_eq!(run["exit"], 0, "{checks}");
    assert_eq!(
        str_field(run, "source"),
        format!(
            "finalize record {} @ {}",
            str_field(&record, "tree"),
            str_field(&record, "recorded_at")
        ),
        "{checks}"
    );
    let declared = &checks["exec_results"][1];
    assert_eq!(str_field(declared, "cmd"), lint, "{checks}");
    assert_eq!(declared["exit"], 0, "{checks}");
    assert!(declared.get("source").is_none(), "{checks}");
    assert_eq!(
        checks["exec_results"].as_array().unwrap().len(),
        2,
        "{checks}"
    );
    assert!(
        str_field(&checks, "tier_note").contains("finalize record of the reviewed tree"),
        "{checks}"
    );
    let evidence = format!(
        "recorded run `{sentinel}` exit 0 ({})",
        str_field(run, "source")
    );
    let report = adversary_report(&dir, &checks, verdict_of("MET", &evidence, ""), "final");
    assert_eq!(
        report_line(&report, 0),
        "ADVERSARIAL_REVIEW: CONFORMS",
        "{report}"
    );
    assert!(report.contains(&evidence), "{report}");

    let plain = adversary_checks(&dir, "", &[sentinel]);
    assert!(dir.join("sentinel.txt").exists(), "{plain}");
    assert!(plain.get("full_suite_record").is_none(), "{plain}");
}

/// A criterion deferred to the final gate conforms at the round tier beside
/// a green recorded run, is partial at the round tier with none, and is
/// always partial at the final tier.
#[test]
fn deferred_criterion_conforms_at_round_and_diverges_at_final() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("adversary-deferred");
    let dir = committed(&root.0);
    let reason = format!("{DEFERRED}; the targeted tests cover the change");
    let deferred = verdict_of("INSPECTED", "src/widget.txt:1 holds the change", &reason);
    let green = json!({
        "exec_results": [{"cmd": "true", "exit": 0, "duration_s": 0.1, "tail": ""}],
        "full_suite_record": {"status": "green", "tree": "t", "line": ""},
    });

    let round = adversary_report(&dir, &green, deferred.clone(), "round");
    assert_eq!(
        report_line(&round, 0),
        "ADVERSARIAL_REVIEW: CONFORMS",
        "{round}"
    );

    let nothing_ran = json!({"exec_results": "none declared"});
    let unproven = adversary_report(&dir, &nothing_ran, deferred.clone(), "round");
    assert_eq!(
        report_line(&unproven, 0),
        "ADVERSARIAL_REVIEW: DIVERGES",
        "{unproven}"
    );
    assert!(
        unproven.contains("1 partial")
            && unproven.contains("deferred to the final gate and judged from the diff only"),
        "{unproven}"
    );

    let fin = adversary_report(&dir, &green, deferred, "final");
    assert_eq!(
        report_line(&fin, 0),
        "ADVERSARIAL_REVIEW: DIVERGES",
        "{fin}"
    );
    assert!(
        fin.contains("1 partial")
            && fin.contains("deferred to the final gate, but this review is the final gate"),
        "{fin}"
    );

    let round_note = str_field(&adversary_checks(&dir, "round", &[]), "tier_note").to_string();
    assert!(round_note.contains(DEFERRED), "{round_note}");
}

/// verdict_gate.py state for a review whose every lane is green.
fn green_lanes(dir: &Path, before: &str, tier: &str) -> Value {
    json!({
        "project_dir": path_str(dir),
        "review_tree_before": before,
        "verification_tier": tier,
        "debris_summary": "debris: clean",
        "code_review_results": ["**Verdict: MERGE-READY**\n"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS\nCriteria: 1/1 met.\n"],
    })
}

fn gauntlet_gate(dir: &Path, state: &Value) -> (String, String) {
    let out = run_py(GAUNTLET_GATE, dir, state, &[]);
    (
        str_field(&out, "gauntlet_verdict").to_string(),
        str_field(&out, "gauntlet_report").to_string(),
    )
}

/// A final-tier gauntlet routes signals to finalize_check, which runs the
/// finalize gate on a miss and writes the record, reuses it on a hit, and
/// reports a red record or an unclassified red suite; the verdict gate blocks
/// on anything but a green record for the reviewed tree, lanes green or not.
#[test]
fn final_tier_gauntlet_runs_the_finalize_gate_once_and_blocks_without_a_green_record() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("gauntlet-final");
    let dir = committed(&root.0);
    fs::write(dir.join("src/widget.txt"), "under review\n").unwrap();

    let signals_state = json!({"project_dir": path_str(&dir), "diff_spec": "worktree"});
    let plain = run_py(
        "review-gauntlet/scripts/signals.py",
        &dir,
        &signals_state,
        &[],
    );
    assert!(plain.get("_next").is_none(), "{plain}");
    let mut final_state = signals_state.clone();
    final_state["verification_tier"] = json!("final");
    let signals = run_py(
        "review-gauntlet/scripts/signals.py",
        &dir,
        &final_state,
        &[],
    );
    assert_eq!(str_field(&signals, "_next"), "finalize_check", "{signals}");
    let before = str_field(&signals, "review_tree_before").to_string();
    assert_eq!(before, worktree_tree(&dir));

    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let check_state = json!({"project_dir": path_str(&dir), "review_tree_before": before});
    let miss = run_script(FINALIZE_CHECK, &dir, &check_state, &[("TEST_CMD", &suite)]);
    let record = &miss["full_suite_record"];
    assert_eq!(str_field(record, "status"), "green", "{miss}");
    assert_eq!(str_field(record, "tree"), before, "{miss}");
    assert_eq!(
        lines(&runs).len(),
        1,
        "the finalize gate did not run the suite"
    );
    assert_eq!(str_field(&finalize_lookup(&dir), "status"), "green");

    let hit = run_script(FINALIZE_CHECK, &dir, &check_state, &[("TEST_CMD", &suite)]);
    assert_eq!(
        str_field(&hit["full_suite_record"], "status"),
        "green",
        "{hit}"
    );
    assert!(
        str_field(&hit["full_suite_record"], "detail").ends_with(", reused"),
        "{hit}"
    );
    assert_eq!(lines(&runs).len(), 1, "a record hit ran the suite again");

    let mut state = green_lanes(&dir, &before, "final");
    state["full_suite_record"] = hit["full_suite_record"].clone();
    let (verdict, report) = gauntlet_gate(&dir, &state);
    assert_eq!(verdict, "PASS", "{report}");
    assert!(
        report.contains("| full-suite | GREEN | finalize record "),
        "{report}"
    );

    let (verdict, report) = gauntlet_gate(&dir, &green_lanes(&dir, &before, "final"));
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains(
            "\n- FULL-SUITE RECORD MISSING: the finalize check did not finish, so no record was looked up or written"
        ),
        "{report}"
    );
    let mut moved = green_lanes(&dir, "0123456789abcdef0123456789abcdef01234567", "final");
    moved["full_suite_record"] = hit["full_suite_record"].clone();
    let (verdict, report) = gauntlet_gate(&dir, &moved);
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains("not the reviewed tree 0123456789abcdef0123456789abcdef01234567"),
        "{report}"
    );

    fs::write(dir.join("src/widget.txt"), "red under review\n").unwrap();
    write_finalize(&dir, test_result(&suite, 101, "red", "new failures: fresh"));
    let red_before = worktree_tree(&dir);
    let red_state = json!({"project_dir": path_str(&dir), "review_tree_before": red_before});
    let red = run_script(FINALIZE_CHECK, &dir, &red_state, &[("TEST_CMD", &suite)]);
    assert_eq!(
        str_field(&red["full_suite_record"], "status"),
        "red",
        "{red}"
    );
    assert_eq!(
        lines(&runs).len(),
        1,
        "a red record hit ran the suite again"
    );
    let mut state = green_lanes(&dir, &red_before, "final");
    state["full_suite_record"] = red["full_suite_record"].clone();
    let (verdict, report) = gauntlet_gate(&dir, &state);
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains("\n- FULL-SUITE RECORD RED: finalize record "),
        "{report}"
    );
    assert!(
        report.contains(&format!("test `{suite}` red (new failures: fresh)")),
        "{report}"
    );

    fs::write(dir.join("src/widget.txt"), "unclassified under review\n").unwrap();
    let odd_before = worktree_tree(&dir);
    let odd_state = json!({"project_dir": path_str(&dir), "review_tree_before": odd_before});
    let odd = run_script(
        FINALIZE_CHECK,
        &dir,
        &odd_state,
        &[("TEST_CMD", "printf 'test other ... FAILED\\n'; exit 1")],
    );
    assert_eq!(
        str_field(&odd["full_suite_record"], "status"),
        "unavailable",
        "{odd}"
    );
    let mut state = green_lanes(&dir, &odd_before, "final");
    state["full_suite_record"] = odd["full_suite_record"].clone();
    let (verdict, report) = gauntlet_gate(&dir, &state);
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains("\n- FULL-SUITE RECORD UNAVAILABLE: "),
        "{report}"
    );

    let gauntlet = agent_graph("review-gauntlet/graph.yaml");
    let node = &gauntlet["nodes"]["finalize_check"];
    assert_eq!(node["script"].as_str(), Some("scripts/finalize_check.sh"));
    assert_eq!(node["timeout"].as_u64(), Some(3600));
    assert_eq!(node["next"].as_str(), Some("debris_lint"));
    assert_eq!(node["fallback"].as_str(), Some("debris_lint"));
    assert_eq!(
        gauntlet["nodes"]["run_adversary"]["inputs"]["verification_tier"].as_str(),
        Some("{{verification_tier}}")
    );
    let script = fs::read_to_string(asset(FINALIZE_CHECK)).unwrap();
    let budget: u64 = script
        .lines()
        .find_map(|l| l.strip_prefix("BUDGET_SECS="))
        .and_then(|v| v.parse().ok())
        .expect("finalize_check.sh must set BUDGET_SECS");
    assert!(
        node["timeout"].as_u64().unwrap() >= budget + 300,
        "the finalize_check node timeout must sit at least 300 s above the {budget} s budget"
    );
}

/// A finalize gate whose fmt step rewrites a reviewed file reports fmt red
/// with the rewritten path, and the reviewed tree keeps its bytes.
#[test]
fn final_tier_gauntlet_reports_a_tree_the_finalize_gate_rewrote() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("gauntlet-rewrite");
    let dir = committed(&root.0);
    seed_project_cache(
        &dir,
        r#"{"type":"unknown","build":"","test":"","check":"","lint":"","fmt":"printf 'formatted\\n' > src/widget.txt"}"#,
    );
    fs::write(dir.join("src/widget.txt"), "unformatted\n").unwrap();
    let before = worktree_tree(&dir);
    let state = json!({
        "project_dir": path_str(&dir),
        "review_tree_before": before,
        "baseline_floor": git(&dir, &["rev-parse", "HEAD"]),
    });
    let out = run_script(FINALIZE_CHECK, &dir, &state, &[("TEST_CMD", "true")]);
    let record = &out["full_suite_record"];
    assert_eq!(str_field(record, "status"), "red", "{out}");
    assert_eq!(str_field(record, "tree"), before, "{out}");
    assert_eq!(
        fs::read_to_string(dir.join("src/widget.txt")).unwrap(),
        "unformatted\n"
    );
    assert!(
        str_field(record, "detail").contains(
            "(fmt rewrote files in the change, so they are not formatted: src/widget.txt;"
        ),
        "{out}"
    );

    let mut lanes = green_lanes(&dir, &before, "final");
    lanes["full_suite_record"] = record.clone();
    let (verdict, report) = gauntlet_gate(&dir, &lanes);
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains("\n- FULL-SUITE RECORD RED: finalize gate ran on tree "),
        "{report}"
    );
}

/// An empty verification_tier leaves the gauntlet verdict, the adversary's
/// runs and its verdict exactly as without the variable; round adds only the
/// criterion checks' note, and an unknown tier fails closed.
#[test]
fn empty_verification_tier_changes_nothing() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("empty-tier");
    let dir = committed(&root.0);
    let before = worktree_tree(&dir);

    let mut absent = green_lanes(&dir, &before, "");
    absent.as_object_mut().unwrap().remove("verification_tier");
    let (verdict, report) = gauntlet_gate(&dir, &absent);
    assert_eq!(verdict, "PASS", "{report}");
    assert!(!report.contains("full-suite"), "{report}");
    for tier in ["", "round"] {
        assert_eq!(
            gauntlet_gate(&dir, &green_lanes(&dir, &before, tier)),
            (verdict.clone(), report.clone()),
            "verification_tier {tier:?}"
        );
    }
    let (verdict, report) = gauntlet_gate(&dir, &green_lanes(&dir, &before, "Final"));
    assert_eq!(verdict, "BLOCKED", "{report}");
    assert!(
        report.contains("verification_tier 'Final' is not"),
        "{report}"
    );

    let mut runs_state = json!({
        "project_dir": path_str(&dir),
        "verification_commands": "[]",
    });
    let without = run_py(RUN_CHECKS, &dir, &runs_state, &[]);
    runs_state["verification_tier"] = json!("");
    assert_eq!(run_py(RUN_CHECKS, &dir, &runs_state, &[]), without);
    assert!(without.get("tier_note").is_none(), "{without}");
    runs_state["verification_tier"] = json!("round");
    let round = run_py(RUN_CHECKS, &dir, &runs_state, &[]);
    assert_eq!(round["exec_results"], without["exec_results"], "{round}");
    assert!(
        round["tier_note"]
            .as_str()
            .is_some_and(|n| n.contains(DEFERRED))
    );
    runs_state["verification_tier"] = json!("rounds");
    let bad = run_py(RUN_CHECKS, &dir, &runs_state, &[]);
    assert!(
        str_field(&bad, "exec_results")
            .starts_with("PIPELINE-FAULT: verification_tier declaration invalid"),
        "{bad}"
    );

    let met = verdict_of("MET", "a test proves it", "");
    let checks = json!({"exec_results": "none declared"});
    let mut state = json!({
        "criteria": [{"id": "c1", "text": SUITE_CRITERION}],
        "crit_verdicts": met,
        "exec_results": "none declared",
        "verification_commands": "[]",
        "debris_summary": "debris: clean",
    });
    let plain = str_field(&run_py(ADVERSARY_VERDICT, &dir, &state, &[]), "adv_report").to_string();
    assert_eq!(adversary_report(&dir, &checks, met.clone(), ""), plain);
    assert_eq!(adversary_report(&dir, &checks, met, "round"), plain);
    state["verification_tier"] = json!("");
    assert_eq!(
        str_field(&run_py(ADVERSARY_VERDICT, &dir, &state, &[]), "adv_report"),
        plain
    );

    let adversary = agent_graph("adversary/graph.yaml");
    let gauntlet = agent_graph("review-gauntlet/graph.yaml");
    for graph in [&adversary, &gauntlet] {
        let tier = graph["variables"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|v| v["name"].as_str() == Some("verification_tier"))
            .expect("verification_tier variable");
        assert_eq!(tier["default"].as_str(), Some(""));
    }
    assert_eq!(adversary["initial_state"]["tier_note"].as_str(), Some(""));
    for node in ["check_criterion", "holistic"] {
        let prompt = effective_prompt(&adversary["nodes"][node]);
        assert!(
            prompt.contains("{{exec_results}}{{tier_note}}\n"),
            "{node}: {prompt}"
        );
    }
}

/// An unknown verification_tier names `pipeline` on the machine line, and
/// its Review incomplete entry quotes the tier fault.
#[test]
fn gauntlet_unknown_tier_is_reported_incomplete() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("unknown-tier-incomplete");
    let dir = committed(&root.0);
    let before = worktree_tree(&dir);
    let out = run_py(
        GAUNTLET_GATE,
        &dir,
        &green_lanes(&dir, &before, "Final"),
        &[],
    );
    assert_eq!(str_field(&out, "gauntlet_verdict"), "BLOCKED", "{out}");
    assert_eq!(
        str_field(&out, "gauntlet_incomplete_line"),
        "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "{out}"
    );
    assert!(
        str_field(&out, "gauntlet_report").contains(
            "\n- pipeline: PIPELINE-FAULT -- verification_tier 'Final' is not '', round or final\n"
        ),
        "{out}"
    );
}

/// A finalize check that left no record, or an unreadable one, never
/// finished: full-suite is named on the machine line as well as blocking.
#[test]
fn gauntlet_killed_finalize_check_is_reported_incomplete() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("killed-finalize");
    let dir = committed(&root.0);
    let before = worktree_tree(&dir);
    let absent = green_lanes(&dir, &before, "final");
    let mut unreadable = absent.clone();
    unreadable["full_suite_record"] = json!({"status": "half-written"});
    for state in [absent, unreadable] {
        let out = run_py(GAUNTLET_GATE, &dir, &state, &[]);
        assert_eq!(str_field(&out, "gauntlet_verdict"), "BLOCKED", "{out}");
        assert_eq!(
            str_field(&out, "gauntlet_incomplete_line"),
            "\nGAUNTLET_REVIEW_INCOMPLETE: full-suite",
            "{out}"
        );
        assert!(
            str_field(&out, "gauntlet_report").contains(
                "\n- full-suite: the finalize check did not finish, so no record was looked up or written\n"
            ),
            "{out}"
        );
    }
}

/// A red finalize record for the reviewed tree is a finding: it blocks, but
/// the review is not incomplete.
#[test]
fn gauntlet_red_finalize_record_is_not_reported_incomplete() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("red-finalize");
    let dir = committed(&root.0);
    let before = worktree_tree(&dir);
    let mut state = green_lanes(&dir, &before, "final");
    state["full_suite_record"] = json!({"status": "red", "tree": before, "detail": "new failures"});
    let out = run_py(GAUNTLET_GATE, &dir, &state, &[]);
    assert_eq!(str_field(&out, "gauntlet_verdict"), "BLOCKED", "{out}");
    assert_eq!(str_field(&out, "gauntlet_incomplete_line"), "", "{out}");
    assert!(
        str_field(&out, "gauntlet_report").contains("\n- FULL-SUITE RECORD RED: new failures"),
        "{out}"
    );
}

/// step-runner seats its coder at the round tier with the commit the step
/// started from as baseline_floor, and its verify_tests gate writes a
/// finalize record after a green suite and reuses it for the same tree.
#[test]
fn step_runner_seats_its_coder_at_round_and_reuses_its_finalize_record() {
    let graph = agent_graph("step-runner/graph.yaml");
    let inputs = &graph["nodes"]["implement"]["inputs"];
    assert_eq!(inputs["verify_tier"].as_str(), Some("round"));
    assert_eq!(
        inputs["baseline_floor"].as_str(),
        Some("{{baseline_floor}}")
    );
    assert_eq!(graph["initial_state"]["baseline_floor"].as_str(), Some(""));
    let output = graph["nodes"]["end_success"]["output"].as_str().unwrap();
    assert!(
        output.contains(
            "\nBuild: {{build_status}} | Tests: {{tests_status}} | Lint: {{lint_status}} | Fix attempts: "
        ),
        "{output}"
    );
    let review = graph["nodes"]["gate_user_review"]["question"]
        .as_str()
        .unwrap();
    assert!(
        review.contains(
            "\nBuild: {{build_status}} | Tests: {{tests_status}} | Lint: {{lint_status}} | "
        ),
        "{review}"
    );
    for key in ["build_status", "tests_status", "lint_status"] {
        assert!(
            graph["initial_state"][key]
                .as_str()
                .is_some_and(|s| s.starts_with("NOT RUN")),
            "{key} must default to NOT RUN"
        );
    }

    if tools_missing() {
        return;
    }
    let root = temp_dir("step-runner-tier");
    let dir = committed(&root.0);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    fs::create_dir_all(dir.join("plans/steps")).unwrap();
    fs::write(
        dir.join("plans/steps/01-first.md"),
        "---\ntitle: first\nstatus: pending\n---\nfirst\n",
    )
    .unwrap();
    let resolved = run_script(
        "step-runner/scripts/resolve_step.sh",
        &dir,
        &json!({}),
        &[("LLM_AGENT_VAR_PROJECT_DIR", path_str(&dir))],
    );
    assert_eq!(str_field(&resolved, "baseline_floor"), head, "{resolved}");

    fs::write(dir.join("src/widget.txt"), "step edit\n").unwrap();
    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let state = json!({
        "project_dir": path_str(&dir),
        "build_ok": true,
        "build_output": "Ran: make check\n\nok",
        "lint_ok": true,
        "lint_output": "(GATE NOT RUN: no lint command configured or detected.)",
    });
    let first = run_script(STEP_VERIFY_TESTS, &dir, &state, &[("TEST_CMD", &suite)]);
    assert_eq!(first["tests_ok"], Value::Bool(true), "{first}");
    assert_eq!(str_field(&first, "_next"), "debt_scan", "{first}");
    assert_eq!(
        str_field(&first, "tests_status"),
        "passed (full suite at the step gate)"
    );
    assert!(
        str_field(&first, "tests_output").starts_with("Ran: "),
        "{first}"
    );
    assert_eq!(lines(&runs).len(), 1);
    assert_eq!(
        stored_records(&dir),
        0,
        "the step gates must write no finalize record"
    );

    write_finalize(&dir, test_result(&suite, 0, "green", ""));
    let second = run_script(STEP_VERIFY_TESTS, &dir, &state, &[("TEST_CMD", &suite)]);
    assert_eq!(second["tests_ok"], Value::Bool(true), "{second}");
    assert_eq!(str_field(&second, "_next"), "debt_scan", "{second}");
    assert!(
        str_field(&second, "tests_output").starts_with("Reused the finalize record "),
        "{second}"
    );
    assert_eq!(
        str_field(&second, "tests_status"),
        "passed (finalize record for this tree reused; the suite was not run again)"
    );
    assert_eq!(lines(&runs).len(), 1, "a record hit ran the suite again");

    write_finalize(&dir, test_result("another-suite", 0, "green", ""));
    let other = run_script(STEP_VERIFY_TESTS, &dir, &state, &[("TEST_CMD", &suite)]);
    assert!(
        str_field(&other, "tests_output").starts_with("Ran: "),
        "a record of another test command must not be reused: {other}"
    );
    assert_eq!(lines(&runs).len(), 2);

    fs::write(dir.join("src/widget.txt"), "known failure\n").unwrap();
    let failing = format!("{suite}; exit 1");
    write_finalize(
        &dir,
        test_result(
            &failing,
            101,
            "pre-existing",
            "pre-existing failures: known",
        ),
    );
    let known = run_script(STEP_VERIFY_TESTS, &dir, &state, &[("TEST_CMD", &failing)]);
    assert_eq!(known["tests_ok"], Value::Bool(false), "{known}");
    assert_eq!(str_field(&known, "_next"), "fix_loop_gate", "{known}");
    assert_eq!(str_field(&known, "tests_status"), "failed (exit 1)");
    assert_eq!(
        lines(&runs).len(),
        3,
        "a record green only through pre-existing failures was reused"
    );

    for (lint, status) in [
        ("true", "passed"),
        ("exit 3", "failed (exit 3)"),
        ("", "NOT RUN (no lint command configured or detected)"),
    ] {
        let gate = run_script(
            "step-runner/scripts/verify_format_lint.sh",
            &dir,
            &project_state(&dir),
            &[("FORMAT_CMD", "true"), ("LINT_CMD", lint)],
        );
        assert_eq!(str_field(&gate, "lint_status"), status, "{lint}: {gate}");
    }

    for (build, status) in [
        ("true", "passed"),
        ("exit 3", "failed (exit 3)"),
        (
            "",
            "NOT RUN (no build/check command configured or detected)",
        ),
    ] {
        let gate = run_script(
            "step-runner/scripts/verify_build.sh",
            &dir,
            &project_state(&dir),
            &[("BUILD_CMD", build)],
        );
        assert_eq!(str_field(&gate, "build_status"), status, "{build}: {gate}");
    }

    let reset = run_script(
        "step-runner/scripts/fix_loop_gate.sh",
        &dir,
        &json!({
            "build_ok": false,
            "build_output": "Ran: make check\nExit code: 3",
            "build_status": "failed (exit 3)",
            "tests_status": "passed (full suite at the step gate)",
            "lint_status": "passed",
        }),
        &[],
    );
    assert_eq!(str_field(&reset, "_next"), "implement", "{reset}");
    for key in ["build_status", "tests_status", "lint_status"] {
        assert_eq!(
            str_field(&reset, key),
            graph["initial_state"][key].as_str().unwrap(),
            "{key}: {reset}"
        );
    }
}

/// Without a floor the gate cannot tell a committed misformatted file from
/// one outside the change, so a rewrite leaves fmt unavailable, never green.
/// The gate and the record it writes are red, as for a lint that could not
/// run, and the file keeps its committed bytes.
#[test]
fn finalize_gate_without_a_floor_never_passes_a_file_fmt_rewrote() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-fmt-no-floor");
    let dir = committed(&root.0);
    detect_commands(
        &dir,
        "for f in src/*.txt; do tr a-z A-Z < \"$f\" > \"$f.t\" && mv \"$f.t\" \"$f\"; done",
        "",
    );
    commit_file(&dir, "src/committed.txt");
    let out = finalize(&dir, &[("TEST_CMD", "true")]);
    assert_eq!(str_field(&out, "status"), "red", "{out}");
    let fmt = item(&out, "fmt");
    assert_eq!(str_field(fmt, "verdict"), "unavailable", "{out}");
    let note = str_field(fmt, "note");
    assert!(note.contains("no floor was given"), "{out}");
    assert!(note.contains("src/committed.txt"), "{out}");
    let lookup = finalize_lookup(&dir);
    assert_eq!(str_field(&lookup, "status"), "red", "{lookup}");
    let recorded = lookup["record"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["role"] == "fmt")
        .unwrap_or_else(|| panic!("no fmt result: {lookup}"));
    assert_eq!(str_field(recorded, "verdict"), "unavailable", "{lookup}");
    assert_eq!(
        fs::read_to_string(dir.join("src/committed.txt")).unwrap(),
        "src/committed.txt"
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
}

/// finalize_check reuses a record only when it was written with the floor
/// the review runs with: a record from a gate run without one is run again
/// once a floor is set, and the record that run writes is then reused.
#[test]
fn finalize_check_reuses_a_record_only_for_the_same_floor() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-check-floor");
    let dir = committed(&root.0);
    let floor = git(&dir, &["rev-parse", "HEAD"]);
    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let envs = [("TEST_CMD", suite.as_str())];
    assert_eq!(str_field(&finalize(&dir, &envs), "status"), "green");
    assert_eq!(lines(&runs).len(), 1);

    let check = |floor: &str| {
        let state = json!({
            "project_dir": path_str(&dir),
            "review_tree_before": worktree_tree(&dir),
            "baseline_floor": floor,
        });
        let out = run_script(FINALIZE_CHECK, &dir, &state, &envs);
        str_field(&out["full_suite_record"], "detail").to_string()
    };
    let floored = check(&floor);
    assert!(
        floored.starts_with("finalize gate ran on tree "),
        "{floored}"
    );
    assert_eq!(lines(&runs).len(), 2);
    let again = check(&floor);
    assert!(again.ends_with(", reused"), "{again}");
    assert_eq!(lines(&runs).len(), 2);
    let unfloored = check("");
    assert!(
        unfloored.starts_with("finalize gate ran on tree "),
        "{unfloored}"
    );

    let unresolved = check("no-such-ref");
    assert!(
        unresolved.ends_with(", reused"),
        "a floor that does not resolve is recorded as none: {unresolved}"
    );
    assert_eq!(lines(&runs).len(), 3);
}

/// finalize_check reports missing with the reason when it cannot read
/// verify_record's passing verdicts, rather than judging records without
/// them. A sitecustomize seats a verify_record module without them, which
/// only that import sees.
#[test]
fn finalize_check_is_missing_when_the_passing_verdicts_cannot_be_read() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-check-passing");
    let dir = committed(&root.0);
    write_finalize(&dir, json!([result_item("test", "green")]));
    let site = root.0.join("site");
    fs::create_dir_all(&site).unwrap();
    fs::write(
        site.join("sitecustomize.py"),
        "import sys, types\nsys.modules['verify_record'] = types.ModuleType('verify_record')\n",
    )
    .unwrap();
    let state = json!({
        "project_dir": path_str(&dir),
        "review_tree_before": worktree_tree(&dir),
    });
    let out = run_script(
        FINALIZE_CHECK,
        &dir,
        &state,
        &[("TEST_CMD", "run test"), ("PYTHONPATH", path_str(&site))],
    );
    let record = &out["full_suite_record"];
    assert_eq!(str_field(record, "status"), "missing", "{out}");
    let detail = str_field(record, "detail");
    assert!(
        detail.starts_with("could not read the passing verdicts from verify_record.py: ")
            && detail.contains("PASSING"),
        "{out}"
    );
}

/// The gauntlet's test_command variable reaches the finalize gate ahead of
/// TEST_CMD, and a record whose suite ran another command is not reused.
#[test]
fn finalize_check_runs_the_test_command_variable_and_reuses_only_its_record() {
    let gauntlet = agent_graph("review-gauntlet/graph.yaml");
    let declared = gauntlet["variables"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|v| v["name"].as_str() == Some("test_command"))
        .expect("review-gauntlet must declare test_command");
    assert_eq!(declared["default"].as_str(), Some(""));

    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-check-test-command");
    let dir = committed(&root.0);
    let runs = root.0.join("suite-runs.txt");
    let suite = format!("echo ran >> '{}'", runs.display());
    let envs = [("TEST_CMD", "exit 9")];
    let check = |test_command: &str| {
        let state = json!({
            "project_dir": path_str(&dir),
            "review_tree_before": worktree_tree(&dir),
            "test_command": test_command,
        });
        run_script(FINALIZE_CHECK, &dir, &state, &envs)["full_suite_record"].clone()
    };

    let first = check(&suite);
    assert_eq!(str_field(&first, "status"), "green", "{first}");
    assert_eq!(lines(&runs).len(), 1, "{first}");
    let lookup = finalize_lookup(&dir);
    let tests: Vec<&str> = lookup["record"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["role"] == "test")
        .map(|r| str_field(r, "cmd"))
        .collect();
    assert_eq!(tests, [suite.as_str()], "{lookup}");

    let again = check(&suite);
    assert!(str_field(&again, "detail").ends_with(", reused"), "{again}");
    assert_eq!(lines(&runs).len(), 1);

    let other = format!("{suite} && echo other >> '{}'", runs.display());
    let rerun = check(&other);
    assert!(
        str_field(&rerun, "detail").starts_with("finalize gate ran on tree "),
        "a record of another test command must not be reused: {rerun}"
    );
    assert_eq!(lines(&runs).len(), 3);
}

/// Every result outside verify_record's passing verdicts names itself in
/// the blocker detail, so a lint that could not run says so.
#[test]
fn finalize_check_names_a_lint_that_could_not_run() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("finalize-check-lint");
    let dir = committed(&root.0);
    write_finalize(
        &dir,
        json!([
            result_item("lint", "unavailable"),
            result_item("test", "green")
        ]),
    );
    let state = json!({
        "project_dir": path_str(&dir),
        "review_tree_before": worktree_tree(&dir),
    });
    let out = run_script(FINALIZE_CHECK, &dir, &state, &[("TEST_CMD", "run test")]);
    let record = &out["full_suite_record"];
    assert_eq!(str_field(record, "status"), "red", "{out}");
    assert!(
        str_field(record, "detail").contains("lint `run lint` unavailable"),
        "{out}"
    );
}

/// A base job that is not alive is never signalled: its process group id
/// may already belong to an unrelated process, which cancel and sweep leave
/// running.
#[cfg(unix)]
#[test]
fn base_suite_never_signals_the_group_of_a_job_that_is_not_alive() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("stale-cancel");
    let dir = committed(&root.0);
    let top = fs::canonicalize(git(&dir, &["rev-parse", "--show-toplevel"])).unwrap();
    let mut bystander = own_process_group(Command::new("sleep").arg("60"))
        .spawn()
        .expect("spawn sleep");
    let pgid = i64::from(bystander.id());
    let key = "fedcba9876543210";
    let job = store(&dir).join("jobs").join(key);
    fs::create_dir_all(&job).unwrap();
    let stale = json!({
        "version": 1, "key": key, "base": git(&dir, &["rev-parse", "HEAD"]),
        "state": "running", "pid": std::process::id(), "pgid": pgid, "cmd_pgid": pgid,
        "root": path_str(&top), "timeout": 0, "started_at": "2001-01-01T00:00:00Z",
        "heartbeat_at": "2001-01-01T00:00:00Z", "worktree": null, "error": "",
    });

    fs::write(job.join("status.json"), stale.to_string()).unwrap();
    let (code, out) = shared_py("base_suite.py", &["cancel", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out["cancelled"], json!([key]), "{out}");
    assert_eq!(str_field(&job_status(&dir, key), "state"), "cancelled");
    thread::sleep(Duration::from_millis(300));
    let cancel_spared = bystander.try_wait().unwrap().is_none();

    fs::write(job.join("status.json"), stale.to_string()).unwrap();
    let (code, out) = shared_py("base_suite.py", &["sweep", "--root", path_str(&dir)]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(str_field(&job_status(&dir, key), "state"), "killed");
    thread::sleep(Duration::from_millis(300));
    let sweep_spared = bystander.try_wait().unwrap().is_none();

    kill_group(pgid);
    let _ = bystander.wait();
    assert!(
        cancel_spared,
        "cancel signalled a stale job's process group"
    );
    assert!(sweep_spared, "sweep signalled a stale job's process group");
}

/// The step-runner's test command runs with the agent's LLM_AGENT_VAR_*
/// variables un-exported, while the build_lock prefix they hold still
/// applies.
#[test]
fn step_runner_test_command_runs_without_agent_variables() {
    if tools_missing() {
        return;
    }
    let root = temp_dir("step-agent-vars");
    let dir = committed(&root.0);
    let seen = root.0.join("step-env.txt");
    let cmd = format!("env > '{}'", seen.display());
    let out = run_script(
        STEP_VERIFY_TESTS,
        &dir,
        &project_state(&dir),
        &[
            ("TEST_CMD", cmd.as_str()),
            ("LLM_AGENT_VAR_STEP_PROBE", "leaked"),
            ("LLM_AGENT_VAR_BUILD_LOCK", "env GATE_LOCK_SEEN=1"),
        ],
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    let env = lines(&seen);
    assert!(env.iter().any(|l| l == "GATE_LOCK_SEEN=1"), "{env:?}");
    let leaked: Vec<&String> = env
        .iter()
        .filter(|l| l.starts_with("LLM_AGENT_VAR_"))
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
}
