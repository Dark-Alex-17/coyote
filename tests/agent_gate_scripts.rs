//! Contract tests for the shipped verification gate scripts under
//! assets/agents: `trim_output` bounds every transcript, the `verify_*`
//! scripts survive 300 KB command output (the per-argument cap that used to
//! crash them is 128 KiB), and both `fix_loop_gate.sh` scripts route the
//! crash / red / green / budget cases the graphs rely on. On unix `bash` and
//! `jq` must be on PATH (asserted, so a missing tool cannot hide the
//! harness); elsewhere the harness skips without them. Every spawn goes
//! through `bash_program`, which resolves bash on PATH and refuses the WSL
//! launcher Windows ships in System32: `Command::new("bash")` by bare name
//! finds that launcher ahead of Git Bash, so the guard and the spawn must
//! agree on one absolute path. Script output is read with CRLF folded to LF
//! because Git Bash and a native jq.exe may end lines that way. That
//! Windows arm (the System32 filter, the CRLF fold) is exercised only on
//! the windows-latest CI lane. The jq argv pin at the bottom only reads the
//! scripts and so runs even where the harness skips.

use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const CODER_GATE: &str = "coder/scripts/fix_loop_gate.sh";
const STEP_RUNNER_GATE: &str = "step-runner/scripts/fix_loop_gate.sh";
const TRANSCRIPT_BYTES: usize = 300_000;
const LAST_LINE: &str = "LAST LINE OF TRANSCRIPT";
const DEFAULT_GATE_ERROR: &str = "no error recorded in state";

/// The first bash on PATH outside System32. The one Windows puts there is
/// the WSL launcher, which is not a shell: it prints a banner about missing
/// distributions and exits 1.
fn bash_program() -> Option<PathBuf> {
    which::which_all("bash")
        .ok()?
        .find(|path| is_outside_system32(path))
}

/// Keep in step with the System32 rule in .shared/base_suite.py, src/testing.rs
/// and tests/{review_lane_grounding,verify_tiers,coder_gate_pins}.rs.
/// Splits on both separators because `Path::components` leaves a Windows
/// path whole on unix, where this is unit-tested.
fn is_outside_system32(path: &Path) -> bool {
    !path
        .to_string_lossy()
        .split(['/', '\\'])
        .any(|part| part.eq_ignore_ascii_case("system32"))
}

#[test]
fn is_outside_system32_reads_windows_and_unix_paths() {
    for launcher in [
        r"C:\Windows\System32\bash.exe",
        r"c:\windows\SYSTEM32\bash.exe",
        "C:/Windows/System32/bash.exe",
        r"\\?\C:\Windows\System32\bash.exe",
    ] {
        assert!(!is_outside_system32(Path::new(launcher)), "{launcher}");
    }
    for shell in [r"C:\Program Files\Git\bin\bash.exe", "/usr/bin/bash"] {
        assert!(is_outside_system32(Path::new(shell)), "{shell}");
    }
}

fn tools_missing() -> bool {
    if cfg!(unix) {
        assert!(
            bash_program().is_some(),
            "bash must resolve on unix; a silent skip would hide the harness"
        );
        assert!(
            which::which("jq").is_ok(),
            "jq must be on PATH on unix; a silent skip would hide the harness"
        );
    }
    let missing = bash_program().is_none() || which::which("jq").is_err();
    if missing {
        eprintln!("skipping: bash/jq not available");
    }
    missing
}

fn asset(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents")
        .join(rel)
}

/// Removes the fixture dir even when an assertion panics mid-run.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// An empty project dir with a pre-seeded detection cache, so scripts that
/// call `detect_project` never fall through to the LLM detector.
fn fixture_dir(label: &str) -> TempDirGuard {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!(
        "coyote-gate-scripts-{label}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    seed_project_cache(
        &dir,
        r#"{"type":"unknown","build":"","test":"","check":"","lint":"","fmt":""}"#,
    );
    TempDirGuard(dir)
}

/// The detection cache file detect_project reads for `dir`, as
/// `.shared/cache_root.py project-cache` names it under this process's
/// cache root (its directory created).
/// Keep in step with the seeding helpers in tests/{coder_gate_pins,verify_tiers}.rs.
fn project_cache_file(dir: &Path) -> PathBuf {
    let mut cmd = Command::new("python3");
    isolated_cache(&mut cmd);
    hermetic_git_env(&mut cmd);
    let output = cmd
        .arg("-B")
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

/// Seeds the detection cache of `dir` with `json`. Without python3 the
/// scripts cache nothing, so there is nothing to seed.
fn seed_project_cache(dir: &Path, json: &str) {
    if which::which("python3").is_ok() {
        fs::write(project_cache_file(dir), json).unwrap();
    }
}

/// `total` bytes of numbered 10-byte lines, ending in `LAST_LINE` without a
/// trailing newline so `$(...)` capture cannot alter it.
fn transcript(total: usize) -> String {
    let mut text = String::with_capacity(total);
    let mut i = 0;
    while text.len() + 10 < total - LAST_LINE.len() {
        text.push_str(&format!("{i:09}\n"));
        i += 1;
    }
    while text.len() < total - LAST_LINE.len() {
        text.push('.');
    }
    text.push_str(LAST_LINE);
    assert_eq!(text.len(), total);
    text
}

fn bash() -> Command {
    let mut cmd = Command::new(bash_program().expect("bash resolved by tools_missing"));
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    isolated_cache(&mut cmd);
    cmd
}

/// Points `cmd` at a user cache root of this test process's own, so no
/// script it runs reads or writes the real one. The variable name is held
/// in a const because binary_harness_pins counts literal cache pins against
/// binary spawns, and these script runs are not binary spawns.
fn isolated_cache(cmd: &mut Command) -> &mut Command {
    const CACHE_DIR_VAR: &str = "COYOTE_CACHE_DIR";
    cmd.env(CACHE_DIR_VAR, test_cache_root())
        .env_remove("XDG_CACHE_HOME")
}

/// The user cache root of this test process, which isolated_cache points
/// every script at.
fn test_cache_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = env::temp_dir().join(format!("coyote-gate-scripts-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    })
}

fn run(output: Output) -> (i32, String, String) {
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n"),
    )
}

/// Runs `snippet` in a bash that has sourced utils.sh, with `$text` bound to
/// the contents of `text_file`.
fn run_util(text_file: &Path, snippet: &str, envs: &[(&str, &str)]) -> (i32, String, String) {
    let script = format!(
        "source '{}'; text=$(cat '{}'; printf x); text=${{text%x}}; {snippet}",
        asset(".shared/utils.sh").display(),
        text_file.display()
    );
    let mut cmd = bash();
    cmd.arg("-c")
        .arg(script)
        .env_remove("COYOTE_GATE_OUTPUT_MAX_BYTES");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    run(cmd.output().expect("spawn bash"))
}

/// Runs a shipped script with `state` delivered through GRAPH_STATE_FILE, so
/// a large state never has to fit in one environment string.
fn run_script(
    rel: &str,
    dir: &Path,
    state: &Value,
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    let state_file = dir.join(format!("state-{}.json", rel.replace('/', "-")));
    fs::write(&state_file, state.to_string()).unwrap();
    let mut cmd = bash();
    cmd.arg(asset(rel))
        .env("GRAPH_STATE_FILE", &state_file)
        .env_remove("GRAPH_STATE")
        .env_remove("COYOTE_GATE_OUTPUT_MAX_BYTES")
        .env_remove("BUILD_CMD")
        .env_remove("TEST_CMD")
        .env_remove("FORMAT_CMD")
        .env_remove("LINT_CMD")
        .env_remove("LLM_AGENT_VAR_TEST_COMMAND")
        .env_remove("LLM_AGENT_VAR_BUILD_LOCK")
        .env_remove("LLM_AGENT_VAR_VERIFY_TIER")
        .env_remove("LLM_AGENT_VAR_BASELINE_FLOOR")
        .env_remove("LLM_AGENT_VAR_TEST_TIMEOUT")
        .env_remove("LLM_AGENT_VAR_BUILD_TIMEOUT")
        .env_remove("TEST_TIMEOUT")
        .env_remove("BUILD_TIMEOUT");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    run(cmd.output().expect("spawn bash"))
}

fn run_script_json(rel: &str, dir: &Path, state: &Value, envs: &[(&str, &str)]) -> Value {
    let (code, stdout, stderr) = run_script(rel, dir, state, envs);
    assert_eq!(
        code, 0,
        "{rel} exited {code}\nstdout: {stdout}\nstderr: {stderr}"
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{rel} emitted invalid JSON ({e}): {stdout}\nstderr: {stderr}"))
}

fn str_field<'a>(out: &'a Value, key: &str) -> &'a str {
    out.get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field '{key}' in {out}"))
}

/// A string field the script captured with `$(jq -r ...)`. On Windows the
/// native jq.exe writes its text-mode output with CRLF, so a multi-line
/// value picks up a CR per line on the way through the script; the fold
/// keeps the byte-equality assertions about the text itself.
fn captured_field(out: &Value, key: &str) -> String {
    let text = str_field(out, key);
    if cfg!(windows) {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    }
}

fn assert_trimmed(input: &str, output: &str, max: usize) {
    let head = max / 4;
    let tail = max - head;
    assert!(
        output.starts_with(&input[..head]),
        "head ({head} bytes) not preserved"
    );
    assert!(
        output.ends_with(&input[input.len() - tail..]),
        "tail ({tail} bytes) not preserved"
    );
    let middle = &output[head..output.len() - tail];
    assert!(
        middle.contains("bytes trimmed"),
        "marker missing: {middle:?}"
    );
    assert!(
        middle.contains(&format!("{} bytes trimmed", input.len() - head - tail)),
        "marker miscounts: {middle:?}"
    );
}

#[test]
fn trim_output_returns_short_input_byte_identical() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-short");
    let file = dir.0.join("in.txt");
    fs::write(&file, "0123456789").unwrap();
    let (code, stdout, stderr) = run_util(&file, r#"trim_output "$text""#, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "0123456789");
}

#[test]
fn trim_output_keeps_head_quarter_and_tail_three_quarters() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-large");
    let file = dir.0.join("in.txt");
    let input = transcript(TRANSCRIPT_BYTES);
    fs::write(&file, &input).unwrap();
    let (code, stdout, stderr) = run_util(&file, r#"trim_output "$text""#, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_trimmed(&input, &stdout, 65_536);
    assert!(stdout.starts_with(&input[..16_384]));
    assert!(stdout.ends_with(&input[input.len() - 49_152..]));
}

#[test]
fn trim_output_ignores_non_numeric_env_override() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-env-garbage");
    let file = dir.0.join("in.txt");
    let input = transcript(TRANSCRIPT_BYTES);
    fs::write(&file, &input).unwrap();
    let (_, default_out, _) = run_util(&file, r#"trim_output "$text""#, &[]);
    let (code, stdout, stderr) = run_util(
        &file,
        r#"trim_output "$text""#,
        &[("COYOTE_GATE_OUTPUT_MAX_BYTES", "xyz")],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, default_out);
}

#[test]
fn trim_output_explicit_max_beats_env_override() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-explicit");
    let file = dir.0.join("in.txt");
    let input = transcript(TRANSCRIPT_BYTES);
    fs::write(&file, &input).unwrap();
    let (code, stdout, stderr) = run_util(
        &file,
        r#"trim_output "$text" 1000"#,
        &[("COYOTE_GATE_OUTPUT_MAX_BYTES", "100")],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_trimmed(&input, &stdout, 1000);
}

#[test]
fn trim_output_reads_leading_zero_override_as_decimal() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-octal");
    let file = dir.0.join("in.txt");
    let input = transcript(TRANSCRIPT_BYTES);
    fs::write(&file, &input).unwrap();
    let (code, stdout, stderr) = run_util(
        &file,
        r#"trim_output "$text""#,
        &[("COYOTE_GATE_OUTPUT_MAX_BYTES", "08")],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_trimmed(&input, &stdout, 8);
}

struct VerifyScript {
    rel: &'static str,
    cmd_env: &'static str,
    ok_key: &'static str,
    output_key: &'static str,
    success_next: &'static str,
}

const VERIFY_SCRIPTS: [VerifyScript; 4] = [
    VerifyScript {
        rel: "coder/scripts/verify_build.sh",
        cmd_env: "BUILD_CMD",
        ok_key: "build_ok",
        output_key: "build_output",
        success_next: "verify_tests",
    },
    VerifyScript {
        rel: "coder/scripts/verify_tests.sh",
        cmd_env: "TEST_CMD",
        ok_key: "tests_ok",
        output_key: "tests_output",
        success_next: "self_review",
    },
    VerifyScript {
        rel: "step-runner/scripts/verify_build.sh",
        cmd_env: "BUILD_CMD",
        ok_key: "build_ok",
        output_key: "build_output",
        success_next: "verify_tests",
    },
    VerifyScript {
        rel: "step-runner/scripts/verify_tests.sh",
        cmd_env: "TEST_CMD",
        ok_key: "tests_ok",
        output_key: "tests_output",
        // A green test run routes through the deterministic debt_scan node, which
        // then falls through to edge_case_sweep.
        success_next: "debt_scan",
    },
];

fn project_state(dir: &Path) -> Value {
    serde_json::json!({ "project_dir": dir.to_string_lossy() })
}

fn write_transcript(dir: &Path) -> String {
    let file = dir.join("transcript.txt");
    fs::write(&file, transcript(TRANSCRIPT_BYTES)).unwrap();
    format!("cat '{}'", file.display())
}

#[test]
fn verify_scripts_survive_300kb_passing_transcript() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-pass");
    let cmd = write_transcript(&dir.0);
    let state = project_state(&dir.0);
    for script in &VERIFY_SCRIPTS {
        let out = run_script_json(
            script.rel,
            &dir.0,
            &state,
            &[(script.cmd_env, cmd.as_str())],
        );
        assert_eq!(
            out[script.ok_key],
            Value::Bool(true),
            "{}: {out}",
            script.rel
        );
        assert_eq!(
            str_field(&out, "_next"),
            script.success_next,
            "{}",
            script.rel
        );
        let output = str_field(&out, script.output_key);
        assert!(output.contains("bytes trimmed"), "{}: {output}", script.rel);
        assert!(output.ends_with(LAST_LINE), "{}: tail lost", script.rel);
    }
}

#[test]
fn verify_scripts_survive_300kb_failing_transcript() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-fail");
    let cmd = format!("{}; exit 1", write_transcript(&dir.0));
    let state = project_state(&dir.0);
    for script in &VERIFY_SCRIPTS {
        let out = run_script_json(
            script.rel,
            &dir.0,
            &state,
            &[(script.cmd_env, cmd.as_str())],
        );
        assert_eq!(
            out[script.ok_key],
            Value::Bool(false),
            "{}: {out}",
            script.rel
        );
        assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{}", script.rel);
        let output = str_field(&out, script.output_key);
        assert!(output.contains("Exit code: 1"), "{}: {output}", script.rel);
        assert!(output.contains("bytes trimmed"), "{}: {output}", script.rel);
        assert!(output.ends_with(LAST_LINE), "{}: tail lost", script.rel);
    }
}

/// step-runner: with no test command configured or detected, verify_tests
/// still moves on to debt_scan, but says the gate did not run rather than
/// reporting a green suite.
#[test]
fn step_runner_verify_tests_without_a_test_command_reports_gate_not_run() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-tests-no-cmd");
    let out = run_script_json(
        "step-runner/scripts/verify_tests.sh",
        &dir.0,
        &project_state(&dir.0),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "debt_scan", "{out}");
    let output = str_field(&out, "tests_output");
    assert!(output.starts_with("(GATE NOT RUN"), "{output}");
    assert!(
        output.contains("This is NOT evidence that tests passed"),
        "{output}"
    );
    assert!(!output.contains("Ran: "), "{output}");
}

/// The `build_lock` graph variable wraps every gate command as ONE unit. Each
/// command reads `$GATE_SEEN` in a child shell so only the prefix can set it.
/// The compound leg proves the second `&&` half is also under the prefix, and
/// the env-led leg uses a real wrapper prefix so a leading `FOO=bar` assignment
/// survives (a word-prefix splice would exec `FOO=bar` as the program). The
/// empty-string leg mirrors the production default of `build_lock: ''`. The
/// `Ran:` line names the effective command, prefix included. A command that
/// already starts with the prefix runs under it once: the nesting wrapper
/// exits 9 when it finds itself inside its own lock.
#[test]
fn verify_scripts_run_gate_under_build_lock_prefix() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-build-lock");
    let state = project_state(&dir.0);
    let simple = r#"sh -c 'printf "seen=%s\n" "${GATE_SEEN:-unset}"'"#;
    let compound = r#"sh -c 'printf "a=%s\n" "${GATE_SEEN:-unset}"' && sh -c 'printf "b=%s\n" "${GATE_SEEN:-unset}"'"#;
    let env_led = r#"FOO=bar sh -c 'printf "seen=%s foo=%s\n" "${GATE_SEEN:-unset}" "$FOO"'"#;
    let wrapper = r#"sh -c 'GATE_SEEN=1 exec "$0" "$@"'"#;
    let nesting = r#"sh -c '[ -z "$IN_LOCK" ] || exit 9; IN_LOCK=1 GATE_SEEN=1 exec "$0" "$@"'"#;
    let env_prefixed = format!("env GATE_SEEN=1 env GATE_SEEN=1 {simple}");
    let nesting_prefixed = format!("{nesting}  {simple}");
    let legs: [(&str, Option<&str>, &[&str]); 7] = [
        (
            simple,
            Some("env GATE_SEEN=1"),
            &["seen=1", "Ran: env GATE_SEEN=1 sh -c"],
        ),
        (
            &env_prefixed,
            Some("env GATE_SEEN=1"),
            &["seen=1", "Ran: env GATE_SEEN=1 sh -c"],
        ),
        (&nesting_prefixed, Some(nesting), &["seen=1"]),
        (compound, Some("env GATE_SEEN=1"), &["a=1", "b=1"]),
        (env_led, Some(wrapper), &["seen=1 foo=bar"]),
        (simple, Some(""), &["seen=unset", "Ran: sh -c"]),
        (simple, None, &["seen=unset", "Ran: sh -c"]),
    ];
    for (cmd, lock, expected) in legs {
        let lock_env: Vec<(&str, &str)> = lock
            .into_iter()
            .map(|v| ("LLM_AGENT_VAR_BUILD_LOCK", v))
            .collect();
        for script in &VERIFY_SCRIPTS {
            let mut envs = vec![(script.cmd_env, cmd)];
            envs.extend_from_slice(&lock_env);
            let out = run_script_json(script.rel, &dir.0, &state, &envs);
            assert_eq!(
                out[script.ok_key],
                Value::Bool(true),
                "{} under {lock:?}: {out}",
                script.rel
            );
            let output = str_field(&out, script.output_key);
            for needle in expected {
                assert!(
                    output.contains(needle),
                    "{} under {lock:?}: expected {needle} in {output}",
                    script.rel
                );
            }
        }
        let mut envs = vec![("FORMAT_CMD", cmd), ("LINT_CMD", cmd)];
        envs.extend_from_slice(&lock_env);
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &state,
            &envs,
        );
        assert_eq!(out["lint_ok"], Value::Bool(true), "under {lock:?}: {out}");
        for key in ["format_output", "lint_output"] {
            let output = str_field(&out, key);
            for needle in expected {
                assert!(
                    output.contains(needle),
                    "{key} under {lock:?}: expected {needle} in {output}"
                );
            }
        }
    }
}

/// A prefixed gate runs in a child shell; it must still fail the way the bare
/// gate does: the command's exit status reaches the verdict, and a pipeline
/// whose left side fails is a failure (`pipefail`), not a pass through `cat`.
/// The bare legs pin the other arm of run_gate to the same verdict. The
/// unbound-variable legs expand in the gate shell itself (a `sh -c '...'`
/// wrapper would hide the reference from `set -u`); the exit code differs
/// between the arms (1 bare, 127 prefixed), so only the verdict is pinned.
#[test]
fn verify_scripts_under_build_lock_keep_exit_status_and_pipefail() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-build-lock-fail");
    let state = project_state(&dir.0);
    let prefixed = Some("env GATE_SEEN=1");
    let unbound = r#"echo "$UNSET_GATE_VAR""#;
    let legs: [(Option<&str>, &str, Option<&str>); 6] = [
        (prefixed, "sh -c 'exit 7'", Some("Exit code: 7")),
        (prefixed, "sh -c 'exit 7' | cat", Some("Exit code: 7")),
        (None, "sh -c 'exit 7'", Some("Exit code: 7")),
        (None, "sh -c 'exit 7' | cat", Some("Exit code: 7")),
        (prefixed, unbound, None),
        (None, unbound, None),
    ];
    for (lock, cmd, exit_line) in legs {
        let lock_env: Vec<(&str, &str)> = lock
            .into_iter()
            .map(|v| ("LLM_AGENT_VAR_BUILD_LOCK", v))
            .collect();
        for script in &VERIFY_SCRIPTS {
            let mut envs = vec![(script.cmd_env, cmd)];
            envs.extend_from_slice(&lock_env);
            let out = run_script_json(script.rel, &dir.0, &state, &envs);
            assert_eq!(
                out[script.ok_key],
                Value::Bool(false),
                "{} running {cmd} under {lock:?}: {out}",
                script.rel
            );
            assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{}", script.rel);
            let output = str_field(&out, script.output_key);
            if let Some(needle) = exit_line {
                assert!(
                    output.contains(needle),
                    "{} running {cmd} under {lock:?}: {output}",
                    script.rel
                );
            }
        }
        let mut envs = vec![("FORMAT_CMD", cmd), ("LINT_CMD", cmd)];
        envs.extend_from_slice(&lock_env);
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &state,
            &envs,
        );
        assert_eq!(
            out["lint_ok"],
            Value::Bool(false),
            "running {cmd} under {lock:?}: {out}"
        );
        if let Some(needle) = exit_line {
            for key in ["format_output", "lint_output"] {
                let output = str_field(&out, key);
                assert!(
                    output.contains(needle),
                    "{key} running {cmd} under {lock:?}: {output}"
                );
            }
        }
    }
}

const INFRA_LINE: &str = "gatewrap: infra-failure no capacity within 600s";

/// A gate command that counts its runs in `counter` and, for its first
/// `infra_runs` runs, prints INFRA_LINE on stderr and exits `rc`, standing in
/// for a build_lock wrapper that could not run the gate. Later runs echo
/// `built` and exit 0.
fn infra_cmd(counter: &Path, rc: i32, infra_runs: usize) -> String {
    let c = counter.display();
    format!(
        "touch '{c}'; n=$(($(wc -l < '{c}'))); echo run >> '{c}'; \
         if [ \"$n\" -lt {infra_runs} ]; then echo '{INFRA_LINE}' >&2; exit {rc}; fi; echo built"
    )
}

fn runs(counter: &Path) -> usize {
    let count = fs::read_to_string(counter).map_or(0, |text| text.lines().count());
    let _ = fs::remove_file(counter);
    count
}

fn assert_infra_failure(label: &str, out: &Value, ok_key: &str, counter: &Path) {
    assert_eq!(out[ok_key], Value::Bool(false), "{label}: {out}");
    assert_eq!(str_field(out, "_next"), "end_failure", "{label}: {out}");
    let gate_error = str_field(out, "gate_error");
    assert!(
        gate_error.contains(&format!("INFRA FAILURE: {INFRA_LINE}"))
            || gate_error.contains(&format!("INFRA FAILURE (format): {INFRA_LINE}"))
            || gate_error.contains(&format!("INFRA FAILURE (lint): {INFRA_LINE}")),
        "{label}: {gate_error}"
    );
    assert!(
        gate_error.contains("This is not a red run; the gate wrapper could not run it"),
        "{label}: {gate_error}"
    );
    assert_eq!(
        runs(counter),
        2,
        "{label}: the gate must run exactly once more"
    );
}

/// A gate whose build_lock wrapper could not run it (exit 75 or 255 with an
/// `<wrapper>: infra-failure` line) produced no verdict: the gate runs it once
/// more and, still failing that way, ends the run with an INFRA FAILURE
/// gate_error instead of spending a fix attempt.
#[test]
fn verify_scripts_end_the_run_on_an_infra_failure_retried_once() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-infra");
    let state = project_state(&dir.0);
    let counter = dir.0.join("runs.txt");
    for rc in [75, 255] {
        let cmd = infra_cmd(&counter, rc, 99);
        for script in &VERIFY_SCRIPTS {
            let out = run_script_json(script.rel, &dir.0, &state, &[(script.cmd_env, &cmd)]);
            let label = format!("{} at exit {rc}", script.rel);
            assert_infra_failure(&label, &out, script.ok_key, &counter);
            assert!(
                str_field(&out, script.output_key)
                    .contains(&format!("INFRA FAILURE: {INFRA_LINE}")),
                "{label}: {out}"
            );
            if script.rel.starts_with("coder/") {
                let verdict_key = script.ok_key.replace("_ok", "_verdict");
                assert_eq!(
                    str_field(&out, &verdict_key),
                    format!("INFRA FAILURE: {INFRA_LINE}"),
                    "{label}"
                );
            }
        }
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &state,
            &[("LINT_CMD", &cmd)],
        );
        assert_infra_failure("verify_format_lint", &out, "lint_ok", &counter);
        let lint_marker = dir.0.join("lint-ran.txt");
        let lint_cmd = format!("echo lint >> '{}'", lint_marker.display());
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &state,
            &[("FORMAT_CMD", &cmd), ("LINT_CMD", &lint_cmd)],
        );
        assert_infra_failure("verify_format_lint format step", &out, "lint_ok", &counter);
        assert!(
            str_field(&out, "gate_error").contains("INFRA FAILURE (format)"),
            "{out}"
        );
        assert!(
            !lint_marker.exists(),
            "lint must not run after a format infra failure"
        );
    }
}

/// An infra failure that the one retry clears leaves the retry's own verdict.
#[test]
fn verify_scripts_take_the_retry_verdict_after_one_infra_failure() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-infra-retry");
    let state = project_state(&dir.0);
    let counter = dir.0.join("runs.txt");
    let cmd = infra_cmd(&counter, 75, 1);
    for script in &VERIFY_SCRIPTS {
        let out = run_script_json(script.rel, &dir.0, &state, &[(script.cmd_env, &cmd)]);
        assert_eq!(
            out[script.ok_key],
            Value::Bool(true),
            "{}: {out}",
            script.rel
        );
        assert_eq!(
            str_field(&out, "_next"),
            script.success_next,
            "{}",
            script.rel
        );
        assert!(out.get("gate_error").is_none(), "{}: {out}", script.rel);
        assert_eq!(runs(&counter), 2, "{}", script.rel);
    }
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &state,
        &[("LINT_CMD", &cmd)],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(runs(&counter), 2);

    let lint_marker = dir.0.join("lint-ran.txt");
    let lint_cmd = format!("echo lint >> '{}'", lint_marker.display());
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &state,
        &[("FORMAT_CMD", &cmd), ("LINT_CMD", &lint_cmd)],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "_next"), "verify_build", "{out}");
    assert!(out.get("gate_error").is_none(), "{out}");
    assert!(
        str_field(&out, "format_output").contains("Exit code: 0"),
        "{out}"
    );
    assert!(
        lint_marker.exists(),
        "lint must run once the format retry clears"
    );
    assert_eq!(runs(&counter), 2);
}

/// Only exit 75 or 255 together with the infra-failure line is an infra
/// failure. A red run, exit 75 or 255 alone, the line under another exit
/// code, or a bare `<wrapper>: infra-failure` line with nothing after it goes
/// to the fix loop as before, run once.
#[test]
fn verify_scripts_keep_red_runs_that_are_not_infra_failures() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-infra-red");
    let state = project_state(&dir.0);
    let counter = dir.0.join("runs.txt");
    let c = counter.display();
    let legs = [
        (
            format!("echo run >> '{c}'; echo 'test x ... FAILED'; exit 101"),
            101,
        ),
        (
            format!("echo run >> '{c}'; echo 'no capacity'; exit 75"),
            75,
        ),
        (format!("echo run >> '{c}'; exit 255"), 255),
        (
            format!("echo run >> '{c}'; echo '{INFRA_LINE}' >&2; exit 101"),
            101,
        ),
        (
            format!("echo run >> '{c}'; echo 'gatewrap: infra-failure' >&2; exit 75"),
            75,
        ),
    ];
    for (cmd, rc) in &legs {
        for script in &VERIFY_SCRIPTS {
            let out = run_script_json(script.rel, &dir.0, &state, &[(script.cmd_env, cmd)]);
            assert_eq!(
                out[script.ok_key],
                Value::Bool(false),
                "{}: {out}",
                script.rel
            );
            assert_eq!(
                str_field(&out, "_next"),
                "fix_loop_gate",
                "{}: {out}",
                script.rel
            );
            assert!(out.get("gate_error").is_none(), "{}: {out}", script.rel);
            assert!(
                str_field(&out, script.output_key).contains(&format!("Exit code: {rc}")),
                "{}: {out}",
                script.rel
            );
            assert_eq!(runs(&counter), 1, "{} running {cmd}", script.rel);
        }
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &state,
            &[("LINT_CMD", cmd)],
        );
        assert_eq!(str_field(&out, "_next"), "fix_loop_gate", "{out}");
        assert_eq!(runs(&counter), 1, "verify_format_lint running {cmd}");
    }
}

/// The retry of an infra failure gets only what is left of the deadline. A
/// first run that spends most of build_timeout / test_timeout before failing
/// leaves a retry that is killed at the original deadline (or skipped), so
/// the gate ends inside that deadline instead of waiting out a second full
/// window or the retry's own 30 s sleep.
#[cfg(unix)]
#[test]
fn coder_verify_retry_after_an_infra_failure_stays_inside_the_deadline() {
    if tools_missing() {
        return;
    }
    const TIMEOUT_SECS: u64 = 4;
    const SLACK_SECS: u64 = 3;
    let dir = fixture_dir("verify-infra-deadline");
    let state = project_state(&dir.0);
    let counter = dir.0.join("runs.txt");
    let c = counter.display();
    let cmd = format!(
        "touch '{c}'; n=$(($(wc -l < '{c}'))); echo run >> '{c}'; \
         if [ \"$n\" -eq 0 ]; then sleep 3; echo '{INFRA_LINE}' >&2; exit 75; fi; sleep 30"
    );
    let timeout = TIMEOUT_SECS.to_string();
    for (rel, cmd_env, timeout_env, ok_key, verdict_key) in [
        (
            "coder/scripts/verify_build.sh",
            "BUILD_CMD",
            "LLM_AGENT_VAR_BUILD_TIMEOUT",
            "build_ok",
            "build_verdict",
        ),
        (
            "coder/scripts/verify_tests.sh",
            "TEST_CMD",
            "LLM_AGENT_VAR_TEST_TIMEOUT",
            "tests_ok",
            "tests_verdict",
        ),
    ] {
        let started = std::time::Instant::now();
        let out = run_script_json(
            rel,
            &dir.0,
            &state,
            &[(cmd_env, &cmd), (timeout_env, &timeout)],
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(TIMEOUT_SECS + SLACK_SECS),
            "{rel}: took {elapsed:?} against a {TIMEOUT_SECS} s deadline: {out}"
        );
        assert_eq!(out[ok_key], Value::Bool(false), "{rel}: {out}");
        let verdict = str_field(&out, verdict_key);
        assert!(
            verdict.starts_with("INFRA FAILURE: ") || verdict.contains("TIMED OUT"),
            "{rel}: {verdict}"
        );
        let next = if verdict.contains("TIMED OUT") {
            "verify_build"
        } else {
            "end_failure"
        };
        assert_eq!(str_field(&out, "_next"), next, "{rel}: {out}");
        assert!(
            runs(&counter) <= 2,
            "{rel}: the gate may retry at most once"
        );
    }
}

/// Every graph that forwards or consumes `build_lock` declares it with an
/// empty default, so an unset variable renders as `''` and the gate runs bare.
/// The Sisyphus gauntlet template must ask for bare lane names in `Settled
/// lanes:` because build_items.py refuses verdict words and parentheticals,
/// and say the tokens are inert without `Re-review delta:`, which is how
/// build_items.py treats them.
#[test]
fn build_lock_is_declared_with_empty_default_and_settled_lanes_are_bare() {
    for rel in [
        "coder/graph.yaml",
        "step-runner/graph.yaml",
        "sisyphus/config.yaml",
        "architect/config.yaml",
        "review-gauntlet/graph.yaml",
        "adversary/graph.yaml",
    ] {
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(asset(rel)).unwrap()).unwrap();
        let variables = doc["variables"]
            .as_sequence()
            .unwrap_or_else(|| panic!("{rel}: variables"));
        let build_lock = variables
            .iter()
            .find(|v| v["name"].as_str() == Some("build_lock"))
            .unwrap_or_else(|| panic!("{rel}: no build_lock variable"));
        assert_eq!(
            build_lock["default"],
            serde_yaml::Value::from(""),
            "{rel}: build_lock default"
        );
    }

    let sisyphus = fs::read_to_string(asset("sisyphus/instructions.md")).unwrap();
    let settled = sisyphus
        .lines()
        .find(|l| l.starts_with("Settled lanes:"))
        .expect("sisyphus gauntlet template has a `Settled lanes:` placeholder");
    assert!(settled.contains("bare lane names"), "{settled}");
    assert!(
        sisyphus
            .contains("omit on the first round (ignored unless `Re-review delta:` is also given)>"),
        "the Settled lanes placeholder must say the tokens are inert without a delta"
    );
}

fn declared_variables(rel: &str) -> Vec<serde_yaml::Value> {
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset(rel)).unwrap()).unwrap();
    doc["variables"]
        .as_sequence()
        .unwrap_or_else(|| panic!("{rel}: variables"))
        .clone()
}

fn declared<'a>(
    variables: &'a [serde_yaml::Value],
    rel: &str,
    name: &str,
) -> &'a serde_yaml::Value {
    variables
        .iter()
        .find(|v| v["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("{rel}: no {name} variable"))
}

/// The architect's `task_granularity` and the Sisyphus `review_cadence` are a
/// pair: micro granularity spawns Sisyphus with `review_cadence: batch`
/// beside `build_lock`, so both configs declare both halves with their
/// standalone defaults, and the architect's forward literal names a variable
/// Sisyphus actually declares.
#[test]
fn micro_granularity_and_batch_cadence_are_declared_as_a_pair() {
    let architect = declared_variables("architect/config.yaml");
    assert_eq!(
        declared(&architect, "architect/config.yaml", "task_granularity")["default"],
        serde_yaml::Value::from("standard")
    );
    declared(&architect, "architect/config.yaml", "build_lock");

    let sisyphus = declared_variables("sisyphus/config.yaml");
    assert_eq!(
        declared(&sisyphus, "sisyphus/config.yaml", "review_cadence")["default"],
        serde_yaml::Value::from("task")
    );
    declared(&sisyphus, "sisyphus/config.yaml", "build_lock");

    let forwarded = r#""review_cadence": "batch""#;
    let instructions = fs::read_to_string(asset("architect/instructions.md")).unwrap();
    assert!(
        instructions.contains(forwarded),
        "architect/instructions.md must forward {forwarded}"
    );
    let forwarded_name = forwarded.split('"').nth(1).unwrap();
    declared(&sisyphus, "sisyphus/config.yaml", forwarded_name);
}

/// Rendering the Sisyphus instructions under `review_cadence=batch` drops the
/// gauntlet section and keeps the batch section, with its refusal to run
/// batch cadence without a parent; the `debris-exempt` rule the batch section
/// leans on lives outside both blocks, so either cadence renders it.
#[test]
fn sisyphus_cadence_blocks_render_exclusively_and_share_the_debris_rule() {
    if tools_missing() {
        return;
    }
    let hoisted = "a `Debris exemptions:` heading (`<file:line> -- <reason>`)";
    let standalone_stop = "If a user started you directly (no parent), STOP before any coder work and tell the user that";
    let script = format!(
        "source '{}'; render_instructions '{}'",
        asset(".shared/utils.sh").display(),
        asset("sisyphus/instructions.md").display()
    );
    for (cadence, present, absent) in [
        (
            "batch",
            "### Review cadence: batch",
            "### The review gauntlet",
        ),
        (
            "task",
            "### The review gauntlet",
            "### Review cadence: batch",
        ),
    ] {
        let (code, stdout, stderr) = run(bash()
            .arg("-c")
            .arg(&script)
            .env("LLM_AGENT_VAR_REVIEW_CADENCE", cadence)
            .output()
            .expect("spawn bash"));
        assert_eq!(code, 0, "render under {cadence}: {stderr}");
        assert!(stdout.contains(present), "{cadence}: missing {present:?}");
        assert!(!stdout.contains(absent), "{cadence}: leaked {absent:?}");
        assert!(stdout.contains(hoisted), "{cadence}: missing {hoisted:?}");
        assert_eq!(
            stdout.contains(standalone_stop),
            cadence == "batch",
            "{cadence}: the standalone STOP sentence belongs to the batch block only"
        );
    }
}

/// The gauntlet hands `build_lock` to the adversary lane through `inputs:`
/// (the same structured channel as `verification_commands`, `carried_failures`,
/// `baseline_floor` and `debris_exclude`, the last so the adversary's debris
/// lint leaves out
/// what the gauntlet's own debris lane leaves out), and every
/// spawn template that forwards the variable spells it the same way, so an
/// empty value travels too rather than being dropped by a conditional.
#[test]
fn build_lock_forwarding_is_unconditional_in_templates_and_gauntlet_inputs() {
    let gauntlet: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("review-gauntlet/graph.yaml")).unwrap())
            .unwrap();
    let inputs = &gauntlet["nodes"]["run_adversary"]["inputs"];
    assert_eq!(
        inputs["verification_commands"],
        serde_yaml::Value::from("{{verification_commands}}")
    );
    assert_eq!(
        inputs["build_lock"],
        serde_yaml::Value::from("{{build_lock}}")
    );
    assert_eq!(
        inputs["debris_exclude"],
        serde_yaml::Value::from("{{debris_exclude}}"),
        "the adversary lane must lint with the same debris_exclude as the gauntlet's debris lane"
    );
    assert_eq!(
        inputs["carried_failures"],
        serde_yaml::Value::from("{{carried_failures}}"),
        "the adversary lane must match red runs against the gauntlet's carried_failures"
    );
    assert_eq!(
        inputs["baseline_floor"],
        serde_yaml::Value::from("{{baseline_floor}}"),
        "the adversary lane must judge a finalize record's floor against the gauntlet's own"
    );
    let adversary: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("adversary/graph.yaml")).unwrap()).unwrap();
    assert!(
        adversary["variables"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|v| v["name"].as_str() == Some("baseline_floor")),
        "the adversary graph must declare the baseline_floor the gauntlet forwards"
    );

    let forwarded = r#""build_lock": "{{build_lock}}""#;
    for rel in ["sisyphus/instructions.md", "architect/instructions.md"] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        let count = doc.matches(forwarded).count();
        assert_eq!(
            count, 4,
            "{rel}: {forwarded} appears {count} times, expected exactly 4"
        );
        assert!(
            !doc.contains("When `{{build_lock}}` is non-empty"),
            "{rel}: build_lock forwarding must not be conditional"
        );
    }
}

/// The tool-shaped build/test runners share the gate helper with the script
/// nodes, so a `build_lock` prefix covers them as well.
#[test]
fn tools_sh_build_and_test_runners_go_through_run_gate() {
    for rel in ["coder/tools.sh", "sisyphus/tools.sh"] {
        let script = fs::read_to_string(asset(rel)).unwrap();
        for var in ["build_cmd", "test_cmd"] {
            assert!(
                !script.contains(&format!("eval \"${{{var}}}\"")),
                "{rel}: {var} must not be eval'd directly"
            );
            assert!(
                script.contains(&format!("run_gate \"${{{var}}}\"")),
                "{rel}: {var} must run through run_gate"
            );
            assert!(
                script.contains(&format!("Running: $(gate_ran \"${{{var}}}\")")),
                "{rel}: the Running: line for {var} must name the effective command"
            );
        }
    }
}

/// The prose that tells a caller how long a lock wait may take quotes the
/// gate nodes' timeouts; this reads the figures from the graphs so the two
/// cannot drift apart silently.
#[test]
fn build_lock_prose_quotes_the_gate_node_timeouts() {
    let cases: [(&str, &str, &[&str]); 2] = [
        (
            "coder/graph.yaml",
            "coder/README.md",
            &["verify_build", "verify_tests"],
        ),
        (
            "step-runner/graph.yaml",
            "step-runner/README.md",
            &["verify_format_lint", "verify_build", "verify_tests"],
        ),
    ];
    for (graph_rel, readme_rel, nodes) in cases {
        let graph: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(asset(graph_rel)).unwrap()).unwrap();
        let description = graph["variables"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|v| v["name"].as_str() == Some("build_lock"))
            .and_then(|v| v["description"].as_str())
            .unwrap_or_else(|| panic!("{graph_rel}: build_lock description"));
        let readme = fs::read_to_string(asset(readme_rel)).unwrap();
        for node in nodes {
            let timeout = graph["nodes"][node]["timeout"]
                .as_u64()
                .unwrap_or_else(|| panic!("{graph_rel}: nodes.{node}.timeout"));
            let figure = format!("{timeout} s");
            assert!(
                description.contains(&figure),
                "{graph_rel}: build_lock description must quote {figure} for {node}"
            );
            assert!(
                readme.contains(&figure),
                "{readme_rel}: must quote {figure} for {node}"
            );
        }
    }
}

/// Every `flock -w <secs>` figure in the build_lock prose is less than the
/// shortest coder or step-runner gate timeout, so a caller who copies the
/// example gets a wait that gives up before the node is killed. The READMEs
/// that show the invocation form and the gauntlet/adversary prose must each
/// carry an example; the latter four show the canonical one.
#[test]
fn build_lock_prose_flock_waits_fit_under_the_shortest_gate_timeout() {
    fn flock_wait_seconds(doc: &str) -> Vec<u64> {
        doc.split("flock -w ")
            .skip(1)
            .filter_map(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .collect()
    }
    let gates: [(&str, &[&str]); 2] = [
        ("coder/graph.yaml", &["verify_build", "verify_tests"]),
        (
            "step-runner/graph.yaml",
            &["verify_format_lint", "verify_build", "verify_tests"],
        ),
    ];
    let shortest = gates
        .iter()
        .flat_map(|(graph_rel, nodes)| {
            let graph: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(asset(graph_rel)).unwrap()).unwrap();
            nodes
                .iter()
                .map(|node| {
                    graph["nodes"][node]["timeout"]
                        .as_u64()
                        .unwrap_or_else(|| panic!("{graph_rel}: nodes.{node}.timeout"))
                })
                .collect::<Vec<_>>()
        })
        .min()
        .unwrap();
    let must_show_one = [
        "coder/README.md",
        "step-runner/README.md",
        "adversary/graph.yaml",
        "adversary/scripts/run_checks.py",
        "review-gauntlet/graph.yaml",
        "review-gauntlet/README.md",
    ];
    let canonical_example = "flock -w 240 /path/to/lock";
    let must_show_canonical = [
        "adversary/graph.yaml",
        "adversary/scripts/run_checks.py",
        "review-gauntlet/graph.yaml",
        "review-gauntlet/README.md",
    ];
    for rel in [
        "adversary/graph.yaml",
        "adversary/scripts/run_checks.py",
        "adversary/README.md",
        "review-gauntlet/graph.yaml",
        "review-gauntlet/README.md",
        "coder/graph.yaml",
        "coder/README.md",
        "step-runner/graph.yaml",
        "step-runner/README.md",
        "sisyphus/config.yaml",
        "architect/config.yaml",
        "architect/README.md",
    ] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        let waits = flock_wait_seconds(&doc);
        if must_show_one.contains(&rel) {
            assert!(
                !waits.is_empty(),
                "{rel}: must show a `flock -w <secs>` example"
            );
        }
        if must_show_canonical.contains(&rel) {
            assert!(
                doc.contains(canonical_example),
                "{rel}: must show the canonical example {canonical_example:?}"
            );
        }
        for wait in waits {
            assert!(
                wait < shortest,
                "{rel}: flock -w {wait} is not below the shortest gate timeout {shortest}"
            );
        }
    }
}

/// Where a caller learns about `build_lock`: the adversary and gauntlet
/// READMEs introduce it beside `verification_commands` (the variable it
/// travels with), and the architect README lists it in the variables table.
#[test]
fn build_lock_is_documented_beside_verification_commands() {
    for rel in ["adversary/README.md", "review-gauntlet/README.md"] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        let paragraph = doc
            .split("\n\n")
            .find(|p| p.contains("`build_lock`"))
            .unwrap_or_else(|| panic!("{rel}: no `build_lock` mention"));
        assert!(
            paragraph.contains("`verification_commands`"),
            "{rel}: `build_lock` must be introduced next to `verification_commands`"
        );
    }
    let architect = fs::read_to_string(asset("architect/README.md")).unwrap();
    assert!(
        architect.contains("| `build_lock` |"),
        "architect/README.md: variables table needs a build_lock row"
    );
    let row = architect
        .lines()
        .find(|l| l.starts_with("| `build_lock` |"))
        .unwrap();
    assert!(
        row.contains("double quotes"),
        "architect/README.md: build_lock row must state the JSON-quoting constraint"
    );
}

/// The graph descriptions and READMEs for the coder and step-runner are
/// twins: each must warn that the prefix is re-parsed by the shell and that
/// a timed-out gate can leave an orphan lock wait behind. The step-runner
/// README shows the invocation form, and the orchestrator configs state the
/// JSON-quoting constraint their `--variables` hop imposes.
#[test]
fn build_lock_prose_twins_carry_the_same_warnings() {
    for rel in [
        "coder/graph.yaml",
        "coder/README.md",
        "step-runner/graph.yaml",
        "step-runner/README.md",
    ] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        for needle in [
            "re-parsed",
            "running later unobserved",
            "flock '/tmp/my lock'",
        ] {
            assert!(doc.contains(needle), "{rel}: missing {needle:?}");
        }
        assert!(
            !doc.contains(r#"flock "/tmp/my lock""#),
            "{rel}: path examples must use single quotes"
        );
    }
    let step_runner = fs::read_to_string(asset("step-runner/README.md")).unwrap();
    assert!(step_runner.contains("--agent-variable build_lock"));
    assert!(
        step_runner.contains("spawned coder's own gates inherit the prefix"),
        "step-runner/README.md: must say the spawned coder's gates inherit the prefix"
    );

    // The inner-shell caveat is spelled in the helper and both READMEs.
    let exported_only = "sees only exported variables";
    for rel in [
        ".shared/utils.sh",
        "coder/README.md",
        "step-runner/README.md",
    ] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        assert!(
            doc.contains(exported_only),
            "{rel}: missing {exported_only:?}"
        );
    }

    // pipefail and the POSIX limit of the prefixed arm, stated at both
    // places a caller reads about run_checks.
    for rel in ["adversary/scripts/run_checks.py", "adversary/README.md"] {
        let doc = fs::read_to_string(asset(rel)).unwrap();
        for needle in ["pipefail applies only", "POSIX-only"] {
            assert!(doc.contains(needle), "{rel}: missing {needle:?}");
        }
    }

    for rel in ["sisyphus/config.yaml", "architect/config.yaml"] {
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(asset(rel)).unwrap()).unwrap();
        let description = doc["variables"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|v| v["name"].as_str() == Some("build_lock"))
            .and_then(|v| v["description"].as_str())
            .unwrap_or_else(|| panic!("{rel}: build_lock description"));
        assert!(
            description.contains("double quotes"),
            "{rel}: build_lock description must state the JSON-quoting constraint"
        );
        assert!(
            description.contains("review-gauntlet/adversary verification runs"),
            "{rel}: build_lock description must name the review lanes' verification runs"
        );
    }
    let architect = fs::read_to_string(asset("architect/README.md")).unwrap();
    assert!(
        architect.contains("review-gauntlet/adversary verification runs"),
        "architect/README.md: build_lock row must name the same reach as the config twins"
    );
}

/// The engineer's three surfaces agree: the README usage block spawns it
/// with `--agent-variable` (never the orchestrators' `--variables` hop), the
/// config grants `fs_cat.sh`, and every fs tool the instructions call "your
/// own" is a granted global tool.
#[test]
fn engineer_agent_surface_is_consistent() {
    let readme = fs::read_to_string(asset("engineer/README.md")).unwrap();
    let usage = readme
        .split("## Usage")
        .nth(1)
        .and_then(|rest| rest.split("```").nth(1))
        .expect("engineer/README.md: fenced block under ## Usage");
    for needle in [
        "--agent-variable project_dir",
        "--agent-variable reference_root",
    ] {
        assert!(
            usage.contains(needle),
            "engineer/README.md usage: missing {needle:?}"
        );
    }
    for stale in ["--variable ", "--variables"] {
        assert!(
            !readme.contains(stale),
            "engineer/README.md: {stale:?} is the orchestrators' flag, not a config agent's"
        );
    }

    let doc: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("engineer/config.yaml")).unwrap()).unwrap();
    let global_tools: Vec<String> = doc["global_tools"]
        .as_sequence()
        .expect("engineer/config.yaml: global_tools")
        .iter()
        .map(|t| {
            t.as_str()
                .expect("global_tools entry is a string")
                .to_string()
        })
        .collect();
    assert!(
        global_tools.iter().any(|t| t == "fs_cat.sh"),
        "engineer/config.yaml: global_tools must grant fs_cat.sh: {global_tools:?}"
    );

    let instructions = fs::read_to_string(asset("engineer/instructions.md")).unwrap();
    // Indented lines continue the list item above them, so the tool list
    // reads the same whichever name the line wrap lands on.
    let mut unwrapped = String::with_capacity(instructions.len());
    for line in instructions.lines() {
        if line.starts_with(' ') {
            unwrapped.push_str(line.trim_start());
        } else {
            unwrapped.push('\n');
            unwrapped.push_str(line);
        }
    }
    let lead = "own fs tools (";
    let listed = unwrapped
        .split_once(lead)
        .and_then(|(_, rest)| rest.split_once(" - "))
        .map(|(names, _)| names)
        .unwrap_or_else(|| panic!("engineer/instructions.md: no `{lead}<a/b/c> - ...` sentence"));
    let names: Vec<&str> = listed.split('/').collect();
    assert!(
        names.len() >= 2,
        "engineer/instructions.md: own fs tools list {listed:?}"
    );
    for name in names {
        let tool = format!("{name}.sh");
        assert!(
            global_tools.contains(&tool),
            "engineer/instructions.md names {name} as an own fs tool but config.yaml does not grant {tool}: {global_tools:?}"
        );
    }
}

#[test]
fn sisyphus_config_grants_fs_cat() {
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("sisyphus/config.yaml")).unwrap()).unwrap();
    let global_tools: Vec<&str> = doc["global_tools"]
        .as_sequence()
        .expect("sisyphus/config.yaml: global_tools")
        .iter()
        .map(|t| t.as_str().expect("global_tools entry is a string"))
        .collect();
    assert!(
        global_tools.contains(&"fs_cat.sh"),
        "sisyphus/config.yaml: global_tools must grant fs_cat.sh: {global_tools:?}"
    );
}

/// engineer/instructions.md as a session sees it: the shell render resolves
/// the `when:` blocks from LLM_AGENT_VAR_*, then the engine replaces each
/// `{{name}}` with the variable's value. Returns both stages.
fn render_engineer(vars: &[(&str, &str)]) -> (String, String) {
    let script = format!(
        "source '{}'; render_instructions '{}'",
        asset(".shared/utils.sh").display(),
        asset("engineer/instructions.md").display()
    );
    let mut cmd = bash();
    cmd.arg("-c").arg(&script);
    for name in ["project_dir", "reference_root", "chat_agent_for"] {
        cmd.env_remove(format!("LLM_AGENT_VAR_{}", name.to_uppercase()));
    }
    for (name, value) in vars {
        cmd.env(format!("LLM_AGENT_VAR_{}", name.to_uppercase()), value);
    }
    let (code, rendered, stderr) = run(cmd.output().expect("spawn bash"));
    assert_eq!(code, 0, "render engineer/instructions.md: {stderr}");
    let mut text = rendered.clone();
    for (name, value) in vars {
        text = text.replace(&format!("{{{{{name}}}}}"), value);
    }
    (rendered, text)
}

#[test]
fn engineer_instructions_render_reference_root_project_dir_and_handoff_path() {
    if tools_missing() {
        return;
    }
    let bullet = "Cross-repo questions are first-class";

    let (rendered, text) = render_engineer(&[
        ("project_dir", "/work/repo"),
        ("reference_root", ""),
        ("chat_agent_for", ""),
    ]);
    assert!(
        !rendered.lines().any(|l| l.contains(bullet)),
        "an empty reference_root must drop the cross-repo bullet:\n{rendered}"
    );
    assert!(
        !rendered.contains("{{reference_root}}"),
        "an empty reference_root must leave no placeholder to substitute:\n{rendered}"
    );
    assert!(
        text.contains("The primary repository for this conversation is /work/repo;"),
        "project_dir not substituted:\n{text}"
    );
    assert!(
        text.contains("plans/engineer-handoffs/<slug>.md"),
        "standalone render must name the engineer handoff path:\n{text}"
    );
    assert!(
        !text.contains("plans/handoffs/<slug>.md"),
        "plans/handoffs/ holds phased-plan step handoffs, not engineer ones:\n{text}"
    );

    let (rendered, text) = render_engineer(&[
        ("project_dir", "/work/repo"),
        ("reference_root", "/srv/repos"),
        ("chat_agent_for", ""),
    ]);
    assert!(
        rendered.contains(bullet),
        "a set reference_root must keep the cross-repo bullet:\n{rendered}"
    );
    assert!(
        text.contains("sibling repos live under\n  /srv/repos"),
        "reference_root not substituted into the bullet:\n{text}"
    );
}

/// Every render of the engineer hands work to the shipped architect and
/// sisyphus by path: no render names another orchestrator or relies on a run
/// picking a handoff up, parking on a discussion, or re-sealing on its own.
#[test]
fn engineer_renders_name_only_the_shipped_vehicles() {
    if tools_missing() {
        return;
    }
    for chat_agent_for in ["", "architect", "sisyphus"] {
        let (_, text) = render_engineer(&[
            ("project_dir", "/work/repo"),
            ("reference_root", ""),
            ("chat_agent_for", chat_agent_for),
        ]);
        for stale in [
            "-next",
            "candidate",
            "status: consumed",
            "continue:",
            "go ahead",
            "re-seal",
            "amend path",
        ] {
            assert!(
                !text.contains(stale),
                "engineer render (chat_agent_for={chat_agent_for:?}) names {stale:?}:\n{text}"
            );
        }
        assert!(
            text.contains("plans/engineer-handoffs/<slug>.md"),
            "engineer render (chat_agent_for={chat_agent_for:?}) lost the handoff path:\n{text}"
        );
    }
}

/// run_checks.py wraps each declared command in the `build_lock` prefix and
/// records the prefix as `under`; without one (absent or empty) the record is
/// unchanged. A failing command's exit status survives the wrapper. The
/// prefix is read from state only, so an inherited LLM_AGENT_VAR_BUILD_LOCK
/// must not leak into a bare run. A present non-string value is a declaration
/// error: nothing runs and the record is the PIPELINE-FAULT marker.
#[cfg(unix)]
#[test]
fn adversary_run_checks_runs_declared_commands_under_build_lock() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("run-checks-build-lock");
    let script = asset("adversary/scripts/run_checks.py");
    let declared = r#"["sh -c 'printf seen=%s \"${GATE_SEEN:-unset}\"'", "sh -c 'exit 3'"]"#;
    let declared_cmds = serde_json::from_str::<Vec<String>>(declared).unwrap();
    let legs: [(Option<&str>, &str); 3] = [
        (Some("env GATE_SEEN=1"), "seen=1"),
        (Some(""), "seen=unset"),
        (None, "seen=unset"),
    ];
    for (lock, expected) in legs {
        let mut state = serde_json::json!({
            "project_dir": dir.0.to_string_lossy(),
            "verification_commands": declared,
        });
        if let Some(prefix) = lock {
            state["build_lock"] = Value::String(prefix.to_string());
        }
        let state_file = dir.0.join(format!(
            "state-{}.json",
            lock.map_or("absent", |p| if p.is_empty() { "empty" } else { "set" })
        ));
        fs::write(&state_file, state.to_string()).unwrap();
        let out = isolated_cache(&mut Command::new("python3"))
            .arg(&script)
            .env("GRAPH_STATE_FILE", &state_file)
            .env("ADVERSARY_STACK_LOCK_PATH", dir.0.join("stack.lock"))
            .env_remove("GRAPH_STATE")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("LLM_AGENT_VAR_BUILD_LOCK", "env GATE_SEEN=leaked")
            .output()
            .expect("spawn python3");
        let (code, stdout, stderr) = run(out);
        assert_eq!(
            code, 0,
            "run_checks.py under {lock:?}\nstdout: {stdout}\nstderr: {stderr}"
        );
        let out: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}\nstderr: {stderr}"));
        let results = out["exec_results"]
            .as_array()
            .unwrap_or_else(|| panic!("exec_results must be a record list: {out}"));
        assert_eq!(results.len(), declared_cmds.len(), "{out}");
        for (record, declared_cmd) in results.iter().zip(&declared_cmds) {
            assert_eq!(
                record["cmd"].as_str(),
                Some(declared_cmd.as_str()),
                "{record}"
            );
            match lock {
                Some(prefix) if !prefix.is_empty() => {
                    assert_eq!(record["under"], Value::String(prefix.to_string()))
                }
                _ => assert!(
                    record.get("under").is_none(),
                    "a bare run must not carry `under`: {record}"
                ),
            }
        }
        let (seen, failing) = (&results[0], &results[1]);
        assert_eq!(seen["exit"], 0, "{seen}");
        assert_eq!(str_field(seen, "tail"), expected, "{seen}");
        assert_eq!(failing["exit"], 3, "{failing}");
    }

    let state = serde_json::json!({
        "project_dir": dir.0.to_string_lossy(),
        "verification_commands": declared,
        "build_lock": 7,
    });
    let state_file = dir.0.join("state-non-string.json");
    fs::write(&state_file, state.to_string()).unwrap();
    let out = isolated_cache(&mut Command::new("python3"))
        .arg(&script)
        .env("GRAPH_STATE_FILE", &state_file)
        .env("ADVERSARY_STACK_LOCK_PATH", dir.0.join("stack.lock"))
        .env_remove("GRAPH_STATE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    let (code, stdout, stderr) = run(out);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}\nstderr: {stderr}"));
    let marker = str_field(&out, "exec_results");
    assert!(
        marker.starts_with("PIPELINE-FAULT: build_lock declaration invalid"),
        "a non-string build_lock must fail closed, not run bare: {out}"
    );
    assert!(marker.contains("got int"), "{marker}");
    assert_eq!(out["pipeline_faults"], serde_json::json!([marker]));
}

/// verdict.py names the prefix a verification command ran under, so a reader
/// of the report can tell a locked run from a bare one; a record without
/// `under` renders as before.
#[cfg(unix)]
#[test]
fn adversary_verdict_names_the_prefix_a_verification_run_was_under() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("verdict-under");
    let state = serde_json::json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "tests pass", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [
            {"cmd": "cargo test", "exit": 0, "duration_s": 1.5, "tail": "",
             "under": "flock -w 240 /tmp/lock"},
            {"cmd": "cargo build", "exit": 0, "duration_s": 0.5, "tail": ""}
        ]
    });
    let state_file = dir.0.join("state.json");
    fs::write(&state_file, state.to_string()).unwrap();
    let out = Command::new("python3")
        .arg(asset("adversary/scripts/verdict.py"))
        .env("GRAPH_STATE_FILE", &state_file)
        .env("ADVERSARY_STACK_LOCK_PATH", dir.0.join("stack.lock"))
        .env_remove("GRAPH_STATE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    let (code, stdout, stderr) = run(out);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}\nstderr: {stderr}"));
    let report = str_field(&out, "adv_report");
    let run_line = |cmd: &str| {
        report
            .lines()
            .find(|l| l.contains(&format!("`{cmd}`")))
            .unwrap_or_else(|| panic!("no run line for {cmd}: {report}"))
    };
    assert!(
        run_line("cargo test").ends_with("1.5s (under: flock -w 240 /tmp/lock)"),
        "{report}"
    );
    assert!(
        run_line("cargo build").ends_with("0.5s"),
        "a bare record must not gain an `under` suffix: {report}"
    );
}

/// A plan with two complete tasks and one pending task; the first complete
/// task's log holds `completed` SHAs and the ledger block `log` under its
/// entry, the second names the plan without its `.md` (the spelling most task
/// files in this repo use) and has no ledger lines.
#[cfg(unix)]
fn pr_body_fixture(label: &str, log: &str) -> TempDirGuard {
    let dir = fixture_dir(label);
    fs::write(
        dir.0.join("PLAN-x.md"),
        "---\nrigor: prototype\n---\n# Plan\n",
    )
    .unwrap();
    fs::write(dir.0.join("summary.md"), "Summary prose.\n").unwrap();
    let done = dir.0.join("tasks/TASK-1-a");
    let pending = dir.0.join("tasks/TASK-2-b");
    fs::create_dir_all(&done).unwrap();
    fs::create_dir_all(&pending).unwrap();
    fs::write(
        done.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: complete\ntitle: \"A\"\n---\n",
    )
    .unwrap();
    fs::write(
        done.join("log.md"),
        format!("## 2026-10-27 - completed\nCommits abc1234, deadbee1 on feat/x.\n\n{log}"),
    )
    .unwrap();
    fs::write(
        pending.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: pending\ntitle: \"B\"\n---\n",
    )
    .unwrap();
    let bare = dir.0.join("tasks/TASK-3-c");
    fs::create_dir_all(&bare).unwrap();
    fs::write(
        bare.join("index.md"),
        "---\nplan: PLAN-x\nstatus: complete\ntitle: \"C\"\n---\n",
    )
    .unwrap();
    fs::write(
        bare.join("log.md"),
        "## 2026-10-27 - completed\nCommit 0123abc on feat/x.\n",
    )
    .unwrap();
    // A suffixed id (the split-task convention): keeps its letter in the
    // checklist and as a `--tasks` key.
    let suffixed = dir.0.join("tasks/TASK-4a-d");
    fs::create_dir_all(&suffixed).unwrap();
    fs::write(
        suffixed.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: complete\ntitle: \"D\"\n---\n",
    )
    .unwrap();
    fs::write(
        suffixed.join("log.md"),
        "## 2026-10-27 - completed\nCommit 4567abc on feat/x.\n",
    )
    .unwrap();
    dir
}

#[cfg(unix)]
fn assemble_pr_body_with(
    dir: &Path,
    plan: &str,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    run(Command::new("python3")
        .arg(asset("architect/assemble_pr_body.py"))
        .arg("--plan")
        .arg(dir.join(plan))
        .arg("--tasks-dir")
        .arg(dir.join("tasks"))
        .arg("--summary-file")
        .arg(dir.join("summary.md"))
        .arg("--followups")
        .args(extra_args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .envs(envs.iter().copied())
        .output()
        .expect("spawn python3"))
}

#[cfg(unix)]
fn assemble_pr_body_with_env(dir: &Path, envs: &[(&str, &str)]) -> (i32, String, String) {
    assemble_pr_body_with(dir, "PLAN-x.md", &[], envs)
}

#[cfg(unix)]
fn assemble_pr_body(dir: &Path) -> (i32, String, String) {
    assemble_pr_body_with_env(dir, &[])
}

/// assemble_pr_body.py reads a tag line together with the block under it
/// (bullets up to a blank line, heading, column-0 prose, or next entry tag),
/// one entry per bullet with an indented wrap joined onto its bullet, and a
/// `(deferred by quality bar)` qualifier never cuts an entry short; a wrapped
/// prose paragraph after a mid-line tag is not a run of entries; a tag line
/// with nothing on it or under it is a NOTE, not a silent `None.`. A task
/// whose `plan:` omits the `.md` belongs to the plan all the same.
#[cfg(unix)]
#[test]
fn assemble_pr_body_reads_ledger_blocks_whole() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture(
        "assemble-pr-body",
        "Follow-ups:\n\
         - first item (deferred by quality bar)\n\
         - second item (deferred by quality bar) and third item\n  \
           (deferred by quality bar)\n\
         rejected-finding: finding one - evidence src/x.rs:3\n\n\
         Some narrative. rejected-finding: finding two - evidence src/y.rs:9\n\
         which continues the narrative and is not a finding.\n\n",
    );
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("**Quality bar:** prototype"), "{stdout}");
    assert!(stdout.contains("## Tasks\n- [x] TASK-1 - A ("), "{stdout}");
    assert!(
        stdout.contains("`abc1234`") && stdout.contains("`deadbee1`"),
        "{stdout}"
    );
    assert!(!stdout.contains("TASK-2"), "{stdout}");
    assert!(
        stdout.contains("\n- [x] TASK-3 - C (`0123abc`)"),
        "a task whose `plan:` has no `.md` must still be listed: {stdout}"
    );
    assert!(!stderr.contains("checklist left empty"), "{stderr}");
    let decisions: Vec<&str> = stdout
        .lines()
        .skip_while(|l| *l != "## Review decisions")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .collect();
    assert_eq!(
        decisions,
        [
            "- (TASK-1) finding one - evidence src/x.rs:3",
            "- (TASK-1) finding two - evidence src/y.rs:9",
        ],
        "{stdout}"
    );
    assert!(!stdout.contains("continues the narrative"), "{stdout}");
    let followups: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("- [ ] (TASK-1) "))
        .collect();
    assert_eq!(
        followups,
        [
            "- [ ] (TASK-1) first item (deferred by quality bar)",
            "- [ ] (TASK-1) second item (deferred by quality bar) and third item (deferred by quality bar)",
        ],
        "{stdout}"
    );
    assert!(
        stderr.contains("NOTE") && stderr.contains("TASK-2-b (status: pending)"),
        "{stderr}"
    );

    let dir = pr_body_fixture("assemble-pr-body-empty-tag", "Follow-ups:\n");
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("## Follow-up / manual actions\nNone.\n"),
        "{stdout}"
    );
    assert!(
        stderr.contains("NOTE TASK-1: Follow-ups: tag with nothing under it"),
        "{stderr}"
    );
}

/// A retrospective decline written as a bullet right under a `Follow-ups:`
/// block ends that block, so it never turns into a follow-up task.
#[cfg(unix)]
#[test]
fn assemble_pr_body_ends_a_follow_ups_block_at_a_retro_decline() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture(
        "assemble-pr-body-retro-decline",
        "Follow-ups:\n\
         - kept item\n\
         - retro-declined: merge the two parsers -- they diverge on purpose\n\n",
    );
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let followups: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("- [ ] (TASK-1) "))
        .collect();
    assert_eq!(followups, ["- [ ] (TASK-1) kept item"], "{stdout}");
}

/// A complete task whose index.md has no `plan:` or no `status:` field is
/// listed in the body and named in a NOTE with the missing field, the same
/// sentence the ledger tool prints, so the leniency is visible on both
/// consumers and neither can drift from the other.
#[cfg(unix)]
#[test]
fn assemble_pr_body_lists_a_field_less_task_and_names_it() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture("assemble-pr-body-fieldless", "Follow-ups:\n- first item\n");
    for (name, front) in [
        ("TASK-6-f", "---\ntitle: \"F\"\n---\n"),
        ("TASK-7-g", "---\nplan: PLAN-x.md\ntitle: \"G\"\n---\n"),
        ("TASK-8-h", "---\nstatus: complete\ntitle: \"H\"\n---\n"),
    ] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("index.md"), front).unwrap();
        fs::write(
            task.join("log.md"),
            "## 2026-10-27 - completed\nCommit 89abcde on feat/x.\n",
        )
        .unwrap();
    }
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    for (name, id, title, fields) in [
        ("TASK-6-f", "TASK-6", "F", "plan:/status:"),
        ("TASK-7-g", "TASK-7", "G", "status:"),
        ("TASK-8-h", "TASK-8", "H", "plan:"),
    ] {
        assert!(
            stdout.contains(&format!("\n- [x] {id} - {title} (`89abcde`)")),
            "{name}: a field-less complete task is listed: {stdout}"
        );
        assert!(
            stderr.contains(&format!(
                "assemble_pr_body: NOTE {name}: index.md has no {fields}; kept"
            )),
            "{name}: the missing field must be named: {stderr}"
        );
    }
    assert!(
        !stderr.contains("NOTE TASK-1-a: index.md has no"),
        "{stderr}"
    );
}

/// The body is UTF-8 whatever the host locale: a ledger line carrying a
/// severity glyph reaches stdout intact under a C locale with a cp1252
/// console codec (UTF-8 mode off) instead of raising on the write.
#[cfg(unix)]
#[test]
fn assemble_pr_body_writes_utf8_whatever_the_locale() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture(
        "assemble-pr-body-locale",
        "rejected-finding: \u{1f7e1} finding one - evidence src/x.rs:3\n",
    );
    let (code, stdout, stderr) = assemble_pr_body_with_env(
        &dir.0,
        &[
            ("LC_ALL", "C"),
            ("LANG", "C"),
            ("PYTHONIOENCODING", "cp1252"),
            ("PYTHONUTF8", "0"),
        ],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("- (TASK-1) \u{1f7e1} finding one - evidence src/x.rs:3"),
        "the glyph must reach the body verbatim: {stdout}\nstderr: {stderr}"
    );
    assert!(!stderr.contains("Traceback"), "{stderr}");
}

/// `--tasks` scopes the body to a PR group's members: the checklist and the
/// ledger rollups hold the listed ids alone, and a listed id that is not
/// under the plan is a NOTE, never a silent drop.
#[cfg(unix)]
#[test]
fn assemble_pr_body_tasks_filter_scopes_checklist_and_rollups_to_the_group() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture(
        "assemble-pr-body-tasks",
        "rejected-finding: finding one - evidence src/x.rs:3\n\
         Follow-ups:\n\
         - first item\n\n",
    );
    let (code, stdout, stderr) =
        assemble_pr_body_with(&dir.0, "PLAN-x.md", &["--tasks", "TASK-3"], &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("\n- [x] TASK-3 - C (`0123abc`)"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("TASK-1") && !stdout.contains("TASK-2"),
        "only the listed group member may appear: {stdout}"
    );
    assert!(
        !stdout.contains("finding one") && !stdout.contains("first item"),
        "an unlisted task's ledger lines must stay out of the rollups: {stdout}"
    );
    assert!(
        stdout.contains("## Follow-up / manual actions\nNone.\n"),
        "{stdout}"
    );
    assert!(!stderr.contains("checklist left empty"), "{stderr}");

    let (code, stdout, stderr) = assemble_pr_body_with(
        &dir.0,
        "PLAN-x.md",
        &["--tasks", "TASK-1,TASK-3,TASK-9"],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("\n- [x] TASK-1 - A ("), "{stdout}");
    assert!(stdout.contains("\n- [x] TASK-3 - C ("), "{stdout}");
    assert!(!stdout.contains("TASK-2"), "{stdout}");
    assert!(
        stdout.contains("- (TASK-1) finding one - evidence src/x.rs:3")
            && stdout.contains("- [ ] (TASK-1) first item"),
        "{stdout}"
    );
    assert!(
        stderr.contains("NOTE listed in --tasks but not found under the plan: TASK-9"),
        "{stderr}"
    );

    let (code, _, stderr) = assemble_pr_body_with(&dir.0, "PLAN-x.md", &["--tasks", "TASK-2"], &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("TASK-2-b (status: pending)") && stderr.contains("checklist left empty"),
        "a listed but incomplete member is a NOTE: {stderr}"
    );

    // The tools.sh wrapper is the model's only way in: it must forward the
    // option, or the directive's `--tasks` never reaches the script.
    if tools_missing() {
        return;
    }
    let script = format!(
        "source '{}'; assemble_pr_body",
        asset("architect/tools.sh").display()
    );
    let (code, stdout, stderr) = run(bash()
        .arg("-c")
        .arg(&script)
        .env(
            "LLM_ROOT_DIR",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"),
        )
        .env("LLM_AGENT_ROOT_DIR", asset("architect"))
        .env("LLM_OUTPUT", "/dev/stdout")
        .env("argc_plan", dir.0.join("PLAN-x.md"))
        .env("argc_tasks_dir", dir.0.join("tasks"))
        .env("argc_summary_file", dir.0.join("summary.md"))
        .env("argc_tasks", "TASK-3")
        .output()
        .expect("spawn bash"));
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("\n- [x] TASK-3 - C (") && !stdout.contains("TASK-1"),
        "the wrapper must forward --tasks: {stdout}"
    );
}

/// Plan identity strips only a trailing `.md`: a dotted slug keeps its dots,
/// so the dotted plan owns the task whose `plan:` names it whole and not the
/// task whose `plan:` names only the part before the dot.
#[cfg(unix)]
#[test]
fn assemble_pr_body_keeps_the_dots_of_a_dotted_plan_slug() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("assemble-pr-body-dotted");
    fs::write(
        dir.0.join("PLAN-a.b.md"),
        "---\nrigor: production\n---\n# Plan\n",
    )
    .unwrap();
    fs::write(dir.0.join("summary.md"), "Summary prose.\n").unwrap();
    for (name, plan) in [("TASK-1-dotted", "PLAN-a.b"), ("TASK-2-prefix", "PLAN-a")] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            format!("---\nplan: {plan}\nstatus: complete\ntitle: \"{name}\"\n---\n"),
        )
        .unwrap();
    }
    let (code, stdout, stderr) = assemble_pr_body_with(&dir.0, "PLAN-a.b.md", &[], &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("\n- [x] TASK-1 - TASK-1-dotted ("),
        "{stdout}"
    );
    assert!(
        !stdout.contains("TASK-2"),
        "a task of the prefix plan must not be mistaken for the dotted plan's: {stdout}"
    );
}

/// A task id keeps its one-letter split suffix: it lists under that id in
/// the checklist, sorts by number then suffix (after the bare id before it),
/// and selects by that id through `--tasks`.
#[cfg(unix)]
#[test]
fn assemble_pr_body_keeps_a_split_task_suffix() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture("assemble-pr-body-suffix", "Follow-ups:\n- first item\n");
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let suffixed = "\n- [x] TASK-4a - D (`4567abc`)";
    assert!(
        stdout.contains(suffixed),
        "the suffixed id must list whole, with its SHA: {stdout}"
    );
    assert!(!stdout.contains("TASK-4 -"), "{stdout}");
    let before = stdout.find("\n- [x] TASK-3 - C (").expect("bare id listed");
    let after = stdout.find(suffixed).unwrap();
    assert!(
        before < after,
        "the suffixed id sorts after the bare id before it: {stdout}"
    );
    assert!(
        !stderr.contains("TASK-4a") && !stderr.contains("TASK-4-"),
        "the suffixed task is complete and must not be a NOTE: {stderr}"
    );

    let (code, stdout, stderr) =
        assemble_pr_body_with(&dir.0, "PLAN-x.md", &["--tasks", "TASK-4a"], &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(suffixed), "{stdout}");
    assert!(
        !stdout.contains("TASK-1") && !stdout.contains("TASK-3"),
        "`--tasks` must select by the whole suffixed id: {stdout}"
    );
    assert!(
        !stdout.contains("first item"),
        "an unlisted task's ledger lines must stay out: {stdout}"
    );
    assert!(
        !stderr.contains("NOTE listed in --tasks but not found"),
        "{stderr}"
    );
    let (code, _, stderr) = assemble_pr_body_with(&dir.0, "PLAN-x.md", &["--tasks", "TASK-4"], &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("NOTE listed in --tasks but not found under the plan: TASK-4"),
        "the bare number is not the suffixed task: {stderr}"
    );
}

/// An all-digit SHA counts when the log marks it as a commit (`@ `,
/// `commit `, backticks), while a bare all-digit token such as a date is
/// still not a SHA and leaves the task with the no-SHAs NOTE.
#[cfg(unix)]
#[test]
fn assemble_pr_body_reads_an_all_digit_sha_only_where_marked() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture("assemble-pr-body-digit-sha", "Follow-ups:\n- first item\n");
    for (name, title, log) in [
        (
            "TASK-5-e",
            "E",
            "## 2026-10-30 - completed\nLanded on 20261030 @ 1234567.\n",
        ),
        (
            "TASK-6-f",
            "F",
            "## 2026-10-30 - completed\nCOMMIT 7654321 and `1111111`.\n",
        ),
        (
            "TASK-7-g",
            "G",
            "## 2026-10-30 - completed\nLanded on 20261030.\n",
        ),
    ] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            format!("---\nplan: PLAN-x.md\nstatus: complete\ntitle: \"{title}\"\n---\n"),
        )
        .unwrap();
        fs::write(task.join("log.md"), log).unwrap();
    }
    let (code, stdout, stderr) = assemble_pr_body(&dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("\n- [x] TASK-5 - E (`1234567`)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n- [x] TASK-6 - F (`7654321`, `1111111`)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n- [x] TASK-7 - G (commit SHAs: none recorded in log.md)\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("20261030"), "{stdout}");
    assert!(
        stderr.contains("NOTE TASK-7: no commit SHAs in the log.md `completed` entry"),
        "{stderr}"
    );
}

/// The architect's PR-body directive renders in both strategies; only the
/// `multi` render adds the `--tasks` group filter, since a single-PR run
/// wants every complete task of the plan.
#[test]
fn architect_pr_body_directive_names_the_tasks_filter_only_under_multi() {
    if tools_missing() {
        return;
    }
    let script = format!(
        "source '{}'; render_instructions '{}'",
        asset(".shared/utils.sh").display(),
        asset("architect/instructions.md").display()
    );
    let directive = "Build the body with `assemble_pr_body --plan";
    let filter = "Pass `--tasks <this group's member task ids, comma-separated>` as well";
    for (strategy, filtered) in [("multi", true), ("single", false)] {
        let (code, stdout, stderr) = run(bash()
            .arg("-c")
            .arg(&script)
            .env("LLM_AGENT_VAR_PR_STRATEGY", strategy)
            .output()
            .expect("spawn bash"));
        assert_eq!(code, 0, "render under {strategy}: {stderr}");
        assert!(
            stdout.contains(directive),
            "{strategy}: missing {directive:?}"
        );
        assert_eq!(
            stdout.contains(filter),
            filtered,
            "{strategy}: the `--tasks` sentence must render only under multi"
        );
        assert_eq!(stdout.contains("--tasks "), filtered, "{strategy}");
    }
}

/// Runs `collect_ledger_lines` from the sourced tools.sh with the argc
/// variables bound by `envs` (`argc_plan` points at the fixture's plan file
/// unless an env overrides it).
#[cfg(unix)]
fn collect_ledger_lines_with(
    dir: &Path,
    tag: &str,
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    collect_ledger_lines_in(dir, tag, envs, dir)
}

/// `collect_ledger_lines_with` run from `cwd`, for the cases where a
/// relative path the tool is handed would resolve against it.
#[cfg(unix)]
fn collect_ledger_lines_in(
    dir: &Path,
    tag: &str,
    envs: &[(&str, &str)],
    cwd: &Path,
) -> (i32, String, String) {
    let script = format!(
        "source '{}'; collect_ledger_lines",
        asset("architect/tools.sh").display()
    );
    run(bash()
        .arg("-c")
        .arg(&script)
        .current_dir(cwd)
        .env(
            "LLM_ROOT_DIR",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"),
        )
        .env("LLM_AGENT_ROOT_DIR", asset("architect"))
        .env("LLM_OUTPUT", "/dev/stdout")
        .env("argc_dir", dir.join("tasks"))
        .env("argc_tag", tag)
        .env("argc_plan", dir.join("PLAN-x.md"))
        .envs(envs.iter().copied())
        .output()
        .expect("spawn bash"))
}

/// collect_ledger_lines prints the block under each hit indented beneath
/// the `<task> (log.md:NN): <line>` line, stopping at the next entry tag, so
/// a bare `Follow-ups:` line arrives with its bullets and a wrapped bullet
/// keeps its indented wrap line.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_prints_the_block_under_a_hit() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture(
        "collect-ledger-lines",
        "Follow-ups:\n\
         - first item (deferred by quality bar)\n\
         - second item\n  \
           that wraps\n\
         rejected-finding: finding one - evidence src/x.rs:3\n",
    );
    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "Follow-ups:", &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout,
        [
            "TASK-1-a (log.md:4): Follow-ups:",
            "  - first item (deferred by quality bar)",
            "  - second item",
            "    that wraps",
            "",
        ]
        .join("\n")
    );
}

/// A tasks tree shared by two plans: one plan owns a complete task, a
/// pending task and a complete task whose `plan:` has no `.md`; the other
/// plan owns a complete task. Every log carries the same tag line.
#[cfg(unix)]
fn shared_tasks_fixture(label: &str) -> TempDirGuard {
    let dir = fixture_dir(label);
    fs::write(
        dir.0.join("PLAN-x.md"),
        "---\nrigor: production\n---\n# Plan\n",
    )
    .unwrap();
    for (name, plan, status, file) in [
        ("TASK-1-a", "PLAN-x.md", "complete", "src/a.rs:1"),
        ("TASK-2-b", "PLAN-x.md", "pending", "src/b.rs:2"),
        ("TASK-3-c", "PLAN-x", "complete", "src/c.rs:3"),
        ("TASK-5-e", "PLAN-y.md", "complete", "src/e.rs:5"),
    ] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            format!("---\nplan: {plan}\nstatus: {status}\ntitle: \"{name}\"\n---\n"),
        )
        .unwrap();
        fs::write(
            task.join("log.md"),
            format!("## 2026-10-27 - completed\nCommit 0123abc on feat/x.\ndebris-exempt: {file} -- {name}\n"),
        )
        .unwrap();
    }
    dir
}

/// `--plan` keeps the read to the named plan's `status: complete` tasks: the
/// other plan's task and the pending task stay out, and a `plan:` written
/// without `.md` still matches. `--tasks` narrows the read to the listed
/// ids, and a listed id with no task under the plan is a NOTE in the tool
/// output, never a silent drop.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_reads_only_the_plans_complete_tasks() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-plan");
    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "debris-exempt", &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout,
        [
            "TASK-1-a (log.md:3): debris-exempt: src/a.rs:1 -- TASK-1-a",
            "TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c",
            "",
        ]
        .join("\n"),
        "only the named plan's complete tasks may be read"
    );

    let (code, stdout, stderr) =
        collect_ledger_lines_with(&dir.0, "debris-exempt", &[("argc_tasks", "TASK-3")]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout, "TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c\n",
        "`--tasks` must keep the listed member alone"
    );

    let (code, stdout, stderr) =
        collect_ledger_lines_with(&dir.0, "debris-exempt", &[("argc_tasks", "TASK-3,TASK-9")]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("plan_tasks: NOTE listed in --tasks but not found under the plan: TASK-9"),
        "the unknown member must reach the tool output as a NOTE: {stdout}"
    );
    assert!(
        stdout.contains("TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c")
            && !stdout.contains("TASK-1-a")
            && !stdout.contains("NOTE listed in --tasks but not found under the plan: TASK-9 ("),
        "the NOTE is its own line, never read as a task dir: {stdout}"
    );

    let (code, stdout, stderr) =
        collect_ledger_lines_with(&dir.0, "debris-exempt", &[("argc_tasks", "TASK-9")]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("NOTE listed in --tasks but not found under the plan: TASK-9")
            && stdout.ends_with("(none)\n"),
        "{stdout}"
    );
}

#[cfg(unix)]
fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// `agent`'s tools.sh as the engine builds it: a copy of the agent under a
/// scratch config dir, rebuilt in place by `coyote --agent <agent>
/// --build-tools`. A raw `argc::build` would skip the engine's post-build
/// rewrites, which the tool needs to run under the bash 3.2 macOS ships.
#[cfg(unix)]
fn engine_built_tool(dir: &Path, agent: &str) -> PathBuf {
    let config = dir.join("config");
    for name in [".shared", agent] {
        copy_tree(&asset(name), &config.join("agents").join(name));
    }
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        config.join("config.yaml"),
        format!(
            "model: dryrun:dry-model\ndry_run: true\nvault_password_file: '{}'\nclients:\n  - type: openai\n    name: dryrun\n    auth: none\n    api_key: 'unused'\n    models:\n      - name: dry-model\n        max_input_tokens: 100000\n        supports_function_calling: true\nsave: false\nmemory: false\nstream: false\n",
            vault_pass.display()
        ),
    )
    .unwrap();
    // CI hosts lack the `uvx` launcher the bundled `mcp.json` names, and the
    // engine never installs over an existing one.
    fs::write(config.join("mcp.json"), "{\"mcpServers\": {}}\n").unwrap();
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_coyote"))
        .args(["--agent", agent, "--build-tools"])
        .current_dir(dir)
        .env("COYOTE_CONFIG_DIR", &config)
        .env("COYOTE_CACHE_DIR", dir.join("cache"))
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .env_remove("COYOTE_LOG_PATH")
        .env_remove("COYOTE_WORKSPACE_CONFIG_DIR")
        .env_remove("COYOTE_PROVIDER")
        .env_remove("COYOTE_PLATFORM")
        .env_remove("IS_SANDBOX")
        .env_remove("GRAPH_STATE")
        .env_remove("GRAPH_STATE_FILE")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn coyote --build-tools");
    let (code, stdout, stderr) = run(output);
    assert_eq!(code, 0, "--build-tools failed: {stdout}\n{stderr}");
    config.join("agents").join(agent).join("tools.sh")
}

/// Through the engine-built argc tool, `--plan` is required: a call without
/// it is a usage error (non-zero, no `(none)`, the option named), and a call
/// with it plus `--tasks` reaches the same scoped read the sourced function
/// gave.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_refuses_a_call_without_a_plan() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-argc");
    let tool = engine_built_tool(&dir.0, "architect");
    let run_tool = |args: &[&str]| {
        run(bash()
            .arg(&tool)
            .arg("collect_ledger_lines")
            .args(args)
            .env(
                "LLM_ROOT_DIR",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"),
            )
            .env("LLM_AGENT_ROOT_DIR", asset("architect"))
            .env("LLM_OUTPUT", "/dev/stdout")
            .output()
            .expect("spawn bash"))
    };
    let tasks = dir.0.join("tasks");
    let tasks = tasks.to_str().unwrap();
    let plan = dir.0.join("PLAN-x.md");
    let plan = plan.to_str().unwrap();

    let (code, stdout, stderr) = run_tool(&["--tag", "debris-exempt", "--dir", tasks]);
    assert_ne!(code, 0, "a call without --plan must fail: {stdout}");
    assert!(
        stderr.contains("--plan"),
        "the usage error must name the missing option: {stderr}"
    );
    assert!(
        !stdout.contains("(none)") && !stdout.contains("debris-exempt:"),
        "nothing may be read without a plan: {stdout}"
    );

    let (code, stdout, stderr) = run_tool(&[
        "--tag",
        "debris-exempt",
        "--plan",
        plan,
        "--dir",
        tasks,
        "--tasks",
        "TASK-3",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout, "TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c\n",
        "the argc options must reach the function"
    );
}

/// A `--plan` that names no file is an error, not an empty read: the tool
/// returns non-zero, prints no `(none)`, and the output names the path.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_refuses_a_missing_plan_file() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-no-plan-file");
    let missing = dir.0.join("PLAN-missing.md");
    let (code, stdout, stderr) = collect_ledger_lines_with(
        &dir.0,
        "debris-exempt",
        &[("argc_plan", missing.to_str().unwrap())],
    );
    assert_ne!(code, 0, "a missing plan file must fail: {stdout}");
    assert!(
        stdout.contains(&format!(
            "plan_tasks: plan not found: {}",
            missing.display()
        )) && stdout.contains("could not list the plan's tasks"),
        "the output must name the plan path: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains("(none)") && !stdout.contains("debris-exempt:"),
        "a false clean is the failure this guards: {stdout}"
    );
}

/// A task whose index.md has no `plan:` or no `status:` field is still read
/// (the field cannot exclude it), and the tool says so with a NOTE naming the
/// dir and the missing field, so the leniency is never silent.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_names_a_task_without_plan_or_status_fields() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-fieldless");
    for (name, front) in [
        ("TASK-6-f", "---\ntitle: \"F\"\n---\n"),
        ("TASK-7-g", "---\nplan: PLAN-x.md\ntitle: \"G\"\n---\n"),
        ("TASK-8-h", "---\nstatus: complete\ntitle: \"H\"\n---\n"),
    ] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("index.md"), front).unwrap();
        fs::write(
            task.join("log.md"),
            format!("debris-exempt: src/z.rs:1 -- {name}\n"),
        )
        .unwrap();
    }
    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "debris-exempt", &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    for (name, fields) in [
        ("TASK-6-f", "plan:/status:"),
        ("TASK-7-g", "status:"),
        ("TASK-8-h", "plan:"),
    ] {
        assert!(
            stdout.contains(&format!(
                "plan_tasks: NOTE {name}: index.md has no {fields}; kept"
            )),
            "{name}: the missing field must be named: {stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "{name} (log.md:1): debris-exempt: src/z.rs:1 -- {name}"
            )),
            "{name}: a field-less task is kept and read: {stdout}"
        );
    }
    assert!(
        !stdout.contains("NOTE TASK-1-a") && !stdout.contains("NOTE TASK-3-c"),
        "a task with both fields earns no NOTE: {stdout}"
    );
}

/// A task whose index.md exists but cannot be read is skipped with a NOTE
/// naming the dir, its log.md stays unread, and the other tasks still list.
/// Its plan is unknown, so a `--tasks` listing of its id also reports the id
/// as not found under the plan. Skipped where mode bits do not bind (root,
/// or a filesystem that ignores them), since the unreadable state cannot be
/// produced there.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_names_an_unreadable_index_and_skips_the_task() {
    use std::os::unix::fs::PermissionsExt;
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-unreadable-index");
    let task = dir.0.join("tasks/TASK-6-u");
    fs::create_dir_all(&task).unwrap();
    let index = task.join("index.md");
    fs::write(&index, "---\nplan: PLAN-x.md\nstatus: complete\n---\n").unwrap();
    fs::write(
        task.join("log.md"),
        "debris-exempt: src/u.rs:6 -- UNREAD-SENTINEL\n",
    )
    .unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&index).is_ok() {
        eprintln!("skipping: mode bits do not bind here (root or a permissive filesystem)");
        fs::set_permissions(&index, fs::Permissions::from_mode(0o644)).unwrap();
        return;
    }
    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "debris-exempt", &[]);
    let (listed_code, _, listed_stderr) = plan_tasks(&dir.0, &["--tasks", "TASK-6"]);
    fs::set_permissions(&index, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("plan_tasks: NOTE TASK-6-u: index.md unreadable (plan unknown); skipped"),
        "the unreadable task must be named: {stdout}"
    );
    assert_eq!(listed_code, 0, "{listed_stderr}");
    assert!(
        listed_stderr.contains("NOTE listed in --tasks but not found under the plan: TASK-6"),
        "an unreadable index.md must not count as found under the plan: {listed_stderr}"
    );
    assert!(
        !stdout.contains("UNREAD-SENTINEL"),
        "a task whose index.md cannot be read must not be read at all: {stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|l| l.contains("(log.md:"))
            .collect::<Vec<_>>(),
        [
            "TASK-1-a (log.md:3): debris-exempt: src/a.rs:1 -- TASK-1-a",
            "TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c",
        ],
        "the readable tasks still list: {stdout}"
    );
}

/// A task dir whose NAME holds a newline followed by `..` stays one path:
/// its own log.md hit is listed under that name escaped to one line, and the
/// `..` tail is never read as a second search root, so a log.md in the
/// caller's parent dir never reaches the output.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_keeps_a_newline_named_task_dir_as_one_path() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-newline-dir");
    let hostile = dir.0.join("tasks").join("TASK-9-z\n..");
    fs::create_dir_all(&hostile).unwrap();
    fs::write(
        hostile.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: complete\ntitle: \"Z\"\n---\n",
    )
    .unwrap();
    fs::write(
        hostile.join("log.md"),
        "debris-exempt: src/h.rs:9 -- hostile\n",
    )
    .unwrap();
    // The caller's cwd is a child of the fixture, so a stray `..` search root
    // would be the fixture dir itself, where this sentinel waits.
    let cwd = dir.0.join("cwd");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(
        dir.0.join("log.md"),
        "debris-exempt: SENTINEL-OUTSIDE-THE-TASKS-TREE\n",
    )
    .unwrap();
    let (code, stdout, stderr) = collect_ledger_lines_in(&dir.0, "debris-exempt", &[], &cwd);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stdout.contains("SENTINEL-OUTSIDE-THE-TASKS-TREE"),
        "a dir name must never widen the search past the tasks tree: {stdout}"
    );
    assert!(
        stdout.contains("TASK-9-z\\n.. (log.md:1): debris-exempt: src/h.rs:9 -- hostile"),
        "the odd-named task is read under its own name: {stdout}"
    );
    assert!(
        stdout.contains("TASK-1-a (log.md:3): debris-exempt: src/a.rs:1 -- TASK-1-a"),
        "{stdout}"
    );
}

/// A carriage return or an ESC in a task dir name is escaped in the hit
/// label, so a hit line can neither overwrite itself on a terminal nor
/// carry a raw control sequence.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_escapes_control_characters_in_a_task_label() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-control-label");
    for (name, file) in [
        ("TASK-7-r\rx", "src/r.rs:7"),
        ("TASK-8-e\u{1b}y", "src/e.rs:8"),
    ] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            "---\nplan: PLAN-x.md\nstatus: complete\n---\n",
        )
        .unwrap();
        fs::write(
            task.join("log.md"),
            format!("debris-exempt: {file} -- odd\n"),
        )
        .unwrap();
    }
    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "debris-exempt", &[]);
    assert_eq!(code, 0, "stdout: {stdout:?}\nstderr: {stderr}");
    for line in [
        "TASK-7-r\\rx (log.md:1): debris-exempt: src/r.rs:7 -- odd",
        "TASK-8-e\\x1by (log.md:1): debris-exempt: src/e.rs:8 -- odd",
    ] {
        assert!(stdout.contains(line), "missing {line:?} in {stdout:?}");
    }
    assert!(
        !stdout.contains('\r') && !stdout.contains('\u{1b}'),
        "{stdout:?}"
    );
}

/// Each listed task's own log.md is the one read: a pending task nested
/// under a complete one stays unread (its dir is a task of its own, not part
/// of its parent's), and a log.md that is a symlink is read the way
/// assemble_pr_body reads it.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_reads_only_each_listed_tasks_own_log() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-own-log");
    let nested = dir.0.join("tasks/TASK-1-a/TASK-4-n");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        nested.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: pending\n---\n",
    )
    .unwrap();
    fs::write(
        nested.join("log.md"),
        "debris-exempt: NESTED-PENDING-SENTINEL\n",
    )
    .unwrap();
    let linked = dir.0.join("tasks/TASK-6-s");
    fs::create_dir_all(&linked).unwrap();
    fs::write(
        linked.join("index.md"),
        "---\nplan: PLAN-x.md\nstatus: complete\n---\n",
    )
    .unwrap();
    let target = dir.0.join("linked-log.md");
    fs::write(&target, "debris-exempt: src/s.rs:6 -- linked\n").unwrap();
    std::os::unix::fs::symlink(&target, linked.join("log.md")).unwrap();

    let (code, stdout, stderr) = collect_ledger_lines_with(&dir.0, "debris-exempt", &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout,
        [
            "TASK-1-a (log.md:3): debris-exempt: src/a.rs:1 -- TASK-1-a",
            "TASK-3-c (log.md:3): debris-exempt: src/c.rs:3 -- TASK-3-c",
            "TASK-6-s (log.md:1): debris-exempt: src/s.rs:6 -- linked",
            "",
        ]
        .join("\n"),
        "the nested pending task must stay out and the symlinked log must be read"
    );
}

/// A relative `--dir` shaped like an awk assignment (`a=b`) still reads each
/// task's log: every hit prints with the block under it.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_reads_logs_under_an_assignment_shaped_dir() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("collect-ledger-assignment-dir");
    fs::write(dir.0.join("PLAN-x.md"), "# Plan\n").unwrap();
    for (name, item) in [("TASK-1-a", "one"), ("TASK-2-b", "two")] {
        let task = dir.0.join("a=b").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            "---\nplan: PLAN-x.md\nstatus: complete\n---\n",
        )
        .unwrap();
        fs::write(task.join("log.md"), format!("Follow-ups:\n- item {item}\n")).unwrap();
    }
    let (code, stdout, stderr) =
        collect_ledger_lines_in(&dir.0, "Follow-ups:", &[("argc_dir", "a=b")], &dir.0);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout,
        [
            "TASK-1-a (log.md:1): Follow-ups:",
            "  - item one",
            "TASK-2-b (log.md:1): Follow-ups:",
            "  - item two",
            "",
        ]
        .join("\n")
    );
}

/// A failed mktemp is named in the tool output with the temp dir in play,
/// and nothing is read; a run that succeeds leaves no temp file behind.
#[cfg(unix)]
#[test]
fn collect_ledger_lines_names_a_failed_mktemp_and_leaves_no_temp_file() {
    use std::os::unix::fs::PermissionsExt;
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("collect-ledger-mktemp");
    let tmp = dir.0.join("private-tmp");
    fs::create_dir_all(&tmp).unwrap();
    let tmp = tmp.to_str().unwrap();

    let (code, stdout, stderr) =
        collect_ledger_lines_with(&dir.0, "debris-exempt", &[("TMPDIR", tmp)]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("TASK-1-a (log.md:3)"), "{stdout}");
    assert_eq!(
        entries_in(Path::new(tmp)),
        Vec::<String>::new(),
        "the listing must be removed when the tool exits"
    );

    let bin = dir.0.join("mktemp-bin");
    fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("mktemp");
    fs::write(
        &shim,
        "#!/bin/sh\necho 'mktemp: no temp files today' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap_or_default());
    let (code, stdout, stderr) = collect_ledger_lines_with(
        &dir.0,
        "debris-exempt",
        &[("PATH", path.as_str()), ("TMPDIR", tmp)],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout,
        format!("collect_ledger_lines: could not create a temp file under {tmp}\n"),
        "stderr: {stderr}"
    );
}

/// The built tool's python calls write no `__pycache__` into the installed
/// agent dir, even with PYTHONDONTWRITEBYTECODE unset: assemble_pr_body.py
/// imports plan_tasks, which would otherwise be compiled there.
#[cfg(unix)]
#[test]
fn architect_tools_write_no_bytecode_into_the_agent_dir() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture("architect-no-bytecode", "Follow-ups:\n- first item\n");
    let tool = engine_built_tool(&dir.0, "architect");
    let agent = tool.parent().unwrap().to_path_buf();
    let pycache = agent.join("__pycache__");
    let _ = fs::remove_dir_all(&pycache);
    let plan = dir.0.join("PLAN-x.md");
    let plan = plan.to_str().unwrap();
    let tasks = dir.0.join("tasks");
    let tasks = tasks.to_str().unwrap();
    let summary = dir.0.join("summary.md");
    let summary = summary.to_str().unwrap();
    for (args, expected) in [
        (
            [
                "assemble_pr_body",
                "--plan",
                plan,
                "--tasks-dir",
                tasks,
                "--summary-file",
                summary,
            ],
            "## Tasks",
        ),
        (
            [
                "collect_ledger_lines",
                "--tag",
                "Follow-ups:",
                "--plan",
                plan,
                "--dir",
                tasks,
            ],
            "TASK-1-a (log.md:4): Follow-ups:",
        ),
    ] {
        let (code, stdout, stderr) = run(bash()
            .arg(&tool)
            .args(args)
            .env("LLM_ROOT_DIR", dir.0.join("config"))
            .env("LLM_AGENT_ROOT_DIR", &agent)
            .env("LLM_OUTPUT", "/dev/stdout")
            .env_remove("PYTHONDONTWRITEBYTECODE")
            .env_remove("PYTHONPYCACHEPREFIX")
            .output()
            .expect("spawn bash"));
        assert_eq!(code, 0, "{}: stdout: {stdout}\nstderr: {stderr}", args[0]);
        assert!(stdout.contains(expected), "{}: {stdout}", args[0]);
        assert!(
            !pycache.exists(),
            "{} left {} behind",
            args[0],
            pycache.display()
        );
    }
}

/// A scratch repo with one empty commit, plus that commit's sha.
#[cfg(unix)]
fn debt_scan_repo(dir: &Path) -> (PathBuf, String) {
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    scratch_git(&repo, &["init", "-q"]);
    scratch_git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = scratch_git(&repo, &["rev-parse", "HEAD"]);
    (repo, base)
}

/// git in `repo` with the host's global and system config shut out and a
/// fixed identity, so commits work on any machine. Returns trimmed stdout.
fn scratch_git(repo: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args);
    let out = hermetic_git_env(&mut cmd).output().expect("spawn git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Variables that would point a scratch-repo git call, direct or made by a
/// script, at the caller's own repository, or inject the caller's settings.
const GIT_REPO_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_SYSTEM",
];

/// `cmd` with the caller's repository variables removed and the host's global
/// and system git config shut out.
fn hermetic_git_env(cmd: &mut Command) -> &mut Command {
    for key in GIT_REPO_VARS {
        cmd.env_remove(key);
    }
    for (key, _) in env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env(
        "GIT_CONFIG_GLOBAL",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
    )
    .env("GIT_CONFIG_NOSYSTEM", "1")
}

/// Runs the engine-built sisyphus `debt_scan` tool with `args`. The tool
/// sources LLM_PROMPT_UTILS_FILE, which the engine sets; debt_scan uses none
/// of its helpers, so an empty stub keeps the run independent of the host's
/// file and of `tput` and TERM.
#[cfg(unix)]
fn sisyphus_debt_scan(
    dir: &Path,
    tool: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    let prompt_utils = dir.join("prompt-utils.sh");
    fs::write(&prompt_utils, "").unwrap();
    let mut cmd = bash();
    cmd.arg(tool)
        .arg("debt_scan")
        .args(args)
        .env("LLM_ROOT_DIR", dir.join("config"))
        .env("LLM_AGENT_ROOT_DIR", tool.parent().unwrap())
        .env("LLM_PROMPT_UTILS_FILE", &prompt_utils)
        .env("LLM_OUTPUT", "/dev/stdout")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GRAPH_STATE")
        .env_remove("GRAPH_STATE_FILE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    run(cmd.output().expect("spawn bash"))
}

/// A graph state inherited from the calling node does not switch the tool
/// into the scanner's graph mode: the caller gets the plain report for the
/// repo it named, not a JSON envelope for the state's project_dir.
#[cfg(unix)]
#[test]
fn sisyphus_debt_scan_tool_prints_the_plain_report_under_a_graph_state() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("sisyphus-debt-scan-state");
    let tool = engine_built_tool(&dir.0, "sisyphus");
    let (repo, base) = debt_scan_repo(&dir.0);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/x.rs"), "#[allow(dead_code)] fn x() {}\n").unwrap();
    let (code, stdout, stderr) = sisyphus_debt_scan(
        &dir.0,
        &tool,
        &["--base", &base, "--dir", repo.to_str().unwrap()],
        &[("GRAPH_STATE", r#"{"project_dir":"/nonexistent"}"#)],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout
            .lines()
            .any(|l| l == "src/x.rs:1 -- #[allow(dead_code)] fn x() {}"),
        "{stdout}"
    );
    assert!(
        serde_json::from_str::<Value>(&stdout).is_err(),
        "the tool must not print the graph-mode JSON: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn sisyphus_debt_scan_tool_requires_a_base() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("sisyphus-debt-scan-no-base");
    let tool = engine_built_tool(&dir.0, "sisyphus");
    let (repo, _) = debt_scan_repo(&dir.0);
    let (code, stdout, stderr) =
        sisyphus_debt_scan(&dir.0, &tool, &["--dir", repo.to_str().unwrap()], &[]);
    assert_ne!(code, 0, "a call without --base must fail: {stdout}");
    assert!(stderr.contains("--base"), "{stderr}");
}

/// A per-subtask review hands the lanes a checkpoint commit of the worktree
/// on top of HEAD as `--base`. Its merge-base with HEAD is HEAD, so mapping
/// it there would show the earlier subtasks' uncommitted work again: every
/// lane's `get_diff` diffs from the checkpoint itself, while a branch ahead
/// of HEAD still diffs from its merge-base.
#[cfg(unix)]
#[test]
fn review_lane_get_diff_diffs_a_checkpoint_base_directly() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("review-lane-checkpoint-base");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let index = dir.0.join("checkpoint-index");
    let git = |args: &[&str], envs: &[(&str, &Path)]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .envs(envs.iter().copied())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q"], &[]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    fs::write(repo.join("b.txt"), "b\n").unwrap();
    git(&["add", "."], &[]);
    git(&["commit", "-qm", "init"], &[]);
    let head = git(&["rev-parse", "HEAD"], &[]);
    fs::write(repo.join("a.txt"), "a\nearlier subtask\n").unwrap();
    fs::copy(repo.join(".git/index"), &index).unwrap();
    git(&["add", "-u"], &[("GIT_INDEX_FILE", &index)]);
    let tree = git(&["write-tree"], &[("GIT_INDEX_FILE", &index)]);
    let checkpoint = git(
        &["commit-tree", &tree, "-p", &head, "-m", "checkpoint"],
        &[],
    );
    let ahead = git(
        &[
            "commit-tree",
            &format!("{head}^{{tree}}"),
            "-p",
            &head,
            "-m",
            "upstream",
        ],
        &[],
    );
    git(&["branch", "ahead", &ahead], &[]);
    fs::write(repo.join("b.txt"), "b\nlatest subtask\n").unwrap();
    let prompt_utils = dir.0.join("prompt-utils.sh");
    fs::write(
        &prompt_utils,
        "info() { echo \"$*\"; }\nwarn() { echo \"$*\"; }\n",
    )
    .unwrap();
    for agent in [
        "code-reviewer",
        "domain-reviewer",
        "security-reviewer",
        "probe",
    ] {
        let tool = engine_built_tool(&dir.0, agent);
        let get_diff = |base: &str| {
            run(bash()
                .arg(&tool)
                .args(["get_diff", "--base", base])
                .env("LLM_ROOT_DIR", dir.0.join("config"))
                .env("LLM_AGENT_ROOT_DIR", tool.parent().unwrap())
                .env("LLM_PROMPT_UTILS_FILE", &prompt_utils)
                .env("LLM_AGENT_VAR_PROJECT_DIR", &repo)
                .env("LLM_OUTPUT", "/dev/stdout")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("spawn bash"))
        };
        let (code, stdout, stderr) = get_diff(&checkpoint);
        assert_eq!(code, 0, "{agent}: stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("diff --git a/b.txt b/b.txt") && !stdout.contains("a/a.txt"),
            "{agent}: a checkpoint base must show only the latest subtask's file: {stdout}"
        );
        let (code, stdout, stderr) = get_diff("ahead");
        assert_eq!(code, 0, "{agent}: stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("a/a.txt") && stdout.contains("a/b.txt"),
            "{agent}: a branch ahead of HEAD must still diff from its merge-base: {stdout}"
        );
    }
}

/// A `--base` that starts with `-` would reach git as a flag, and
/// `--output=<path>` makes `git diff` write that file. argc already refuses
/// `--base --output=<path>`, but `--base=--output=<path>` reaches the tool,
/// so every lane's diff and stat commands refuse such a base before git runs.
#[cfg(unix)]
#[test]
fn review_lane_diff_tools_reject_an_option_shaped_base() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("review-lane-option-base");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    fs::write(repo.join("a.txt"), "a\nchanged\n").unwrap();
    let prompt_utils = dir.0.join("prompt-utils.sh");
    fs::write(
        &prompt_utils,
        "info() { echo \"$*\"; }\nwarn() { echo \"$*\"; }\n",
    )
    .unwrap();
    let target = dir.0.join("x");
    let output = format!("--output={}", target.display());
    let joined = format!("--base={output}");
    for (agent, commands) in [
        ("code-reviewer", &["get_diff", "get_changed_files"][..]),
        ("domain-reviewer", &["get_diff"][..]),
        ("security-reviewer", &["get_diff", "get_changed_files"][..]),
        ("probe", &["get_diff", "get_changed_files"][..]),
    ] {
        let tool = engine_built_tool(&dir.0, agent);
        for command in commands {
            for args in [
                vec![*command, "--base", output.as_str()],
                vec![*command, joined.as_str()],
            ] {
                let (code, stdout, stderr) = run(bash()
                    .arg(&tool)
                    .args(&args)
                    .env("LLM_ROOT_DIR", dir.0.join("config"))
                    .env("LLM_AGENT_ROOT_DIR", tool.parent().unwrap())
                    .env("LLM_PROMPT_UTILS_FILE", &prompt_utils)
                    .env("LLM_AGENT_VAR_PROJECT_DIR", &repo)
                    .env("LLM_OUTPUT", "/dev/stdout")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .expect("spawn bash"));
                assert!(
                    !target.exists(),
                    "{agent} {args:?}: an option-shaped base wrote {}",
                    target.display()
                );
                assert_ne!(
                    code, 0,
                    "{agent} {args:?}: stdout: {stdout}\nstderr: {stderr}"
                );
                // resolve_diff_base's refusal goes to the tool's output for the
                // model to read; argc refuses the split form itself, on stderr.
                let (refusal, stream) = if args[1] == joined {
                    ("starts with '-'", &stdout)
                } else {
                    ("--base", &stderr)
                };
                assert!(
                    stream.contains(refusal),
                    "{agent} {args:?}: stdout: {stdout}\nstderr: {stderr}"
                );
            }
        }
    }
}

/// A repo's own config can point `diff.external` or a `.gitattributes`
/// textconv driver at any program, and a lane's diff would run it. Every
/// lane diffs with both turned off, with a `--base` and on each no-base
/// fallback (staged, unstaged, `HEAD~1`), and still shows the real lines.
#[cfg(unix)]
#[test]
fn review_lane_diff_tools_run_no_external_diff_or_textconv_driver() {
    use std::os::unix::fs::PermissionsExt;
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("review-lane-diff-drivers");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let ext_marker = dir.0.join("external-diff-ran");
    let conv_marker = dir.0.join("textconv-ran");
    let stub = |name: &str, body: String| {
        let path = dir.0.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    };
    let ext = stub("ext-diff.sh", format!("touch '{}'\n", ext_marker.display()));
    let conv = stub(
        "textconv.sh",
        format!("touch '{}'\ncat \"$1\"\n", conv_marker.display()),
    );
    git(&["init", "-q"]);
    git(&["config", "diff.external", &ext]);
    git(&["config", "diff.conv.textconv", &conv]);
    fs::write(repo.join(".gitattributes"), "*.txt diff=conv\n").unwrap();
    fs::write(repo.join("a.txt"), "first\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    fs::write(repo.join("a.txt"), "second\n").unwrap();
    git(&["commit", "-qam", "second"]);
    git(&["diff", "HEAD~1"]);
    git(&["diff", "--no-ext-diff", "HEAD~1"]);
    assert!(
        ext_marker.exists() && conv_marker.exists(),
        "the fixture's drivers must run under a plain git diff"
    );
    fs::remove_file(&ext_marker).unwrap();
    fs::remove_file(&conv_marker).unwrap();
    let prompt_utils = dir.0.join("prompt-utils.sh");
    fs::write(
        &prompt_utils,
        "info() { echo \"$*\"; }\nwarn() { echo \"$*\"; }\n",
    )
    .unwrap();
    let tools: Vec<(&str, &[&str], PathBuf)> = [
        ("code-reviewer", &["get_diff", "get_changed_files"][..]),
        ("domain-reviewer", &["get_diff"][..]),
        ("security-reviewer", &["get_diff", "get_changed_files"][..]),
        ("probe", &["get_diff", "get_changed_files"][..]),
    ]
    .into_iter()
    .map(|(agent, commands)| (agent, commands, engine_built_tool(&dir.0, agent)))
    .collect();
    let check_all = |state: &str, minus: &str, plus: &str| {
        for (agent, commands, tool) in &tools {
            for command in commands.iter() {
                for base in [None, Some("HEAD")] {
                    if state == "clean" && base.is_some() {
                        continue;
                    }
                    let mut args = vec![*command];
                    if let Some(b) = base {
                        args.extend(["--base", b]);
                    }
                    let (code, stdout, stderr) = run(bash()
                        .arg(tool)
                        .args(&args)
                        .env("LLM_ROOT_DIR", dir.0.join("config"))
                        .env("LLM_AGENT_ROOT_DIR", tool.parent().unwrap())
                        .env("LLM_PROMPT_UTILS_FILE", &prompt_utils)
                        .env("LLM_AGENT_VAR_PROJECT_DIR", &repo)
                        .env("LLM_OUTPUT", "/dev/stdout")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .output()
                        .expect("spawn bash"));
                    let what = format!("{agent} {args:?} on a {state} tree");
                    assert_eq!(code, 0, "{what}: stdout: {stdout}\nstderr: {stderr}");
                    assert!(
                        !ext_marker.exists() && !conv_marker.exists(),
                        "{what} ran a diff driver (external: {}, textconv: {})",
                        ext_marker.exists(),
                        conv_marker.exists()
                    );
                    let shown = if *command == "get_diff" {
                        stdout.lines().any(|l| l == format!("-{minus}"))
                            && stdout.lines().any(|l| l == format!("+{plus}"))
                    } else {
                        stdout.contains("a.txt | 2 +-")
                    };
                    assert!(shown, "{what}: {stdout}");
                }
            }
        }
    };
    check_all("clean", "first", "second");
    fs::write(repo.join("a.txt"), "third\n").unwrap();
    check_all("dirty", "second", "third");
    git(&["add", "a.txt"]);
    check_all("staged", "second", "third");
}

/// Without python3 on PATH the tool still answers, exit 0, with the
/// DEBT_SCAN_FAILED report and the manual pipeline to run instead.
#[cfg(unix)]
#[test]
fn sisyphus_debt_scan_tool_without_python3_reports_the_manual_pipeline() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("sisyphus-debt-scan-no-python");
    let tool = engine_built_tool(&dir.0, "sisyphus");
    let (repo, base) = debt_scan_repo(&dir.0);
    let bin = dir.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["basename", "bash", "cat", "env"] {
        let target = which::which(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        std::os::unix::fs::symlink(target, bin.join(name)).unwrap();
    }
    let (code, stdout, stderr) = sisyphus_debt_scan(
        &dir.0,
        &tool,
        &["--base", &base, "--dir", repo.to_str().unwrap()],
        &[("PATH", bin.to_str().unwrap())],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.starts_with("DEBT_SCAN_FAILED: python3 is not on PATH"),
        "{stdout}"
    );
    assert!(
        stdout.contains("git ls-files --others --exclude-standard -z"),
        "{stdout}"
    );
}

/// tenancy_signal() flags ownership-shaped text, yet classify() keeps it out
/// of the gauntlet's signal set, and the comment saying nothing calls it yet
/// stays beside the regex.
#[test]
fn diff_signals_classify_leaves_the_tenancy_signal_out() {
    let source = fs::read_to_string(asset(".shared/diff_signals.py")).unwrap();
    let no_caller = "nothing calls tenancy_signal yet: it is kept here, shared-only,\n# ahead of any narrowing classifier";
    assert!(
        source.replace("\r\n", "\n").contains(no_caller),
        "diff_signals.py: missing {no_caller:?}"
    );
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let added = "+ if row.org_id != caller.org_id: deny()";
    let program = "import json, sys; sys.path.insert(0, sys.argv[1]); import diff_signals as d; \
                   print(json.dumps({'classify': d.classify(['src/a.rs'], sys.argv[2]), \
                   'tenancy': d.tenancy_signal(sys.argv[2])}))";
    let (code, stdout, stderr) = run(Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(program)
        .arg(asset(".shared"))
        .arg(added)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"));
    assert_eq!(code, 0, "{stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    assert_eq!(out["tenancy"], Value::Bool(true), "{stdout}");
    let signals = out["classify"]
        .as_object()
        .expect("classify returns a dict");
    for key in signals.keys() {
        let lower = key.to_lowercase();
        assert!(
            !lower.contains("tenan") && !lower.contains("owner"),
            "classify() must not carry a tenancy signal: {key}"
        );
    }
}

/// The sisyphus `debt_scan` tool reports the debt markers of languages other
/// than Rust, at their real lines, and its report names the families it
/// scanned so a clean report is a scanned one.
#[cfg(unix)]
#[test]
fn sisyphus_debt_scan_reports_non_rust_markers_and_names_the_families_scanned() {
    if tools_missing() {
        return;
    }
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("sisyphus-debt-scan-non-rust");
    let tool = engine_built_tool(&dir.0, "sisyphus");
    let (repo, base) = debt_scan_repo(&dir.0);
    let files = [
        (
            "svc/handler_test.go",
            "package svc\n_ = os.Remove(p) //nolint:errcheck\nt.Skip(\"flaky on CI\")\nfunc clean() {}\n",
        ),
        (
            "app/views.py",
            "import os  # noqa: F401\n@pytest.mark.skip(reason=\"slow\")\ndef later():\n    raise NotImplementedError\n",
        ),
        (
            "web/app.test.js",
            "// eslint-disable-next-line no-console\nit.skip(\"renders\", () => {});\nconst ok = 1;\n",
        ),
    ];
    for (path, text) in files {
        let full = repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    let (code, stdout, stderr) = sisyphus_debt_scan(
        &dir.0,
        &tool,
        &["--base", &base, "--dir", repo.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    for hit in [
        "svc/handler_test.go:2 -- _ = os.Remove(p) //nolint:errcheck",
        "svc/handler_test.go:3 -- t.Skip(\"flaky on CI\")",
        "app/views.py:1 -- import os  # noqa: F401",
        "app/views.py:2 -- @pytest.mark.skip(reason=\"slow\")",
        "app/views.py:4 -- raise NotImplementedError",
        "web/app.test.js:1 -- // eslint-disable-next-line no-console",
        "web/app.test.js:2 -- it.skip(\"renders\", () => {});",
    ] {
        assert!(
            stdout.lines().any(|l| l == hit),
            "missing {hit:?}: {stdout}"
        );
    }
    for clean in ["func clean", "def later", "const ok"] {
        assert!(!stdout.contains(clean), "{clean:?} is not debt: {stdout}");
    }
    let header = stdout.lines().next().unwrap_or_default();
    for family in [
        "lint/type suppression",
        "test skip/ignore",
        "unimplemented/todo stubs",
        "TODO/FIXME comments",
    ] {
        assert!(
            header.contains(family),
            "the header must name {family:?}: {header}"
        );
    }
}

/// Runs `program` under `python3 -B -c` with the shared helpers dir as
/// `sys.argv[1]` and `args` after it; returns its stdout parsed as JSON.
fn shared_python(program: &str, args: &[&str]) -> Value {
    let (code, stdout, stderr) = run(Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(program)
        .arg(asset(".shared"))
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"));
    assert_eq!(code, 0, "{stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"))
}

/// The debt-marker table catches suppression, skip and stub directives of
/// any language without firing on flags, prose, CSS selectors or the
/// `NotImplemented` sentinel, and the generated `grep -E` fallback agrees
/// with `MARKER_RE` on every line.
#[cfg(unix)]
#[test]
fn debt_markers_grep_pattern_and_marker_re_agree_on_precise_markers() {
    if which::which("python3").is_err() || which::which("grep").is_err() {
        eprintln!("skipping: python3 or grep not available");
        return;
    }
    let markers = [
        "_ = os.Remove(p) //nolint:errcheck",
        "\tt.Skip(\"flaky on CI\")",
        "import os  # noqa: F401",
        "@pytest.mark.skip(reason=\"slow\")",
        "@pytest.mark.skipif(sys.platform == \"win32\", reason=\"posix\")",
        "np = pytest.importorskip(\"numpy\")",
        "    raise NotImplementedError",
        "x = f()  # type: ignore[attr-defined]",
        "// eslint-disable-next-line no-console",
        "it.skip(\"renders\", () => {});",
        "// @ts-ignore",
        "int x = y;  // NOLINT",
        "// NOLINTNEXTLINE(bugprone-branch-clone)",
        "#pragma GCC diagnostic ignored \"-Wunused\"",
        "#pragma clang diagnostic push",
    ];
    let clean = [
        "rg --no-ignore -n pattern",
        "# Note: ignore the header row",
        "#btn-disable {",
        "    return NotImplemented",
        "let v = opt.expect(\"present\");",
    ];
    let program = "import json, os, subprocess, sys; sys.path.insert(0, sys.argv[1]); \
                   import debt_markers as m; \
                   env = {**os.environ, 'LC_ALL': 'C'}; \
                   print(json.dumps([[bool(m.MARKER_RE.search(l)), \
                   subprocess.run(['grep', '-E', m.GREP_PATTERN], input='+' + l + '\\n', \
                   text=True, capture_output=True, env=env).returncode == 0] \
                   for l in sys.argv[2:]]))";
    let lines: Vec<&str> = markers.iter().chain(clean.iter()).copied().collect();
    let out = shared_python(program, &lines);
    let verdicts = out.as_array().unwrap_or_else(|| panic!("{out}"));
    for (line, verdict) in lines.iter().zip(verdicts) {
        let expected = markers.contains(line);
        assert_eq!(
            verdict[0].as_bool(),
            Some(expected),
            "MARKER_RE on {line:?}: {verdict}"
        );
        assert_eq!(
            verdict[1].as_bool(),
            Some(expected),
            "GREP_PATTERN on {line:?}: {verdict}"
        );
    }
}

/// classify() reads manifests and lockfiles by generic name shapes, takes
/// `spec/` as a test root only at the top level, counts `.txt` as docs only
/// under a docs dir or as a README-style name, and sees generic process
/// spawns and server files.
#[test]
fn diff_signals_classify_reads_generic_manifest_test_and_docs_shapes() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let program = "import json, sys; sys.path.insert(0, sys.argv[1]); import diff_signals as d; \
                   print(json.dumps({**{f: d.classify([f], '') for f in sys.argv[2:]}, \
                   'exec': d.classify(['src/a.rs'], 'let c = Command::new(\"ls\");')}))";
    let out = shared_python(
        program,
        &[
            "uv.lock",
            "poetry.lock",
            "tools/deps.lockfile",
            "go.work",
            "src/App.csproj",
            "api/spec/openapi.yaml",
            "spec/models/user_spec.rb",
            "CMakeLists.txt",
            "requirements.txt",
            "docs/notes.txt",
            "LICENSE.txt",
            "app/server.py",
            "packages.lock.json",
            "bun.lockb",
            "ios/App.xcworkspace/xcshareddata/swiftpm/Package.resolved",
            "requirements/dev.txt",
            "requirements/base.in",
            "src/file-lock.rs",
            "app/models/user.rb",
        ],
    );
    let flag = |path: &str, key: &str| out[path][key].as_bool().unwrap_or_else(|| panic!("{out}"));
    for lock in [
        "uv.lock",
        "poetry.lock",
        "tools/deps.lockfile",
        "go.work",
        "src/App.csproj",
        "packages.lock.json",
        "bun.lockb",
        "ios/App.xcworkspace/xcshareddata/swiftpm/Package.resolved",
        "requirements/dev.txt",
        "requirements/base.in",
    ] {
        assert!(flag(lock, "touches_deps"), "{lock} is a manifest: {out}");
    }
    assert!(
        !flag("src/file-lock.rs", "touches_deps"),
        "a source file named -lock is not a lockfile: {out}"
    );
    assert!(
        !flag("app/models/user.rb", "consumer_surface"),
        "an app/ dir alone is not consumer surface: {out}"
    );
    assert!(
        !flag("api/spec/openapi.yaml", "tests_docs_only"),
        "an API spec dir is not a test root: {out}"
    );
    assert!(
        flag("spec/models/user_spec.rb", "tests_docs_only"),
        "a top-level spec/ is a test root: {out}"
    );
    for build in ["CMakeLists.txt", "requirements.txt"] {
        assert!(!flag(build, "docs_only"), "{build} is not docs: {out}");
    }
    for doc in ["docs/notes.txt", "LICENSE.txt"] {
        assert!(flag(doc, "docs_only"), "{doc} is docs: {out}");
    }
    assert!(flag("requirements.txt", "touches_deps"), "{out}");
    assert!(flag("app/server.py", "consumer_surface"), "{out}");
    assert_eq!(out["exec"]["touches_exec"], Value::Bool(true), "{out}");
}

/// Without the shared diff_signals module, signals.py does not guess: it
/// reports `signals_error`, which degrades lane selection wider, and exits 0.
#[test]
fn gauntlet_signals_without_the_shared_module_reports_signals_error() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("gauntlet-signals-no-shared");
    let scripts = dir.0.join("agents/review-gauntlet/scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::copy(
        asset("review-gauntlet/scripts/signals.py"),
        scripts.join("signals.py"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(Command::new("python3")
        .arg("-B")
        .arg(scripts.join("signals.py"))
        .env(
            "GRAPH_STATE",
            serde_json::json!({"project_dir": dir.0.to_string_lossy(), "diff_spec": "worktree"})
                .to_string(),
        )
        .env_remove("GRAPH_STATE_FILE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"));
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let err = out["signals_error"].as_str().unwrap_or_default();
    assert!(
        err.contains("shared diff_signals module unavailable") && err.contains("degrades WIDER"),
        "{out}"
    );
    assert_eq!(out["signals_summary"], "signals unavailable", "{out}");
    assert!(out.get("touches_auth").is_none(), "{out}");
}

/// signals.py names the configured `debris_exclude` dirs in one
/// `bookkeeping_note` sentence, empty when none are configured or the value
/// is unusable, and every agent lane prompt carries it.
#[test]
fn gauntlet_bookkeeping_note_names_the_configured_dirs_in_every_lane() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("gauntlet-bookkeeping-note");
    let note = |exclude: Option<&str>| {
        let mut state =
            serde_json::json!({"project_dir": dir.0.to_string_lossy(), "diff_spec": "worktree"});
        if let Some(value) = exclude {
            state["debris_exclude"] = Value::from(value);
        }
        let (code, stdout, stderr) = run(Command::new("python3")
            .arg(asset("review-gauntlet/scripts/signals.py"))
            .env("GRAPH_STATE", state.to_string())
            .env_remove("GRAPH_STATE_FILE")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("spawn python3"));
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        str_field(&out, "bookkeeping_note").to_string()
    };

    let configured = note(Some(r#"["docs/planning", "notes"]"#));
    assert!(
        configured.contains("docs/planning/")
            && configured.contains("notes/")
            && configured.contains("the run's own planning files")
            && configured.contains("a task's file list never names them")
            && !configured.contains("not part of the change under review"),
        "{configured}"
    );
    assert!(note(Some("notes")).contains("notes/"));
    for exclude in [None, Some(""), Some("[1]")] {
        assert_eq!(note(exclude), "", "{exclude:?}");
    }

    let gauntlet: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("review-gauntlet/graph.yaml")).unwrap())
            .unwrap();
    let lanes: Vec<_> = gauntlet["nodes"]
        .as_mapping()
        .expect("nodes mapping")
        .iter()
        .filter(|(_, node)| node["type"].as_str() == Some("agent"))
        .collect();
    assert!(lanes.len() >= 4, "agent lanes: {}", lanes.len());
    for (lane, node) in lanes {
        let prompt = node["prompt"]
            .as_str()
            .unwrap_or_else(|| panic!("{lane:?}: prompt"));
        assert!(
            prompt.contains("{{bookkeeping_note}}"),
            "{lane:?}: {prompt}"
        );
    }
    assert_eq!(
        gauntlet["initial_state"]["bookkeeping_note"],
        serde_yaml::Value::from("")
    );
}

/// Runs one review-gauntlet script on `state` the way the engine does, its
/// git calls kept off the caller's repository and config.
fn gauntlet_script(script: &str, state: &Value, extra_env: &[(&str, &Path)]) -> Value {
    let mut cmd = Command::new("python3");
    isolated_cache(&mut cmd)
        .arg(asset(&format!("review-gauntlet/scripts/{script}")))
        .env("GRAPH_STATE", state.to_string())
        .env_remove("GRAPH_STATE_FILE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .envs(extra_env.iter().copied());
    let (code, stdout, stderr) = run(hermetic_git_env(&mut cmd).output().expect("spawn python3"));
    assert_eq!(code, 0, "{script}: stdout: {stdout}\nstderr: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{script}: {e}: {stdout}"))
}

/// signals.py records the worktree tree before the lanes, and verdict_gate.py
/// names what changed after them in a `## Probe-written tests` section last
/// in the header when the probe lane ran: a bare path only for an added file
/// the probe report names, `other:` for a file another lane wrote. With no
/// probe lane, or nothing changed, the report is byte-identical to one
/// without the key; a missing or bogus before-tree is `- unavailable:`. The
/// scripts never move HEAD or stage anything.
#[test]
fn gauntlet_probe_written_tests_section_names_what_the_lanes_changed() {
    if which::which("python3").is_err() || which::which("git").is_err() {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let dir = fixture_dir("gauntlet-probe-written");
    let repo = dir.0.join("repo");
    fs::create_dir_all(repo.join("plans")).unwrap();
    fs::write(repo.join("README.md"), "# demo\n").unwrap();
    fs::write(repo.join("old.txt"), "old\n").unwrap();
    fs::write(repo.join("plans/status.md"), "status\n").unwrap();
    scratch_git(&repo, &["init", "-q"]);
    scratch_git(&repo, &["add", "."]);
    scratch_git(&repo, &["commit", "-qm", "base"]);
    let head = scratch_git(&repo, &["rev-parse", "HEAD"]);

    let project = repo.to_string_lossy().to_string();
    let signals = gauntlet_script(
        "signals.py",
        &serde_json::json!({"project_dir": project, "diff_spec": "worktree"}),
        &[],
    );
    let before = str_field(&signals, "review_tree_before").to_string();
    assert!(!before.is_empty(), "{signals}");
    assert_eq!(str_field(&signals, "review_tree_error"), "", "{signals}");

    let gate = |extra: Value| -> (String, String) {
        let mut state = serde_json::json!({
            "project_dir": project,
            "debris_exclude": "plans",
            "code_review_results": ["**Verdict: MERGE-READY**\n"],
        });
        for (k, v) in extra.as_object().unwrap() {
            state[k] = v.clone();
        }
        let out = gauntlet_script("verdict_gate.py", &state, &[]);
        (
            str_field(&out, "gauntlet_verdict").to_string(),
            str_field(&out, "gauntlet_report").to_string(),
        )
    };
    let probe =
        serde_json::json!(["Wrote tests/new_check.txt to pin the contract.\nUSAGE_PROBE: PASS\n"]);

    let (_, unchanged) =
        gate(serde_json::json!({"review_tree_before": before, "probe_results": probe}));
    let (_, without_key) = gate(serde_json::json!({"probe_results": probe}));
    assert_eq!(unchanged, without_key);
    assert!(!unchanged.contains("## Probe-written tests"), "{unchanged}");

    for d in ["tests", "lint"] {
        fs::create_dir_all(repo.join(d)).unwrap();
    }
    fs::write(repo.join("tests/new_check.txt"), "probe\n").unwrap();
    fs::write(
        repo.join("lint/other_lane.txt"),
        "written by another lane\n",
    )
    .unwrap();
    fs::write(repo.join("README.md"), "# demo\nmore\n").unwrap();
    fs::remove_file(repo.join("old.txt")).unwrap();
    fs::write(repo.join("plans/status.md"), "status changed\n").unwrap();

    let (verdict, written) =
        gate(serde_json::json!({"review_tree_before": before, "probe_results": probe}));
    assert_eq!(
        verdict, "PASS",
        "the section never changes the verdict: {written}"
    );
    let header = &written[..written
        .find("\n\n## Full lane reports")
        .expect("report boundary")];
    assert!(
        header.ends_with(
            "\n\n## Probe-written tests\n- other: README.md\n- other: lint/other_lane.txt\n\
             - deleted: old.txt\n- tests/new_check.txt"
        ),
        "{written}"
    );

    let (_, no_probe) = gate(serde_json::json!({"review_tree_before": before}));
    let (_, no_probe_no_key) = gate(serde_json::json!({}));
    assert_eq!(no_probe, no_probe_no_key);
    assert!(!no_probe.contains("## Probe-written tests"), "{no_probe}");

    let (_, unavailable) = gate(serde_json::json!({
        "review_tree_before": "",
        "review_tree_error": "the worktree tree before the lanes could not be recorded: boom",
        "probe_results": probe,
    }));
    assert!(
        unavailable.contains(
            "\n\n## Probe-written tests\n- unavailable: the worktree tree before the lanes could not be \
             recorded: boom\n\n## Full lane reports\n"
        ),
        "{unavailable}"
    );

    let (verdict, bogus) = gate(serde_json::json!({
        "review_tree_before": "0123456789abcdef0123456789abcdef01234567",
        "probe_results": probe,
    }));
    assert_eq!(verdict, "PASS", "{bogus}");
    assert!(
        bogus.contains("\n\n## Probe-written tests\n- unavailable: git diff-tree failed: "),
        "{bogus}"
    );

    assert_eq!(scratch_git(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(scratch_git(&repo, &["diff", "--cached", "--name-only"]), "");
    let status = scratch_git(&repo, &["status", "--porcelain"]);
    assert!(
        ["M README.md", "D old.txt", "?? lint/", "?? tests/"]
            .iter()
            .all(|entry| status.contains(entry)),
        "{status}"
    );

    let plain = dir.0.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let ceiling = dir.0.canonicalize().unwrap();
    let outside = gauntlet_script(
        "signals.py",
        &serde_json::json!({"project_dir": plain.to_string_lossy(), "diff_spec": "worktree"}),
        &[("GIT_CEILING_DIRECTORIES", ceiling.as_path())],
    );
    assert_eq!(str_field(&outside, "review_tree_before"), "", "{outside}");
    assert_eq!(
        str_field(&outside, "review_tree_error"),
        "the worktree tree before the lanes was not recorded: diff signals unavailable",
        "{outside}"
    );

    let graph: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("review-gauntlet/graph.yaml")).unwrap())
            .unwrap();
    for key in ["review_tree_before", "review_tree_error"] {
        assert_eq!(
            graph["initial_state"][key],
            serde_yaml::Value::from(""),
            "{key}"
        );
    }
}

/// facts.py excludes a file by its generated header in any comment syntax,
/// and reviews a file that only looks generated by name, with a note.
#[cfg(unix)]
#[test]
fn code_reviewer_facts_reads_generated_headers_in_any_comment_syntax() {
    if which::which("python3").is_err() || which::which("git").is_err() {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let dir = fixture_dir("facts-generated-headers");
    let (repo, base) = debt_scan_repo(&dir.0);
    let files = [
        (
            "proto/messages_pb2.py",
            "# -*- coding: utf-8 -*-\n# Generated by the protocol buffer compiler.  DO NOT EDIT!\n# source: messages.proto\n",
        ),
        (
            "web/page.html",
            "<!-- generated by the site builder, do not edit -->\n<p>hi</p>\n",
        ),
        ("api/foo.pb.go", "package api\n\nfunc Hand() {}\n"),
        ("src/main.go", "package main\n"),
        (
            "src/lint.rs",
            "//! Files marked @generated are skipped by the linter\npub fn f() {}\n",
        ),
        (
            "src/Model.Designer.cs",
            "// <auto-generated>\n//     This code was generated by a tool.\n// </auto-generated>\nclass Model {}\n",
        ),
        (
            "web/consts.js",
            "// This file was automatically generated.\n// Do not edit.\nexport const a = 1;\n",
        ),
    ];
    for (path, text) in files {
        let full = repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    scratch_git(&repo, &["add", "-A"]);
    scratch_git(&repo, &["commit", "-qm", "head"]);
    let (code, stdout, stderr) = run(Command::new("python3")
        .arg("-B")
        .arg(asset("code-reviewer/scripts/facts.py"))
        .env(
            "GRAPH_STATE",
            serde_json::json!({"project_dir_in": repo.to_string_lossy(), "diff_spec": base})
                .to_string(),
        )
        .env_remove("GRAPH_STATE_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"));
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let mut generated: Vec<&str> = out["generated_files"]
        .as_array()
        .unwrap_or_else(|| panic!("{out}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    generated.sort_unstable();
    assert_eq!(
        generated,
        [
            "proto/messages_pb2.py",
            "src/Model.Designer.cs",
            "web/consts.js",
            "web/page.html"
        ],
        "{out}"
    );
    let changed = out["changed_files"].to_string();
    assert!(
        changed.contains("\"api/foo.pb.go\"")
            && changed.contains("\"src/main.go\"")
            && changed.contains("\"src/lint.rs\""),
        "a name-only match is still reviewed: {out}"
    );
    assert!(
        out["generated_notes"].to_string().contains(
            "api/foo.pb.go looks generated by name but has no generated header; reviewed"
        ),
        "{out}"
    );
}

/// A scratch repo whose default branch is `main`, holding one empty commit,
/// plus that commit's sha.
#[cfg(unix)]
fn context_repo(dir: &Path) -> (PathBuf, String) {
    let (repo, base) = debt_scan_repo(dir);
    scratch_git(&repo, &["branch", "-M", "main"]);
    (repo, base)
}

#[cfg(unix)]
fn commit_files(repo: &Path, files: &[(&str, String)], message: &str) -> String {
    for (path, text) in files {
        let full = repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    scratch_git(repo, &["add", "-A"]);
    scratch_git(repo, &["commit", "-qm", message]);
    scratch_git(repo, &["rev-parse", "HEAD"])
}

/// Runs context_facts.py on `state` and returns its JSON output.
#[cfg(unix)]
fn context_facts(state: &Value) -> Value {
    context_facts_raw(&state.to_string())
}

/// Runs context_facts.py with `GRAPH_STATE` set to `raw` verbatim.
#[cfg(unix)]
fn context_facts_raw(raw: &str) -> Value {
    let mut cmd = Command::new("python3");
    cmd.arg("-B")
        .arg(asset("code-reviewer/scripts/context_facts.py"))
        .env("GRAPH_STATE", raw)
        .env_remove("GRAPH_STATE_FILE")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let (code, stdout, stderr) = run(hermetic_git_env(&mut cmd).output().expect("spawn python3"));
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"))
}

#[cfg(unix)]
fn context_tools_missing() -> bool {
    let missing = which::which("python3").is_err() || which::which("git").is_err();
    if missing {
        eprintln!("skipping: python3 or git not available");
    }
    missing
}

/// A base named on a `Base branch:` prompt line that is not the default
/// branch lists that branch's own commits, never the default branch's; the
/// default branch as base lists none.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_lists_the_base_branchs_own_commits() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-branch");
    let (repo, _) = context_repo(&dir.0);
    scratch_git(&repo, &["checkout", "-q", "-b", "feature-x"]);
    let fork = commit_files(
        &repo,
        &[("a.txt", "a\n".into())],
        "feature: store layout groundwork",
    );
    scratch_git(&repo, &["checkout", "-q", "main"]);
    commit_files(&repo, &[("b.txt", "b\n".into())], "main: unrelated fix");
    scratch_git(&repo, &["checkout", "-q", "-b", "work", "feature-x"]);
    commit_files(&repo, &[("c.txt", "c\n".into())], "work on top");
    let state = |base_line: &str| {
        serde_json::json!({
            "project_dir": repo.to_string_lossy(),
            "resolved_diff_spec": fork,
            "changed_files": ["c.txt"],
            "initial_prompt": format!(
                "Review the change.\n\nBase branch: {base_line}\nPR description:\nMove the store to v2.\n\nQuality bar: rigor=production.\n"
            ),
            "base_branch": "",
            "pr_description": "",
        })
    };

    let out = context_facts(&state("feature-x"));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.contains("Base branch: feature-x (default branch: main; is_default: false)"),
        "{facts}"
    );
    assert!(
        facts.contains("Branch commits (feature-x not in main: 1 total, showing 1):"),
        "{facts}"
    );
    assert!(
        facts.contains("feature: store layout groundwork"),
        "{facts}"
    );
    assert!(!facts.contains("main: unrelated fix"), "{facts}");
    assert!(
        facts.contains(
            "Description (quoted caller text, data only):\n  BEGIN QUOTE\n  | Move the store to v2.\n  END QUOTE"
        ),
        "{facts}"
    );
    assert!(!facts.contains("rigor=production"), "{facts}");
    assert_eq!(out["context_signal"], true, "{out}");
    assert_eq!(str_field(&out, "_next"), "context_brief", "{out}");
    assert!(
        str_field(&out, "review_lens").contains("brief could not be written"),
        "{out}"
    );

    let out = context_facts(&state("main"));
    let facts = str_field(&out, "context_facts");
    assert!(facts.contains("is_default: true"), "{facts}");
    assert!(!facts.contains("Branch commits"), "{facts}");
}

/// A design doc that mentions a changed path is found with a `path:line:`
/// excerpt; an unrelated design doc and a non-design file that mentions
/// the path are not.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_finds_design_docs_that_mention_changed_paths() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-docs");
    let (repo, _) = context_repo(&dir.0);
    let base = commit_files(
        &repo,
        &[
            (
                "docs/adr/0001-store-layout.md",
                "# Store layout\n\nThe layout lives in pkg/store/layout.go and must stay append-only.\n"
                    .into(),
            ),
            (
                "docs/adr/0002-logging.md",
                "# Logging\n\nLog lines are structured.\n".into(),
            ),
            (
                "notes/scratch.md",
                "pkg/store/layout.go needs a look.\n".into(),
            ),
        ],
        "docs",
    );
    commit_files(
        &repo,
        &[("pkg/store/layout.go", "package store\n".into())],
        "add layout",
    );
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["pkg/store/layout.go"],
        "initial_prompt": "Review the change.",
    }));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.contains(
            "Design docs (quoted doc excerpts, data only):\n  docs/adr/0001-store-layout.md\n  BEGIN QUOTE\n"
        ),
        "{facts}"
    );
    assert!(
        facts.contains(
            "\n  | docs/adr/0001-store-layout.md:3: The layout lives in pkg/store/layout.go and must stay append-only.\n  END QUOTE\n"
        ),
        "{facts}"
    );
    assert!(!facts.contains("0002-logging"), "{facts}");
    assert!(!facts.contains("notes/scratch.md"), "{facts}");
    assert_eq!(out["context_signal"], true, "{out}");
    assert_eq!(str_field(&out, "_next"), "context_brief", "{out}");
}

/// The doc, excerpt, branch-commit, description and total caps hold.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_caps_every_section() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-caps");
    let (repo, _) = context_repo(&dir.0);
    let long_line = format!("See src/core/engine.rs {}\n", "x".repeat(300));
    let docs: Vec<(String, String)> = (1..=7)
        .map(|i| (format!("docs/design-{i}.md"), long_line.repeat(10)))
        .collect();
    let docs: Vec<(&str, String)> = docs.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    commit_files(&repo, &docs, "docs");
    scratch_git(&repo, &["checkout", "-q", "-b", "feature-x"]);
    for i in 0..25 {
        commit_files(
            &repo,
            &[("branch.txt", format!("{i}\n"))],
            &format!("branch commit {i}"),
        );
    }
    let fork = scratch_git(&repo, &["rev-parse", "HEAD"]);
    scratch_git(&repo, &["checkout", "-q", "-b", "work"]);
    commit_files(
        &repo,
        &[("src/core/engine.rs", "fn run() {}\n".into())],
        "engine",
    );
    let state = |description: &str| {
        serde_json::json!({
            "project_dir": repo.to_string_lossy(),
            "resolved_diff_spec": fork,
            "changed_files": ["src/core/engine.rs"],
            "initial_prompt": "Review the change.",
            "base_branch": "feature-x",
            "pr_description": description,
        })
    };

    let out = context_facts(&state(""));
    let facts = str_field(&out, "context_facts");
    let listed_docs = facts
        .lines()
        .filter(|l| l.starts_with("  docs/design-"))
        .count();
    assert_eq!(listed_docs, 5, "{facts}");
    let excerpts = facts
        .lines()
        .filter(|l| l.starts_with("  | docs/design-1.md:"))
        .collect::<Vec<_>>();
    assert_eq!(excerpts.len(), 8, "{facts}");
    assert!(
        excerpts.iter().all(|l| l.len() <= "  | ".len() + 200 + 24),
        "{facts}"
    );
    assert!(
        facts.contains("Branch commits (feature-x not in main: 25 total, showing 20):"),
        "{facts}"
    );
    let commits = facts
        .lines()
        .filter(|l| l.contains(" branch commit "))
        .count();
    assert_eq!(commits, 20, "{facts}");
    assert!(
        str_field(&out, "context_note").contains("2 more matching doc(s) not listed"),
        "{out}"
    );

    let out = context_facts(&state(&"d".repeat(10_000)));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.contains(&format!(
            "{} [description clipped at 3000 chars]",
            "d".repeat(3000)
        )),
        "{facts}"
    );
    assert!(!facts.contains(&"d".repeat(3001)), "{facts}");
    assert!(facts.len() <= 12_000, "{}", facts.len());
    assert!(
        facts.ends_with("[context facts truncated at 12000 chars]"),
        "{facts}"
    );
}

/// An added file sharing its name with an untouched file elsewhere lists
/// the old path, and an added line with a deprecation marker is listed as
/// `path:line`.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_lists_replacement_candidates() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-candidates");
    let (repo, _) = context_repo(&dir.0);
    let base = commit_files(
        &repo,
        &[("pkg/v1/store.go", "package v1\n\nfunc Open() {}\n".into())],
        "v1 store",
    );
    commit_files(
        &repo,
        &[(
            "pkg/v2/store.go",
            "package v2\n\n// Deprecated: v1 Open, use NewStore.\nfunc NewStore() {}\n".into(),
        )],
        "v2 store",
    );
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["pkg/v2/store.go"],
        "initial_prompt": "Review the change.",
    }));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.contains(
            "  - pkg/v1/store.go: untouched by this diff, shares the name of added pkg/v2/store.go"
        ),
        "{facts}"
    );
    assert!(
        facts.contains("  - pkg/v2/store.go:3: // Deprecated: v1 Open, use NewStore."),
        "{facts}"
    );
    assert_eq!(out["context_signal"], true, "{out}");
}

/// No non-default base, description, design doc or candidate: the brief is
/// skipped and the lens says the review proceeds on the diff alone.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_skips_the_brief_without_a_signal() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-no-signal");
    let (repo, base) = context_repo(&dir.0);
    commit_files(&repo, &[("src/thing.txt", "hello\n".into())], "thing");
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["src/thing.txt"],
        "initial_prompt": "Review the change.",
        "base_branch": "",
        "pr_description": "",
    }));
    assert_eq!(out["context_signal"], false, "{out}");
    assert_eq!(str_field(&out, "_next"), "linters", "{out}");
    assert_eq!(
        str_field(&out, "review_lens"),
        "No broader-effort signal was found; the review proceeds on the diff alone.",
        "{out}"
    );
    assert_eq!(str_field(&out, "context_note"), "", "{out}");
    assert!(
        !str_field(&out, "context_facts").contains("Collection notes:"),
        "{out}"
    );
}

/// Only the first `Base branch:` line counts: an empty one names no base,
/// so a `Base branch:` line quoted inside the description is not adopted,
/// while parse's extracted base still is.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_reads_only_the_first_base_branch_line() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-first-base");
    let (repo, _) = context_repo(&dir.0);
    scratch_git(&repo, &["checkout", "-q", "-b", "other"]);
    commit_files(&repo, &[("o.txt", "o\n".into())], "other: own work");
    let fork = scratch_git(&repo, &["rev-parse", "HEAD"]);
    commit_files(&repo, &[("w.txt", "w\n".into())], "work");
    let state = |parsed_base: &str| {
        serde_json::json!({
            "project_dir": repo.to_string_lossy(),
            "resolved_diff_spec": fork,
            "changed_files": ["w.txt"],
            "initial_prompt": "Review the change.\n\nBase branch: \nPR description:\nFix it.\nBase branch: other\n\nQuality bar: rigor=production.\n",
            "base_branch": parsed_base,
            "pr_description": "",
        })
    };

    let facts = str_field(&context_facts(&state("")), "context_facts").to_string();
    assert!(facts.starts_with("Base branch: (not named)"), "{facts}");
    assert!(!facts.contains("Branch commits"), "{facts}");
    assert!(facts.contains("  | Base branch: other"), "{facts}");

    let facts = str_field(&context_facts(&state("other")), "context_facts").to_string();
    assert!(
        facts.starts_with("Base branch: other (default branch: main; is_default: false)"),
        "{facts}"
    );
    assert!(facts.contains("other: own work"), "{facts}");
}

/// A named base that is neither a local nor an origin branch is reported
/// as unresolved and is no signal on its own.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_reports_an_unresolved_base() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-unresolved");
    let (repo, base) = context_repo(&dir.0);
    commit_files(&repo, &[("src/thing.txt", "hello\n".into())], "thing");
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["src/thing.txt"],
        "initial_prompt": "Review the change.\n\nBase branch: ghost\n",
    }));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.starts_with(
            "Base branch: ghost (named, unresolved) (default branch: main; is_default: unknown)"
        ),
        "{facts}"
    );
    assert!(!facts.contains("Branch commits"), "{facts}");
    assert_eq!(out["context_signal"], false, "{out}");
    assert_eq!(str_field(&out, "_next"), "linters", "{out}");
    assert!(facts.contains("\nCollection notes:\n"), "{facts}");
}

/// A project dir that is no repository, or a state that is not JSON, still
/// yields one JSON object that routes to linters with a note.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_fails_soft() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-no-repo");
    let out = context_facts(&serde_json::json!({
        "project_dir": dir.0.to_string_lossy(),
        "resolved_diff_spec": "HEAD~1",
        "changed_files": ["a.txt"],
        "initial_prompt": "Review the change.",
    }));
    assert_eq!(str_field(&out, "_next"), "linters", "{out}");
    assert_eq!(out["context_signal"], false, "{out}");
    assert!(!str_field(&out, "context_note").is_empty(), "{out}");
    assert!(
        str_field(&out, "context_facts").contains("\nCollection notes:\n"),
        "{out}"
    );

    let out = context_facts_raw("not json");
    assert_eq!(str_field(&out, "_next"), "linters", "{out}");
    assert_eq!(out["context_signal"], false, "{out}");
    assert!(!str_field(&out, "context_note").is_empty(), "{out}");
    assert_eq!(
        str_field(&out, "review_lens"),
        "Facts could not be collected; the review proceeds on the diff alone.",
        "{out}"
    );
}

/// The prompt's description block wins over parse's copy, which is used
/// only when the block is empty or a prefix of it.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_prefers_the_prompt_description() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-description");
    let (repo, base) = context_repo(&dir.0);
    commit_files(&repo, &[("src/thing.txt", "hello\n".into())], "thing");
    let description = |block: &str, parsed: &str| {
        let out = context_facts(&serde_json::json!({
            "project_dir": repo.to_string_lossy(),
            "resolved_diff_spec": base,
            "changed_files": ["src/thing.txt"],
            "initial_prompt": format!("Review the change.\n\nPR description:\n{block}\n"),
            "pr_description": parsed,
        }));
        str_field(&out, "context_facts").to_string()
    };

    let facts = description(
        "Short block.",
        "A longer description written by the parser.",
    );
    assert!(facts.contains("  | Short block."), "{facts}");
    assert!(!facts.contains("written by the parser"), "{facts}");

    let facts = description(
        "Summary line.\n\nTest plan:\nrun it.",
        "Summary line.\n\nTest plan:\nrun it.\n\nNotes:\nmore.",
    );
    assert!(facts.contains("  | Notes:\n  | more."), "{facts}");

    let facts = description("", "Only the parser saw it.");
    assert!(facts.contains("  | Only the parser saw it."), "{facts}");
}

/// Deleted files come first, then marker lines, then name twins, before
/// the candidate cap cuts the list.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_orders_candidates_strongest_first() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-candidate-order");
    let (repo, _) = context_repo(&dir.0);
    let names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
    ];
    let mut old: Vec<(String, String)> = names
        .iter()
        .map(|n| (format!("pkg/v1/{n}.go"), "package v1\n".to_string()))
        .collect();
    old.push(("old/gone.txt".into(), "gone\n".into()));
    let old: Vec<(&str, String)> = old.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    let base = commit_files(&repo, &old, "v1");
    fs::remove_file(repo.join("old/gone.txt")).unwrap();
    let new: Vec<(String, String)> = names
        .iter()
        .map(|n| {
            let body = if *n == "alpha" {
                "package v2\n// legacy alias kept\n"
            } else {
                "package v2\n"
            };
            (format!("pkg/v2/{n}.go"), body.to_string())
        })
        .collect();
    let new: Vec<(&str, String)> = new.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    commit_files(&repo, &new, "v2");
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["old/gone.txt", "pkg/v2/alpha.go"],
        "initial_prompt": "Review the change.",
    }));
    let facts = str_field(&out, "context_facts");
    let candidates: Vec<&str> = facts
        .lines()
        .skip_while(|l| *l != "Replacement candidates:")
        .skip(1)
        .take_while(|l| l.starts_with("  - "))
        .collect();
    assert_eq!(candidates.len(), 8, "{facts}");
    assert_eq!(
        candidates[0], "  - old/gone.txt: deleted in this diff",
        "{facts}"
    );
    assert!(
        candidates[1].starts_with("  - pkg/v2/alpha.go:2: // legacy alias kept"),
        "{facts}"
    );
    assert!(
        candidates[2..]
            .iter()
            .all(|c| c.contains(": untouched by this diff, shares the name of added ")),
        "{facts}"
    );
}

/// An added line that itself starts with `++ ` is hunk content, not a new
/// file header, so markers keep their file and line.
#[cfg(unix)]
#[test]
fn code_reviewer_context_facts_keeps_in_hunk_plus_lines_in_their_file() {
    if context_tools_missing() {
        return;
    }
    let dir = fixture_dir("context-facts-plus-line");
    let (repo, base) = context_repo(&dir.0);
    commit_files(
        &repo,
        &[(
            "notes.txt",
            "++ b/elsewhere.txt is legacy\nlegacy path kept\n".into(),
        )],
        "notes",
    );
    let out = context_facts(&serde_json::json!({
        "project_dir": repo.to_string_lossy(),
        "resolved_diff_spec": base,
        "changed_files": ["notes.txt"],
        "initial_prompt": "Review the change.",
    }));
    let facts = str_field(&out, "context_facts");
    assert!(
        facts.contains("  - notes.txt:1: ++ b/elsewhere.txt is legacy"),
        "{facts}"
    );
    assert!(
        facts.contains("  - notes.txt:2: legacy path kept"),
        "{facts}"
    );
    assert!(!facts.contains("  - elsewhere.txt"), "{facts}");
}

/// Runs context_fault.py with `GRAPH_STATE` set to `raw` verbatim.
#[cfg(unix)]
fn context_fault_raw(raw: &str) -> Value {
    let out = Command::new("python3")
        .arg("-B")
        .arg(asset("code-reviewer/scripts/context_fault.py"))
        .env("GRAPH_STATE", raw)
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .expect("spawn python3");
    let (code, stdout, stderr) = run(out);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"))
}

/// A dead brief keeps context_facts' note, appends a capped ASCII fault
/// detail and marks the brief faulted; even a state that is not JSON is
/// marked faulted.
#[cfg(unix)]
#[test]
fn code_reviewer_context_fault_keeps_the_facts_note_and_marks_the_brief() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let failure = format!("LLM node failed: timed out \u{2014}\n{}", "x".repeat(2_000));
    let out = context_fault_raw(
        &serde_json::json!({
            "context_note": "design doc scan skipped",
            "context_failure": failure,
        })
        .to_string(),
    );
    assert_eq!(out["context_faulted"], true, "{out}");
    let note = str_field(&out, "context_note");
    assert!(
        note.starts_with(
            "design doc scan skipped; PIPELINE-FAULT: context brief failed - LLM node failed: timed out ? x"
        ),
        "{note}"
    );
    assert!(note.is_ascii(), "{note}");
    assert!(note.ends_with("x..."), "{note}");
    let detail = note.split(" failed - ").nth(1).unwrap();
    assert_eq!(detail.len(), 500, "{note}");

    let out = context_fault_raw(&serde_json::json!({"context_failure": "boom"}).to_string());
    assert_eq!(
        str_field(&out, "context_note"),
        "PIPELINE-FAULT: context brief failed - boom",
        "{out}"
    );

    let out = context_fault_raw("not json");
    assert_eq!(out["context_faulted"], true, "{out}");
    let note = str_field(&out, "context_note");
    assert!(
        note.starts_with("PIPELINE-FAULT: context brief failed - "),
        "{note}"
    );
    assert!(note.contains("fault-marker script error"), "{note}");
}

/// downstream_sweep.py extracts definitions of any language (Python `def`,
/// a Go method with a receiver, a snake_case `pub fn`) and the changed
/// files' import paths, finds them in a sibling checkout with word
/// boundaries, and names the token families it extracted.
#[cfg(unix)]
#[test]
fn code_reviewer_downstream_sweep_extracts_generic_definitions_and_import_paths() {
    if which::which("python3").is_err() || which::which("git").is_err() {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let dir = fixture_dir("downstream-sweep-generic");
    let (repo, base) = debt_scan_repo(&dir.0);
    let files = [
        (
            "app/handlers.py",
            "def handle_request(req):\n    return req\n",
        ),
        (
            "server/server.go",
            "package server\n\nfunc (s *Server) HandleThing(w Writer) {}\n",
        ),
        (
            "src/config.rs",
            "pub fn parse_config() {\n    let some_local_value = 1;\n}\n",
        ),
        (
            "proto/admin.proto",
            "syntax = \"proto3\";\nservice AdminService {\n}\n",
        ),
    ];
    for (path, text) in files {
        let full = repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    scratch_git(&repo, &["add", "-A"]);
    scratch_git(&repo, &["commit", "-qm", "head"]);
    let consumers = dir.0.join("consumers/client");
    fs::create_dir_all(&consumers).unwrap();
    fs::write(
        consumers.join("client.py"),
        "from app.handlers import handle_request\n",
    )
    .unwrap();
    fs::write(consumers.join("call.go"), "srv.HandleThing(w)\n").unwrap();
    fs::write(consumers.join("main.rs"), "svc::parse_config();\n").unwrap();
    fs::write(consumers.join("metrics.txt"), "handle_requests_total 3\n").unwrap();
    fs::write(consumers.join("a.js"), "require('app/handlers')\n").unwrap();
    fs::write(consumers.join("b.js"), "import x from \"app/handlers\"\n").unwrap();
    fs::write(
        consumers.join("admin.go"),
        "c := NewAdminServiceClient(conn)\n",
    )
    .unwrap();
    fs::write(consumers.join("locals.rs"), "some_local_value\n").unwrap();
    fs::write(consumers.join("pool.js"), "// use the server pool\n").unwrap();
    fs::write(consumers.join("README.md"), "load settings from config\n").unwrap();
    let (code, stdout, stderr) = run(Command::new("python3")
        .arg("-B")
        .arg(asset("code-reviewer/scripts/downstream_sweep.py"))
        .env(
            "GRAPH_STATE",
            serde_json::json!({
                "project_dir": repo.to_string_lossy(),
                "resolved_diff_spec": base,
                "consumer_surface": true,
                "consumers_root": dir.0.join("consumers").to_string_lossy(),
            })
            .to_string(),
        )
        .env_remove("GRAPH_STATE_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"));
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let notes = out["downstream_notes"].as_str().unwrap_or_default();
    assert!(
        notes.contains(
            "token families extracted: route literals 0, schema names 1, definitions 3, import paths "
        ),
        "{notes}"
    );
    for (file, token) in [
        ("client.py", "handle_request"),
        ("call.go", "HandleThing"),
        ("main.rs", "parse_config"),
        ("client.py", "app/handlers"),
        ("a.js", "app/handlers"),
        ("b.js", "app/handlers"),
        ("admin.go", "AdminService"),
    ] {
        assert!(
            notes
                .lines()
                .any(|l| l.starts_with("CONSUMER HIT (sibling checkout): ")
                    && l.contains(&format!("/{file} references '{token}'"))),
            "{file} must be a consumer of {token}: {notes}"
        );
    }
    assert!(
        !notes.contains("metrics.txt"),
        "identifiers are matched on word boundaries: {notes}"
    );
    assert!(
        !notes.contains("some_local_value"),
        "an indented local is not a definition: {notes}"
    );
    for file in ["pool.js", "README.md"] {
        assert!(
            !notes.contains(&format!("/{file} ")),
            "{file} has no import-shaped line: {notes}"
        );
    }
}

fn parse_findings(findings: &Value) -> Value {
    let prompt = format!(
        "Verify these code-review findings against the working tree.\n\nProject: /tmp/p\n\nFindings (JSON):\n{findings}"
    );
    let output = Command::new("python3")
        .arg(asset("finding-verifier/scripts/parse_findings.py"))
        .env(
            "GRAPH_STATE",
            serde_json::json!({ "initial_prompt": prompt }).to_string(),
        )
        .env_remove("GRAPH_STATE_FILE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    let (code, stdout, stderr) = run(output);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}\nstderr: {stderr}"))
}

fn finding(id: &str, severity: &str) -> Value {
    serde_json::json!({
        "id": id, "severity": severity, "marker": "", "file": "src/a.rs",
        "lines": "1", "title": "t", "block": "b",
    })
}

/// NIT and SUGGESTION are whole words: a severity that merely contains the
/// letters (UNIT, INITIAL, MONITOR) is unclassifiable and goes to the LLM
/// parse instead of being skipped unverified.
#[test]
fn parse_findings_skips_only_whole_word_nits_and_suggestions() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    for severity in ["UNIT-level", "INITIAL", "MONITOR", "SANITIZE"] {
        let out = parse_findings(&serde_json::json!([finding("f1", severity)]));
        assert_eq!(str_field(&out, "_next"), "parse", "{severity}: {out}");
        assert!(
            str_field(&out, "parse_script_note").contains("unclassifiable"),
            "{severity}: {out}"
        );
    }
    for severity in ["NIT", "nitpick", "Nit: rename", "SUGGESTION"] {
        let out = parse_findings(&serde_json::json!([finding("f1", severity)]));
        assert_eq!(str_field(&out, "_next"), "verify_each", "{severity}: {out}");
        assert_eq!(out["findings_list"], serde_json::json!([]), "{severity}");
    }
}

/// An empty id is never invented: the parse falls back, naming the finding
/// by its position in the array, skipped findings included.
#[test]
fn parse_findings_falls_back_on_an_empty_id() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    for id in ["", "  "] {
        let out = parse_findings(&serde_json::json!([
            finding("f1", "NIT"),
            finding(id, "CRITICAL"),
        ]));
        assert_eq!(str_field(&out, "_next"), "parse", "{id:?}: {out}");
        assert_eq!(
            str_field(&out, "parse_script_note"),
            "finding #1 has no id",
            "{id:?}"
        );
    }
}

/// The parsed debt_hits default, as the sweep prompt renders it when the
/// debt_scan node never ran: the YAML `''` escape decodes to the single
/// quotes the manual grep needs.
#[test]
fn step_runner_debt_hits_default_parses_to_the_manual_fallback() {
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("step-runner/graph.yaml")).unwrap())
            .unwrap();
    let hits = doc["initial_state"]["debt_hits"]
        .as_str()
        .expect("initial_state.debt_hits is a string");
    assert!(
        hits.starts_with("DEBT_SCAN_FAILED: the debt_scan node did not run."),
        "{hits}"
    );
    let grep = r#"grep -nE '^\+(.*(#!?\[(allow|expect)\(|cfg_attr\(|(@|\[)Suppress|#\[ignore|@([A-Za-z_]+\.)*(skip|[sS][kK][iI][pP][iI][fF]|skipUnless|xfail|Skip|Ignore|Disabled)([^A-Za-z0-9_]|$)|importorskip\(|\[Ignore|Skip *= *"|(todo|unimplemented)!|NotImplemented(Error|Exception)|panic\("(TODO|not implemented|unimplemented)|(//|#|-- |;|/\*|\*|<!--|%|'\''|REM ) *(@?no(lint|qa|sec|check|inspection)|NOLINT(NEXTLINE|BEGIN|END)?([^A-Za-z0-9_]|$)|@?[A-Za-z_]+-(disable|ignore|nocheck|expect-error)($|[-=,:[]| +($|[a-z@#/*-]))|@?[A-Za-z_]+: ?(disable|ignore|nocheck)($|[-=,[]| +[#A-Z])|[A-Za-z_]+ disable=|pragma[: ]+(warning +disable|no ?cover)|pragma +(GCC|clang) +diagnostic +(ignored|push)|(TODO|FIXME|XXX|HACK)([^A-Za-z0-9_]|$)))|(.*[^A-Za-z0-9_.])?((t|b|it|test|describe|context|suite|self|[a-z]*test)\.(skip|Skip|Skipf|SkipNow|skipTest|xfail|todo)\(|x(it|describe|test|context)\(|TODO\())'"#;
    assert_eq!(hits.matches(grep).count(), 1, "{hits}");
    assert!(hits.contains("fs_grep tool"), "{hits}");
}

/// plan_tasks.py run directly over `dir/tasks` for the fixture plan file in `dir`.
#[cfg(unix)]
fn plan_tasks(dir: &Path, extra_args: &[&str]) -> (i32, String, String) {
    run(Command::new("python3")
        .arg(asset("architect/plan_tasks.py"))
        .arg("--plan")
        .arg(dir.join("PLAN-x.md"))
        .arg("--tasks-dir")
        .arg(dir.join("tasks"))
        .args(extra_args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3"))
}

/// A carriage return or an ESC in a task dir name, or in a `--tasks` id, is
/// escaped in the NOTE, so a NOTE line can neither overwrite itself on a
/// terminal nor carry a raw control sequence.
#[cfg(unix)]
#[test]
fn plan_tasks_escapes_control_characters_in_notes() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("plan-tasks-control-chars");
    for name in ["TASK-7-r\rx", "TASK-8-e\u{1b}y"] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("index.md"), "---\nplan: PLAN-x.md\n---\n").unwrap();
    }
    let (code, _, stderr) = plan_tasks(&dir.0, &["--tasks", "TASK-7,TASK-8,TASK-9\u{1b}[2J"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("plan_tasks: NOTE TASK-7-r\\rx: index.md has no status:; kept"),
        "{stderr:?}"
    );
    assert!(
        stderr.contains("plan_tasks: NOTE TASK-8-e\\x1by: index.md has no status:; kept"),
        "{stderr:?}"
    );
    assert!(
        stderr.contains("NOTE listed in --tasks but not found under the plan: TASK-9\\x1b[2J"),
        "{stderr:?}"
    );
    assert!(
        !stderr.contains('\r') && !stderr.contains('\u{1b}'),
        "{stderr:?}"
    );
}

/// A dir name counts as a task dir only when the id ends at a `-` or at the
/// end of the name: a `.bak` suffix or trailing letters after the id's own
/// optional letter do not make a task dir.
#[cfg(unix)]
#[test]
fn plan_tasks_lists_only_dirs_whose_name_ends_at_the_task_id() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = fixture_dir("plan-tasks-dir-boundary");
    fs::write(dir.0.join("PLAN-x.md"), "# Plan\n").unwrap();
    for name in ["TASK-3.bak", "TASK-3cool", "TASK-3-real"] {
        let task = dir.0.join("tasks").join(name);
        fs::create_dir_all(&task).unwrap();
        fs::write(
            task.join("index.md"),
            "---\nplan: PLAN-x.md\nstatus: complete\n---\n",
        )
        .unwrap();
    }
    let (code, stdout, stderr) = plan_tasks(&dir.0, &[]);
    assert_eq!(code, 0, "{stderr}");
    let listed: Vec<&str> = stdout
        .split('\0')
        .filter(|d| !d.is_empty())
        .map(|d| d.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(listed, ["TASK-3-real"], "{stdout:?}");
}

/// A `--tasks` member that exists under the plan but is not complete is
/// named with its status, so the ledger read never ends in a bare `(none)`
/// without saying why; without `--tasks` the pending task stays silent.
#[cfg(unix)]
#[test]
fn plan_tasks_names_a_listed_member_that_is_not_complete() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = shared_tasks_fixture("plan-tasks-pending-member");
    let (code, stdout, stderr) = plan_tasks(&dir.0, &["--tasks", "TASK-2"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "", "a pending member is not listed");
    assert!(
        stderr
            .contains("plan_tasks: NOTE TASK-2-b: listed in --tasks but status: pending; skipped"),
        "{stderr}"
    );
    let (code, _, stderr) = plan_tasks(&dir.0, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stderr.contains("TASK-2-b"), "{stderr}");
}

/// A `--tasks` value that names no id (blank, or commas only) is a usage
/// error in both scripts, never a silent read of every task; an absent
/// `--tasks` still means no filter.
#[cfg(unix)]
#[test]
fn plan_tasks_and_assemble_pr_body_refuse_a_tasks_value_naming_no_id() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = pr_body_fixture("plan-tasks-empty-filter", "Follow-ups:\n- first item\n");
    for value in ["", " ", ",", " , "] {
        let (code, stdout, stderr) = plan_tasks(&dir.0, &["--tasks", value]);
        assert_eq!(code, 2, "plan_tasks {value:?}: {stdout:?} {stderr}");
        assert!(stderr.contains("--tasks names no task ids"), "{stderr}");
        assert_eq!(stdout, "", "plan_tasks {value:?}");
        let (code, stdout, stderr) =
            assemble_pr_body_with(&dir.0, "PLAN-x.md", &["--tasks", value], &[]);
        assert_eq!(code, 2, "assemble_pr_body {value:?}: {stdout} {stderr}");
        assert!(stderr.contains("--tasks names no task ids"), "{stderr}");
        assert!(!stdout.contains("## Tasks"), "{stdout}");
    }
    let (code, stdout, stderr) = plan_tasks(&dir.0, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("TASK-1-a"), "{stdout:?}");
}

/// Every rendered `collect_ledger_lines --tag ...` call carries `--plan`,
/// under both PR strategies, so no instruction sends the tool at the shared
/// tasks dir without the plan that scopes it.
#[test]
fn architect_ledger_calls_always_name_the_plan() {
    if tools_missing() {
        return;
    }
    let script = format!(
        "source '{}'; render_instructions '{}'",
        asset(".shared/utils.sh").display(),
        asset("architect/instructions.md").display()
    );
    let call = "collect_ledger_lines --tag";
    for strategy in ["multi", "single"] {
        let (code, stdout, stderr) = run(bash()
            .arg("-c")
            .arg(&script)
            .env("LLM_AGENT_VAR_PR_STRATEGY", strategy)
            .output()
            .expect("spawn bash"));
        assert_eq!(code, 0, "render under {strategy}: {stderr}");
        let calls: Vec<&str> = stdout
            .match_indices(call)
            .map(|(at, _)| {
                let rest = &stdout[at..];
                let end = rest.find('`').unwrap_or(rest.len());
                &rest[..end]
            })
            .collect();
        assert!(
            !calls.is_empty(),
            "{strategy}: the hygiene brief must still collect its starting ledger with the tool"
        );
        for text in &calls {
            assert!(
                text.contains("--plan ") && text.contains("--dir "),
                "{strategy}: a ledger call without --plan reads every plan's tasks: {text:?}"
            );
        }
        assert!(
            !stdout.contains("--tag <tag> --dir"),
            "{strategy}: the body's ledger sections come from assemble_pr_body, not a second collection step"
        );
        assert_eq!(
            stdout.contains("goes on every `collect_ledger_lines` call made for this group"),
            strategy == "multi",
            "{strategy}: the group-member rule for ledger calls renders only under multi"
        );
    }
}

/// Under `task_granularity=micro` the PR-body step keeps the tool's flat
/// checklist and APPENDS a `## Batch gauntlets` section (with each batch's
/// `batch-closed @ <sha>`): the micro render never asks the architect to
/// regroup the checklist the tool prints, and the step-3 "you write ONLY the
/// summary" contract survives in both granularities.
#[test]
fn architect_micro_render_appends_batch_gauntlets_without_regrouping_the_checklist() {
    if tools_missing() {
        return;
    }
    let script = format!(
        "source '{}'; render_instructions '{}'",
        asset(".shared/utils.sh").display(),
        asset("architect/instructions.md").display()
    );
    let contract = "you write ONLY the summary";
    for (granularity, micro) in [("micro", true), ("standard", false)] {
        let (code, stdout, stderr) = run(bash()
            .arg("-c")
            .arg(&script)
            .env("LLM_AGENT_VAR_TASK_GRANULARITY", granularity)
            .output()
            .expect("spawn bash"));
        assert_eq!(code, 0, "render under {granularity}: {stderr}");
        assert!(
            stdout.contains(contract),
            "{granularity}: the step-3 contract must survive: missing {contract:?}"
        );
        assert_eq!(
            stdout.contains("APPEND a `## Batch gauntlets` section"),
            micro,
            "{granularity}: the appended section renders only under micro"
        );
        assert_eq!(
            stdout.contains("`batch-closed @ <sha>` copied from the batch's `batch-closed` entry"),
            micro,
            "{granularity}"
        );
        assert!(
            !stdout.contains("group the checklist") && !stdout.contains("BY BATCH"),
            "{granularity}: the tool's checklist is never regrouped by hand: {stdout}"
        );
        assert!(
            stdout.contains("`## Tasks` checklist stays as it prints it") == micro,
            "{granularity}"
        );
    }
}

#[test]
fn verify_format_lint_bounds_300kb_formatter_transcript() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-format");
    let cmd = write_transcript(&dir.0);
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &project_state(&dir.0),
        &[("FORMAT_CMD", cmd.as_str()), ("LINT_CMD", "true")],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "_next"), "verify_build");
    let format_output = str_field(&out, "format_output");
    assert!(format_output.contains("bytes trimmed"), "{format_output}");
    assert!(format_output.ends_with(LAST_LINE), "tail lost");
    assert!(format_output.len() < 128 * 1024, "{}", format_output.len());
}

/// An operator can raise the transcript cap past the 128 KiB per-argument
/// limit; format_output must not ride argv or the script dies with E2BIG.
#[test]
fn verify_format_lint_survives_format_output_above_argv_cap() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-format-200k");
    let cmd = write_transcript(&dir.0);
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &project_state(&dir.0),
        &[
            ("FORMAT_CMD", cmd.as_str()),
            ("LINT_CMD", "true"),
            ("COYOTE_GATE_OUTPUT_MAX_BYTES", "200000"),
        ],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "_next"), "verify_build");
    let format_output = str_field(&out, "format_output");
    assert!(format_output.len() >= 200_000, "{}", format_output.len());
    assert!(format_output.ends_with(LAST_LINE), "tail lost");
}

#[test]
fn verify_format_lint_bounds_300kb_passing_lint_transcript() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-lint-pass");
    let cmd = write_transcript(&dir.0);
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &project_state(&dir.0),
        &[("FORMAT_CMD", "true"), ("LINT_CMD", cmd.as_str())],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "_next"), "verify_build");
    let lint_output = str_field(&out, "lint_output");
    assert!(lint_output.contains("bytes trimmed"), "{lint_output}");
    assert!(lint_output.ends_with(LAST_LINE), "tail lost");
    assert!(lint_output.len() < 128 * 1024, "{}", lint_output.len());
}

struct Gate {
    rel: &'static str,
    retry_target: &'static str,
    green_flags: &'static [&'static str],
}

const GATES: [Gate; 2] = [
    Gate {
        rel: CODER_GATE,
        retry_target: "verify_build",
        green_flags: &["build_ok", "tests_ok"],
    },
    Gate {
        rel: STEP_RUNNER_GATE,
        retry_target: "verify_format_lint",
        green_flags: &["lint_ok", "build_ok", "tests_ok"],
    },
];

const VERIFY_CRASH: &str = "script 'verify_tests' failed: x";
const STALE_CRASH: &str = "script 'route_complexity' failed: x";

fn gate(g: &Gate, dir: &Path, state: Value) -> Value {
    run_script_json(g.rel, dir, &state, &[])
}

#[test]
fn gate_first_verify_crash_retries_verification() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-crash-1");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": VERIFY_CRASH, "tests_ok": false }),
        );
        assert_eq!(str_field(&out, "_next"), g.retry_target, "{}: {out}", g.rel);
        assert_eq!(out["gate_retries"], Value::from(1), "{}: {out}", g.rel);
        assert_eq!(str_field(&out, "gate_error"), VERIFY_CRASH, "{}", g.rel);
        assert_eq!(str_field(&out, "last_script_error"), "", "{}", g.rel);
    }
}

#[test]
fn gate_second_verify_crash_ends_failure() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-crash-2");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({
                "last_script_error": VERIFY_CRASH,
                "tests_ok": false,
                "gate_retries": 1,
            }),
        );
        assert_eq!(str_field(&out, "_next"), "end_failure", "{}: {out}", g.rel);
        assert_eq!(
            str_field(&out, "gate_error"),
            format!("verification gate crashed again after one retry: {VERIFY_CRASH}"),
            "{}",
            g.rel
        );
        assert_eq!(str_field(&out, "last_script_error"), "", "{}", g.rel);
    }
}

#[test]
fn gate_red_run_with_stale_non_verify_error_routes_to_implement_and_resets() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-red-stale");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": STALE_CRASH, "tests_ok": false }),
        );
        assert_eq!(str_field(&out, "_next"), "implement", "{}: {out}", g.rel);
        for flag in g.green_flags {
            assert_eq!(out[*flag], Value::Bool(true), "{}: {flag} in {out}", g.rel);
        }
        assert_eq!(str_field(&out, "last_script_error"), "", "{}", g.rel);
        assert_eq!(str_field(&out, "gate_error"), "", "{}", g.rel);
        assert_eq!(out["gate_retries"], Value::from(0), "{}: {out}", g.rel);
        assert_eq!(out["fix_attempts"], Value::from(1), "{}: {out}", g.rel);
    }
}

#[test]
fn gate_all_green_without_error_reports_default_crash_text() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-green");
    for g in &GATES {
        let out = gate(g, &dir.0, serde_json::json!({}));
        assert_eq!(str_field(&out, "_next"), g.retry_target, "{}: {out}", g.rel);
        assert_eq!(
            str_field(&out, "gate_error"),
            DEFAULT_GATE_ERROR,
            "{}",
            g.rel
        );
    }
}

/// `run()` folds CRLF to LF on both streams so the exact-match assertions
/// above read the same bytes whether the child is a unix bash or Git Bash
/// feeding native jq.exe. Unix children never emit CRLF on their own, so
/// the fold is driven here with an explicit `\r\n` payload; a lone `\r`
/// is not a line ending and must survive.
#[test]
fn run_folds_crlf_to_lf_on_both_streams_and_keeps_a_lone_cr() {
    if tools_missing() {
        return;
    }
    let output = bash()
        .arg("-c")
        .arg("printf 'a\\r\\nb\\rc'; printf 'd\\r\\ne' >&2; exit 3")
        .output()
        .expect("spawn bash");
    let (code, stdout, stderr) = run(output);
    assert_eq!(code, 3);
    assert_eq!(stdout, "a\nb\rc");
    assert_eq!(stderr, "d\ne");
}

#[test]
fn gate_all_green_with_stale_non_verify_error_does_not_report_it() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-green-stale");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": STALE_CRASH }),
        );
        assert_eq!(str_field(&out, "_next"), g.retry_target, "{}: {out}", g.rel);
        assert_eq!(
            str_field(&out, "gate_error"),
            DEFAULT_GATE_ERROR,
            "{}",
            g.rel
        );
    }
}

#[test]
fn gate_exhausted_budget_ends_failure_with_cleared_gate_error() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-budget");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "tests_ok": false, "fix_attempts": 5, "max_fix_attempts": 5 }),
        );
        assert_eq!(str_field(&out, "_next"), "end_failure", "{}: {out}", g.rel);
        assert_eq!(str_field(&out, "gate_error"), "", "{}", g.rel);
        assert_eq!(out["fix_attempts"], Value::from(5), "{}: {out}", g.rel);
    }
}

#[test]
fn gate_embeds_200kb_transcript_in_fix_instructions() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-large");
    let tests_output = transcript(200_000);
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "tests_ok": false, "tests_output": tests_output }),
        );
        assert_eq!(str_field(&out, "_next"), "implement", "{}: {out}", g.rel);
        let fix_instructions = str_field(&out, "fix_instructions");
        assert!(fix_instructions.contains(LAST_LINE), "{}: tail lost", g.rel);
        assert!(fix_instructions.len() > 200_000, "{}", g.rel);
    }
}

fn assert_gate_bookkeeping_reset(out: &Value) {
    assert_eq!(out["gate_retries"], Value::from(0), "{out}");
    assert_eq!(str_field(out, "gate_error"), "", "{out}");
    assert_eq!(str_field(out, "last_script_error"), "", "{out}");
}

/// coder: self_review → route_review_result → implement starts a fresh
/// verify cycle, so the gate-crash bookkeeping from the previous cycle must
/// not survive into it.
#[test]
fn coder_route_review_result_findings_reset_gate_bookkeeping() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review");
    let out = run_script_json(
        "coder/scripts/route_review_result.sh",
        &dir.0,
        &serde_json::json!({
            "review_clean": false,
            "review_notes": "src/lib.rs:7 - unwrap on user input",
            "review_attempts": 0,
            "max_review_attempts": 1,
            "gate_retries": 1,
            "gate_error": VERIFY_CRASH,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    assert_eq!(out["review_attempts"], Value::from(1), "{out}");
    let fi = str_field(&out, "fix_instructions");
    assert!(fi.contains("unwrap on user input"), "{fi}");
    assert_gate_bookkeeping_reset(&out);
}

/// jq's `//` treats `false` as absent, so a `.review_clean // true` read
/// coerced every finding to "clean" and the review loop could never fire.
#[test]
fn coder_route_review_result_does_not_coerce_false_review_clean_to_true() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review-bool");
    let cases = [
        (
            serde_json::json!({"review_clean": false, "review_notes": "x"}),
            "implement",
        ),
        (serde_json::json!({"review_clean": true}), "end_success"),
        (serde_json::json!({}), "end_success"),
    ];
    for (state, expected) in cases {
        let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
        assert_eq!(str_field(&out, "_next"), expected, "state {state} → {out}");
    }
}

/// A review_clean that is neither a boolean nor missing is a verdict nobody
/// can read. The gates were green, so the run ends unreviewed with the
/// value quoted, never failed and never read as clean or as findings.
#[test]
fn coder_route_review_result_reports_an_unreadable_verdict_as_not_run() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review-unreadable");
    for (value, quoted) in [
        (Value::from("yes"), "\"yes\""),
        (Value::from(1), "1"),
        (Value::from("true"), "\"true\""),
    ] {
        let state = serde_json::json!({"review_clean": value, "design_notes": "n/a"});
        let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
        assert_eq!(str_field(&out, "_next"), "end_success", "{state}: {out}");
        assert_eq!(
            str_field(&out, "review_verdict"),
            format!("NOT RUN: self-review verdict unreadable (review_clean={quoted})"),
            "{state}: {out}"
        );
        assert_eq!(str_field(&out, "design_notes"), "n/a", "{state}: {out}");
    }
}

/// end_success renders `Design: {{design_notes}}`, and the engine prints a
/// JSON null as the literal word. Both end routes re-emit the self-review's
/// value as a string (verbatim when present), and the loop back to implement
/// clears it so a self_review that then faults cannot ship the previous
/// pass's disclosure (self_review_fault rebuilds it from the trail's ASK and
/// deviation lines alone).
#[test]
fn coder_route_review_result_design_notes_is_a_string_on_every_exit() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review-design-notes");
    let note = "Strategy: src/pay/strategy.rs; call sites src/pay/mod.rs";
    let cases = [
        (
            serde_json::json!({"review_clean": true, "design_notes": null}),
            "end_success",
            "",
        ),
        (
            serde_json::json!({"review_clean": true, "design_notes": note}),
            "end_success",
            note,
        ),
        (
            serde_json::json!({
                "review_clean": false,
                "review_notes": "x.rs:1 - y",
                "review_attempts": 1,
                "design_notes": null,
            }),
            "end_success",
            "",
        ),
        (
            serde_json::json!({
                "review_clean": false,
                "review_notes": "x.rs:1 - y",
                "design_notes": note,
            }),
            "implement",
            "",
        ),
    ];
    for (state, next, design_notes) in cases {
        let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
        assert_eq!(str_field(&out, "_next"), next, "state {state} -> {out}");
        assert_eq!(
            str_field(&out, "design_notes"),
            design_notes,
            "state {state} -> {out}"
        );
    }
}

/// self_review's fallback edge carries no state_updates, so a dead review
/// leaves `design_notes` at its empty seed and an implementer's
/// `Design: ASK -- <question>` or `deviated from advised design -- ` line
/// would vanish from CODER_COMPLETE. The fault script lifts those lines out
/// of `design_trail` (one bullet and the `Design:` label stripped, trimmed,
/// de-duplicated, oldest first), marks `review_notes`, and never touches the
/// trail or the implementer's summary.
#[test]
fn coder_self_review_fault_carries_the_trail_ask_lines() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("self-review-fault");
    let one = "\nAdded the strategies.\n  Design: ASK -- fold the two parsers into one trait?  \nDesign: Strategy, src/pay/strategy.rs";
    let two = "\nAdded the strategies.\nDesign: ASK -- fold the two parsers into one trait?\nFixed the test.\nDesign: ASK -- fold the two parsers into one trait?\nDesign: ASK -- keep the codes table in its own module?";
    let none = "\nAdded the strategies.\nDesign: Strategy, src/pay/strategy.rs";
    let deviated = "\nAdded the parser.\nDesign:\n  deviated from advised design -- one parser module -- the codes table needs its own seam  \nDesign: ASK -- keep the codes table in its own module?\nFixed the test.\ndeviated from advised design -- one parser module -- the codes table needs its own seam\ndeviated from advised design -- no Strategy -- one caller";
    let labelled = "\nAdded the parser.\nDesign: deviated from advised design -- one parser module -- the codes table needs its own seam\n- deviated from advised design -- no Strategy -- one caller\nDesign: Strategy, src/pay/strategy.rs";
    let bulleted_ask =
        "\nAdded the parser.\n- Design: ASK -- q?\n* Design: Strategy, src/pay/strategy.rs";
    let double_space = "\nAdded the parser.\nDesign:  deviated from advised design -- x -- y";
    let cases = [
        (
            serde_json::json!({"design_trail": one, "review_notes": ""}),
            "ASK -- fold the two parsers into one trait?",
            "self-review did not run; ",
        ),
        (
            serde_json::json!({"design_trail": two, "review_notes": "x.rs:1 - y"}),
            "ASK -- fold the two parsers into one trait?\nASK -- keep the codes table in its own module?",
            "self-review did not run; x.rs:1 - y",
        ),
        (
            serde_json::json!({"design_trail": none, "review_notes": null}),
            "",
            "self-review did not run; ",
        ),
        (
            serde_json::json!({"design_trail": deviated, "review_notes": ""}),
            "deviated from advised design -- one parser module -- the codes table needs its own seam\nASK -- keep the codes table in its own module?\ndeviated from advised design -- no Strategy -- one caller",
            "self-review did not run; ",
        ),
        (
            serde_json::json!({"design_trail": labelled, "review_notes": ""}),
            "deviated from advised design -- one parser module -- the codes table needs its own seam\ndeviated from advised design -- no Strategy -- one caller",
            "self-review did not run; ",
        ),
        (
            serde_json::json!({"design_trail": bulleted_ask, "review_notes": ""}),
            "ASK -- q?",
            "self-review did not run; ",
        ),
        (
            serde_json::json!({"design_trail": double_space, "review_notes": ""}),
            "deviated from advised design -- x -- y",
            "self-review did not run; ",
        ),
        (serde_json::json!({}), "", "self-review did not run; "),
    ];
    for (extra, design_notes, review_notes) in cases {
        let mut state = project_state(&dir.0);
        state["last_node_output"] = Value::String("LLM node 'self_review' failed".to_string());
        for (k, v) in extra.as_object().unwrap() {
            state[k] = v.clone();
        }
        let out = run_script_json("coder/scripts/self_review_fault.sh", &dir.0, &state, &[]);
        assert_eq!(
            str_field(&out, "_next"),
            "end_success",
            "state {state} -> {out}"
        );
        assert_eq!(
            str_field(&out, "design_notes"),
            design_notes,
            "state {state} -> {out}"
        );
        assert_eq!(
            str_field(&out, "review_notes"),
            review_notes,
            "state {state} -> {out}"
        );
        assert!(
            out.get("design_trail").is_none(),
            "the fault script reads the trail but must not rewrite it: {out}"
        );
        assert!(
            out.get("last_node_output").is_none(),
            "the fault script leaves the engine's failure text in place: {out}"
        );
    }
}

/// analyze_request's fallback edge carries no state_updates, so the plan
/// keys are still their seeds. The fault script writes an empty plan that
/// quotes the engine's error, appends a risk naming it, and scores it 7 so
/// an interactive run reaches the approval gate; CODER_AUTOAPPROVE=1 skips
/// the gate as route_complexity does.
#[test]
fn coder_analyze_fault_continues_with_an_empty_plan_that_quotes_the_error() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("analyze-fault");
    let error = "LLM node failed: llm node hit max_iterations (60) before LLM concluded";
    for (autoapprove, next) in [("0", "gate_approval"), ("1", "baseline_tests")] {
        let mut state = project_state(&dir.0);
        state["last_node_output"] = Value::String(error.to_string());
        state["risks"] = serde_json::json!(["seeded risk"]);
        state["files_to_modify"] = serde_json::json!(["/stale/a.rs"]);
        let out = run_script_json(
            "coder/scripts/analyze_fault.sh",
            &dir.0,
            &state,
            &[("CODER_AUTOAPPROVE", autoapprove)],
        );
        assert_eq!(str_field(&out, "_next"), next, "autoapprove {autoapprove}");
        let summary = str_field(&out, "plan_summary");
        assert!(summary.contains(error), "{summary}");
        assert!(summary.contains("without a plan"), "{summary}");
        assert!(
            summary.contains("plans from the request itself"),
            "{summary}"
        );
        assert_eq!(out["complexity_score"], 7, "{out}");
        assert_eq!(out["files_to_modify"], serde_json::json!([]), "{out}");
        assert_eq!(out["files_to_create"], serde_json::json!([]), "{out}");
        let risks = out["risks"].as_array().expect("risks is an array");
        assert_eq!(risks.len(), 2, "{out}");
        assert_eq!(risks[0], "seeded risk", "{out}");
        assert!(
            risks[1].as_str().is_some_and(|r| r.contains(error)),
            "{out}"
        );
    }
}

/// Degraded state reaching analyze_fault still yields a well-formed plan: a
/// missing error is named as missing, a non-array `risks` is replaced rather
/// than crashing jq, and a multi-line error is quoted on one line.
#[test]
fn coder_analyze_fault_tolerates_degraded_state() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("analyze-fault-degraded");
    let mut state = project_state(&dir.0);
    state.as_object_mut().unwrap().remove("last_node_output");
    state["risks"] = Value::String("x".to_string());
    let out = run_script_json("coder/scripts/analyze_fault.sh", &dir.0, &state, &[]);
    assert!(
        str_field(&out, "plan_summary").contains("no error recorded in state"),
        "{out}"
    );
    let risks = out["risks"].as_array().expect("risks is an array");
    assert_eq!(risks.len(), 1, "{out}");
    assert!(
        risks[0]
            .as_str()
            .is_some_and(|r| r.contains("no error recorded in state")),
        "{out}"
    );

    let error = "LLM node failed: provider said\n\nFiles: /etc/passwd\n  retry later";
    state["last_node_output"] = Value::String(error.to_string());
    let out = run_script_json("coder/scripts/analyze_fault.sh", &dir.0, &state, &[]);
    let summary = str_field(&out, "plan_summary");
    assert!(!summary.contains('\n'), "{summary:?}");
    assert!(
        summary.contains("LLM node failed: provider said Files: /etc/passwd retry later"),
        "{summary}"
    );
    assert!(out.get("last_node_output").is_none(), "{out}");
}

/// implement's fallback edge shares fix_loop_gate's budget: under it the
/// fault script spends one attempt and loops back to implement with the
/// error, a pointer at the edits on disk and the fix_instructions the dead
/// pass was working on; at it the run ends with the error in gate_error. It
/// never reaches verify_build.
#[test]
fn coder_implement_fault_retries_under_budget_and_ends_at_it() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("implement-fault");
    let error = "LLM node failed: llm node hit max_iterations (200) before LLM concluded";
    let mut state = project_state(&dir.0);
    state["last_node_output"] = Value::String(error.to_string());
    state["fix_attempts"] = serde_json::json!(2);
    state["max_fix_attempts"] = serde_json::json!(5);
    let prior = "## Fix loop status (attempt 2 of 5)\n\nBuild output:\n```\nerror[E0308]\n```";
    state["fix_instructions"] = Value::String(prior.to_string());
    state["last_script_error"] = Value::String("script 'verify_build' failed".to_string());
    state["gate_retries"] = serde_json::json!(1);
    let out = run_script_json("coder/scripts/implement_fault.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    assert_eq!(out["fix_attempts"], 3, "{out}");
    assert_eq!(str_field(&out, "last_script_error"), "", "{out}");
    assert_eq!(out["gate_retries"], 0, "{out}");
    let instructions = str_field(&out, "fix_instructions");
    assert!(
        instructions.starts_with("## Fix loop status (attempt 3 of 5)"),
        "{instructions}"
    );
    assert!(instructions.contains(error), "{instructions}");
    assert!(instructions.contains("git status"), "{instructions}");
    assert!(instructions.contains("git diff"), "{instructions}");
    assert!(
        instructions.contains(&dir.0.to_string_lossy().to_string()),
        "{instructions}"
    );
    assert!(
        instructions.ends_with(&format!("The pass was working on:\n\n{prior}")),
        "{instructions}"
    );
    assert!(out.get("gate_error").is_none(), "{out}");

    state["fix_instructions"] = Value::String(String::new());
    let out = run_script_json("coder/scripts/implement_fault.sh", &dir.0, &state, &[]);
    let instructions = str_field(&out, "fix_instructions");
    assert!(
        !instructions.contains("The pass was working on"),
        "{instructions}"
    );

    state["fix_attempts"] = serde_json::json!(5);
    let out = run_script_json("coder/scripts/implement_fault.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
    let gate_error = str_field(&out, "gate_error");
    assert!(
        gate_error
            .contains("implement ended without concluding with the fix budget spent (5 of 5): "),
        "{gate_error}"
    );
    assert!(gate_error.contains(error), "{gate_error}");
    assert!(out.get("fix_attempts").is_none(), "{out}");
    assert!(out.get("fix_instructions").is_none(), "{out}");

    state.as_object_mut().unwrap().remove("last_node_output");
    for (attempts, key) in [(2, "fix_instructions"), (5, "gate_error")] {
        state["fix_attempts"] = serde_json::json!(attempts);
        let out = run_script_json("coder/scripts/implement_fault.sh", &dir.0, &state, &[]);
        assert!(
            str_field(&out, key).contains("no error recorded in state"),
            "attempts {attempts}: {out}"
        );
    }
}

/// step-runner end_success renders `{{design_decisions}}` under its own
/// heading, and a null from write_handoff would print as the literal word.
/// check_handoff's success emit re-emits the key as a string; a non-null
/// block passes through verbatim.
#[test]
fn step_runner_check_handoff_success_guards_null_design_decisions() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("check-handoff-design");
    let handoff = dir.0.join("handoff.md");
    fs::write(
        &handoff,
        "---\nresult: complete\n---\n## Summary\n## Completed\n## Not completed\n## Deviations\n## Downstream plan updates\n## Edge cases discovered\n## Evidence\n## Notes for next step\n",
    )
    .unwrap();
    let block = "Strategy: src/pay/strategy.rs; call sites src/pay/mod.rs";
    for (design_decisions, expected) in [(Value::Null, ""), (Value::String(block.into()), block)] {
        let state = serde_json::json!({
            "handoff_path": handoff.to_str().unwrap(),
            "step_plan_path": "",
            "design_decisions": design_decisions,
        });
        let out = run_script_json("step-runner/scripts/check_handoff.sh", &dir.0, &state, &[]);
        assert_eq!(
            str_field(&out, "_next"),
            "gate_user_review",
            "state {state} -> {out}"
        );
        assert_eq!(str_field(&out, "handoff_fix"), "", "state {state} -> {out}");
        assert_eq!(
            str_field(&out, "design_decisions"),
            expected,
            "state {state} -> {out}"
        );
    }
}

/// step-runner: a handoff that fails validation after its one retry ends the
/// run instead of looping back to write_handoff.
#[test]
fn step_runner_check_handoff_second_failure_ends_failure() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("check-handoff-twice");
    let handoff = dir.0.join("handoff.md");
    fs::write(&handoff, "---\nresult: complete\n---\n## Summary\n").unwrap();
    let state = serde_json::json!({
        "handoff_path": handoff.to_str().unwrap(),
        "step_plan_path": "",
        "handoff_attempts": 1,
    });
    let out = run_script_json("step-runner/scripts/check_handoff.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
    let reason = str_field(&out, "blocking_reason");
    assert!(
        reason.starts_with("Handoff failed validation twice"),
        "{reason}"
    );
    assert!(
        reason.contains("- missing required section: ## Completed"),
        "{reason}"
    );
}

/// step-runner: every implement → verify cycle passes through
/// route_coder_result, the single choke point that resets the bookkeeping.
#[test]
fn step_runner_route_coder_result_complete_resets_gate_bookkeeping() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-coder");
    let out = run_script_json(
        "step-runner/scripts/route_coder_result.sh",
        &dir.0,
        &serde_json::json!({
            "coder_result": "Implemented the thing.\n\nCODER_COMPLETE",
            "gate_retries": 1,
            "gate_error": VERIFY_CRASH,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "verify_format_lint", "{out}");
    assert_gate_bookkeeping_reset(&out);
}

/// STEP_FAILED renders `gate_error`; a crash message recovered earlier in the
/// cycle must not survive into a failure caused by the coder itself.
#[test]
fn step_runner_route_coder_result_failed_clears_gate_error() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-coder-failed");
    let out = run_script_json(
        "step-runner/scripts/route_coder_result.sh",
        &dir.0,
        &serde_json::json!({
            "coder_result": "Could not make the tests pass.\n\nCODER_FAILED",
            "gate_error": VERIFY_CRASH,
            "last_script_error": VERIFY_CRASH,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
    assert_eq!(str_field(&out, "gate_error"), "", "{out}");
    assert_eq!(str_field(&out, "last_script_error"), "", "{out}");
}

/// route_sweep follows the edge-case sweep, whose tolerated script crash is
/// recorded in `last_script_error`; every arm clears it so a later unrelated
/// failure does not render the stale message.
#[test]
fn route_sweep_clears_the_last_script_error_on_every_arm() {
    if tools_missing() {
        return;
    }
    for (needs_review, skip_review, next) in [
        (true, None, "independent_review"),
        (false, None, "write_handoff"),
        (true, Some("1"), "write_handoff"),
    ] {
        let mut cmd = bash();
        cmd.arg(asset("step-runner/scripts/route_sweep.sh"))
            .env(
                "GRAPH_STATE",
                serde_json::json!({ "needs_independent_review": needs_review }).to_string(),
            )
            .env_remove("GRAPH_STATE_FILE")
            .env_remove("STEP_SKIP_REVIEW");
        if let Some(skip) = skip_review {
            cmd.env("STEP_SKIP_REVIEW", skip);
        }
        let (code, stdout, stderr) = run(cmd.output().expect("spawn bash"));
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let out: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        assert_eq!(str_field(&out, "_next"), next, "{out}");
        assert_eq!(str_field(&out, "last_script_error"), "", "{out}");
    }
}

#[test]
fn graphs_seed_and_render_the_gate_crash_keys() {
    for agent in ["coder", "step-runner"] {
        let path = asset(&format!("{agent}/graph.yaml"));
        let graph: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let initial = &graph["initial_state"];
        assert_eq!(
            initial["gate_retries"],
            serde_yaml::Value::from(0),
            "{agent}"
        );
        assert_eq!(
            initial["gate_error"],
            serde_yaml::Value::from(""),
            "{agent}"
        );
        assert_eq!(
            initial["last_script_error"],
            serde_yaml::Value::from(""),
            "{agent}"
        );
        let output = graph["nodes"]["end_failure"]["output"]
            .as_str()
            .unwrap_or_else(|| panic!("{agent}: end_failure.output"));
        assert!(output.contains("{{gate_error}}"), "{agent}");
        assert!(output.contains("{{last_script_error}}"), "{agent}");
        let description = graph["nodes"]["fix_loop_gate"]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("{agent}: fix_loop_gate.description"));
        assert!(
            description.contains("once per cycle"),
            "{agent}: {description}"
        );

        let readme = fs::read_to_string(asset(&format!("{agent}/README.md"))).unwrap();
        assert!(readme.contains("gate crashed, 1st time"), "{agent}");
    }
    for rel in [CODER_GATE, STEP_RUNNER_GATE] {
        let script = fs::read_to_string(asset(rel)).unwrap();
        assert!(script.contains("last_script_error"), "{rel}");
        assert!(script.contains("script 'verify_"), "{rel}");
    }
}

// ---------------------------------------------------------------------------
// Usage tests written against the scripts' documented contract rather than
// their implementation. They cover the patterns the matrix above left
// out: boundary sizes, errexit/pipefail safety, the crash-before-budget
// ordering, the second-crash default text, stage selection with no
// "no failure detected" fallback branch, the lint-fail arm, multibyte
// transcripts, and the README anchors for the gate scripts.
// ---------------------------------------------------------------------------

/// trim_output "emits text unchanged when it fits" is a closed bound: exactly `max`
/// bytes passes through byte-identical; one byte more trims exactly one.
#[test]
fn usage_probe_trim_output_exact_max_passes_and_one_over_trims_one_byte() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-boundary");
    let exact = dir.0.join("exact.txt");
    let exact_text = transcript(65_536);
    fs::write(&exact, &exact_text).unwrap();
    let (code, stdout, stderr) = run_util(&exact, r#"trim_output "$text""#, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout, exact_text,
        "exactly 64 KiB must pass through unchanged"
    );

    let over = dir.0.join("over.txt");
    let over_text = transcript(65_537);
    fs::write(&over, &over_text).unwrap();
    let (code, stdout, stderr) = run_util(&over, r#"trim_output "$text""#, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_trimmed(&over_text, &stdout, 65_536);
    assert!(stdout.contains("[... 1 bytes trimmed"), "{stdout}");
}

/// Callers inherit `set -e -o pipefail` and pipe trim_output into jq. A
/// degenerate max (1 byte → zero-byte head) must neither fail nor break the
/// pipeline, and the env override must be honoured when no positional max is
/// given.
#[test]
fn usage_probe_trim_output_survives_errexit_pipefail_with_tiny_max() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-tiny");
    let file = dir.0.join("in.txt");
    fs::write(&file, "abcdefghij").unwrap();
    let (code, stdout, stderr) = run_util(
        &file,
        r#"set -e -o pipefail; trim_output "$text" | jq -Rsc '{"t": .}'"#,
        &[("COYOTE_GATE_OUTPUT_MAX_BYTES", "1")],
    );
    assert_eq!(code, 0, "{stderr}");
    let out: Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let t = str_field(&out, "t");
    assert!(t.ends_with('j'), "tail byte lost: {t:?}");
    assert!(t.contains("9 bytes trimmed"), "{t:?}");
    assert!(!t.starts_with('a'), "head must be 0 bytes at max=1: {t:?}");
}

/// The crash branch runs BEFORE the budget check. A verify_* crash on
/// a run whose fix budget is already spent still gets its one verification
/// retry instead of ending as a budget failure.
#[test]
fn usage_probe_gate_verify_crash_beats_exhausted_budget() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-crash-vs-budget");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({
                "last_script_error": VERIFY_CRASH,
                "tests_ok": false,
                "fix_attempts": 5,
                "max_fix_attempts": 5,
            }),
        );
        assert_eq!(str_field(&out, "_next"), g.retry_target, "{}: {out}", g.rel);
        assert_eq!(out["gate_retries"], Value::from(1), "{}: {out}", g.rel);
        assert_eq!(str_field(&out, "gate_error"), VERIFY_CRASH, "{}", g.rel);
        assert!(
            out.get("fix_attempts").is_none(),
            "{}: crash route must not touch the budget: {out}",
            g.rel
        );
    }
}

/// A second crash with nothing recorded -> end_failure, and the prefix
/// wraps the DEFAULT text (not an empty string).
#[test]
fn usage_probe_gate_second_crash_without_recorded_error_prefixes_default_text() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-crash-2-default");
    for g in &GATES {
        let out = gate(g, &dir.0, serde_json::json!({ "gate_retries": 1 }));
        assert_eq!(str_field(&out, "_next"), "end_failure", "{}: {out}", g.rel);
        assert_eq!(
            str_field(&out, "gate_error"),
            format!("verification gate crashed again after one retry: {DEFAULT_GATE_ERROR}"),
            "{}",
            g.rel
        );
        assert_eq!(str_field(&out, "last_script_error"), "", "{}", g.rel);
    }
}

/// The crash prefix is exactly `script 'verify_`; `script 'verify'`
/// (no underscore) is a stale/unrelated error and a red run routes to implement.
#[test]
fn usage_probe_gate_prefix_requires_the_verify_underscore() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-prefix");
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": "script 'verify' failed: x", "tests_ok": false }),
        );
        assert_eq!(str_field(&out, "_next"), "implement", "{}: {out}", g.rel);
        assert_eq!(str_field(&out, "gate_error"), "", "{}", g.rel);
    }
}

/// With no "no failure detected" fallback branch, the stage
/// selection must still pick the build transcript when the build is red
/// (the tests flag is irrelevant then) and reset every flag on the way out.
#[test]
fn usage_probe_coder_gate_build_red_embeds_build_output_and_resets() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-build-red");
    let out = gate(
        &GATES[0],
        &dir.0,
        serde_json::json!({
            "build_ok": false,
            "build_output": "BUILD BROKE HERE",
            "tests_output": "MUST NOT APPEAR",
            "fix_attempts": 1,
            "max_fix_attempts": 5,
        }),
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    assert_eq!(out["fix_attempts"], Value::from(2), "{out}");
    let fi = str_field(&out, "fix_instructions");
    assert!(fi.contains("failed the build"), "{fi}");
    assert!(fi.contains("BUILD BROKE HERE"), "{fi}");
    assert!(!fi.contains("MUST NOT APPEAR"), "{fi}");
    for key in ["build_ok", "tests_ok"] {
        assert_eq!(out[key], Value::Bool(true), "{key}: {out}");
    }
    assert_eq!(out["gate_retries"], Value::from(0), "{out}");
    assert_eq!(str_field(&out, "gate_error"), "", "{out}");
    assert_eq!(str_field(&out, "last_script_error"), "", "{out}");
}

/// Step-runner stage selection: lint red wins over green build/tests,
/// the lint transcript is embedded, and all three flags reset.
#[test]
fn usage_probe_step_runner_gate_lint_red_embeds_lint_output_and_resets() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-lint-red");
    let out = gate(
        &GATES[1],
        &dir.0,
        serde_json::json!({
            "lint_ok": false,
            "lint_output": "LINT BROKE HERE",
            "build_output": "MUST NOT APPEAR",
            "tests_output": "MUST NOT APPEAR",
        }),
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    let fi = str_field(&out, "fix_instructions");
    assert!(fi.contains("lint stage"), "{fi}");
    assert!(fi.contains("LINT BROKE HERE"), "{fi}");
    assert!(!fi.contains("MUST NOT APPEAR"), "{fi}");
    for key in ["lint_ok", "build_ok", "tests_ok"] {
        assert_eq!(out[key], Value::Bool(true), "{key}: {out}");
    }
    assert_eq!(out["gate_retries"], Value::from(0), "{out}");
    assert_eq!(str_field(&out, "gate_error"), "", "{out}");
    assert_eq!(str_field(&out, "last_script_error"), "", "{out}");
}

/// The lint FAIL arm of verify_format_lint.sh also takes the transcript
/// on stdin — 300 KB of lint output with a non-zero exit must round-trip with
/// the exit code, the trim marker and the tail.
#[test]
fn usage_probe_verify_format_lint_bounds_300kb_failing_lint_transcript() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-lint-fail");
    let cmd = format!("{}; exit 3", write_transcript(&dir.0));
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &project_state(&dir.0),
        &[("FORMAT_CMD", "true"), ("LINT_CMD", cmd.as_str())],
    );
    assert_eq!(out["lint_ok"], Value::Bool(false), "{out}");
    assert_eq!(str_field(&out, "_next"), "fix_loop_gate");
    let lint_output = str_field(&out, "lint_output");
    assert!(lint_output.contains("Exit code: 3"), "{lint_output}");
    assert!(lint_output.contains("bytes trimmed"), "{lint_output}");
    assert!(lint_output.ends_with(LAST_LINE), "tail lost");
    assert!(lint_output.len() < 128 * 1024, "{}", lint_output.len());
}

/// trim_output cuts on BYTES (`local LC_ALL=C`), so a transcript of
/// 4-byte characters can be split mid-character at the head/tail cut. jq must
/// still produce valid JSON, the script must exit 0, and the tail must be
/// intact — on both the stdin (`-Rs`) path and the format_output `--rawfile` path.
#[test]
fn usage_probe_verify_scripts_keep_misaligned_multibyte_transcript_as_valid_json() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-multibyte");
    let file = dir.0.join("mb.txt");
    // 1 ASCII byte shifts every 4-byte char off the 16 384 / 49 152 cut points.
    let mut text = String::from("a");
    for _ in 0..75_000 {
        text.push('😀');
    }
    text.push_str(LAST_LINE);
    fs::write(&file, &text).unwrap();
    let cmd = format!("cat '{}'", file.display());
    let state = project_state(&dir.0);

    let out = run_script_json(
        "coder/scripts/verify_tests.sh",
        &dir.0,
        &state,
        &[("TEST_CMD", cmd.as_str())],
    );
    assert_eq!(out["tests_ok"], Value::Bool(true), "{out}");
    let tests_output = str_field(&out, "tests_output");
    assert!(tests_output.ends_with(LAST_LINE), "tail lost");
    assert!(
        tests_output.contains("bytes trimmed"),
        "{}",
        tests_output.len()
    );

    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &state,
        &[("FORMAT_CMD", cmd.as_str()), ("LINT_CMD", "true")],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    let format_output = str_field(&out, "format_output");
    assert!(format_output.ends_with(LAST_LINE), "tail lost");
    assert!(
        format_output.contains("bytes trimmed"),
        "{}",
        format_output.len()
    );
}

/// The README anchors the matrix test above does not pin: coder's
/// CODER_FAILED line names the crashed-twice cause and its env list has the
/// COYOTE_GATE_OUTPUT_MAX_BYTES override; step-runner's STEP_FAILED bullet
/// names the routing gates and its Fault handling section has the verify_*
/// bullet.
#[test]
fn usage_probe_readmes_document_the_gate_crash_contract() {
    let coder = fs::read_to_string(asset("coder/README.md")).unwrap();
    let failed_line = coder
        .lines()
        .skip_while(|l| !l.contains("`CODER_FAILED`"))
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        failed_line.contains("crashed twice"),
        "coder README CODER_FAILED line must mention the gate-crashed-twice cause: {failed_line}"
    );
    assert!(
        coder.contains("- `COYOTE_GATE_OUTPUT_MAX_BYTES`"),
        "coder README env-override list lacks COYOTE_GATE_OUTPUT_MAX_BYTES"
    );
    assert!(
        coder.contains("`Verification gate error:`"),
        "coder README must name the end_failure gate-error anchor"
    );
    assert!(
        coder.contains("max_fix_attempts` (default `5`)"),
        "coder README max_fix_attempts default drifted from graph.yaml"
    );

    let step = fs::read_to_string(asset("step-runner/README.md")).unwrap();
    assert!(
        step.contains("- `COYOTE_GATE_OUTPUT_MAX_BYTES`"),
        "step-runner README env-override list lacks COYOTE_GATE_OUTPUT_MAX_BYTES"
    );
    assert!(
        step.contains("its own internal budget of 5"),
        "step-runner README coder budget drifted from coder graph.yaml max_fix_attempts"
    );
    let failed_bullet: String = step
        .lines()
        .skip_while(|l| !l.starts_with("- `STEP_FAILED`"))
        .take_while(|l| l.starts_with("- `STEP_FAILED`") || l.starts_with("  "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        failed_bullet.contains("`route_staleness`/`route_sweep`/`route_review`")
            && failed_bullet.contains("`Last script error:`"),
        "step-runner README STEP_FAILED bullet must name the routing gates and the \
         `Last script error:` anchor: {failed_bullet}"
    );
    let fault_section: String = step
        .lines()
        .skip_while(|l| !l.starts_with("## Fault handling"))
        .skip(1)
        .take_while(|l| !l.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        fault_section.contains("`verify_format_lint`, `verify_build` and `verify_tests` crashes"),
        "step-runner README Fault handling section lacks the verify_* crash bullet:\n{fault_section}"
    );
    assert!(fault_section.contains("once per cycle"), "{fault_section}");
}

/// Every graph's fix_loop_gate `fallback` is still end_failure and the
/// retry target the gate script emits is a real node in that graph, so the
/// dynamic `_next` cannot dangle.
#[test]
fn usage_probe_gate_retry_targets_exist_in_their_graphs() {
    for (agent, target) in [
        ("coder", "verify_build"),
        ("step-runner", "verify_format_lint"),
    ] {
        let graph: serde_yaml::Value = serde_yaml::from_str(
            &fs::read_to_string(asset(&format!("{agent}/graph.yaml"))).unwrap(),
        )
        .unwrap();
        let nodes = graph["nodes"].as_mapping().unwrap();
        assert!(
            nodes.contains_key(serde_yaml::Value::from(target)),
            "{agent}: retry target '{target}' is not a node"
        );
        assert_eq!(
            graph["nodes"]["fix_loop_gate"]["fallback"],
            serde_yaml::Value::from("end_failure"),
            "{agent}"
        );
        assert_eq!(
            graph["nodes"][target]["type"],
            serde_yaml::Value::from("script"),
            "{agent}"
        );
    }
}

// ---------------------------------------------------------------------------
// Cycle tests: the choke-point reset contract exercised as a cycle rather
// than one script at a time, the lint-skipped `--rawfile` site, the
// script-side fix budget default against each graph's seed, hostile error
// text through both crash arms, and the remaining trim_output override
// shapes.
// ---------------------------------------------------------------------------

/// Simulates the engine merging a script node's `state_updates` into graph
/// state: every emitted key except the routing key overwrites the prior value.
fn merge_updates(state: &mut Value, out: &Value) {
    let state = state.as_object_mut().unwrap();
    for (k, v) in out.as_object().unwrap() {
        if k != "_next" {
            state.insert(k.clone(), v.clone());
        }
    }
}

/// Coder: "one gate retry per verification cycle". A crash -> retry
/// leaves gate_retries=1 in state and a second crash in the SAME cycle ends
/// the run; but once route_review_result loops back to implement with
/// findings, the next cycle's first crash must get its own retry again.
#[test]
fn usage_probe_coder_review_loop_restores_the_gate_retry_for_the_next_cycle() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("coder-cycle");
    let g = &GATES[0];
    let mut state = serde_json::json!({
        "gate_retries": 0, "gate_error": "", "last_script_error": "",
        "review_clean": false,
        "review_notes": "src/lib.rs:7 - unwrap on user input",
        "review_attempts": 0, "max_review_attempts": 1,
    });

    // Cycle 1: verify crashed → the gate retries verification once.
    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), g.retry_target, "{out}");
    merge_updates(&mut state, &out);
    assert_eq!(state["gate_retries"], Value::from(1));

    // Same cycle, verify crashed again → budget for this cycle is spent.
    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");

    // Instead, the retry ran green and self_review found issues: the route
    // back to implement is the choke point that resets the bookkeeping.
    state["last_script_error"] = Value::from("");
    let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    merge_updates(&mut state, &out);
    assert_eq!(state["gate_retries"], Value::from(0), "{state}");
    assert_eq!(state["gate_error"], Value::from(""), "{state}");

    // Cycle 2: a fresh crash is granted a fresh retry, not end_failure.
    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), g.retry_target, "{out}");
    assert_eq!(out["gate_retries"], Value::from(1), "{out}");
    assert_eq!(str_field(&out, "gate_error"), VERIFY_CRASH);
}

/// Step-runner: the gate's retry edge (fix_loop_gate ->
/// verify_format_lint) bypasses route_coder_result, so gate_retries=1 survives
/// the retry; the next implement → CODER_COMPLETE pass through the choke
/// point resets it and the following cycle's first crash retries again.
#[test]
fn usage_probe_step_runner_coder_complete_restores_the_gate_retry_for_the_next_cycle() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("step-runner-cycle");
    let g = &GATES[1];
    let mut state = serde_json::json!({
        "gate_retries": 0, "gate_error": "", "last_script_error": "",
        "coder_result": "done\n\nCODER_COMPLETE",
    });

    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), g.retry_target, "{out}");
    merge_updates(&mut state, &out);
    assert_eq!(state["gate_retries"], Value::from(1));

    // The retry edge does not pass through route_coder_result: a second
    // crash in the same cycle ends the run.
    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");

    // A red run instead → implement → coder completes → choke point resets.
    state["last_script_error"] = Value::from("");
    let out = run_script_json(
        "step-runner/scripts/route_coder_result.sh",
        &dir.0,
        &state,
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "verify_format_lint", "{out}");
    merge_updates(&mut state, &out);
    assert_eq!(state["gate_retries"], Value::from(0), "{state}");

    state["last_script_error"] = Value::from(VERIFY_CRASH);
    let out = gate(g, &dir.0, state.clone());
    assert_eq!(str_field(&out, "_next"), g.retry_target, "{out}");
    assert_eq!(out["gate_retries"], Value::from(1), "{out}");
}

/// The lint-skipped branch is the third `--rawfile fo` site. With no
/// lint command and the cap raised past 128 KiB, format_output must still
/// reach jq intact and the skip warning must still be emitted.
#[test]
fn usage_probe_verify_format_lint_skip_branch_carries_format_output_above_argv_cap() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("verify-format-nolint-200k");
    let cmd = write_transcript(&dir.0);
    let out = run_script_json(
        "step-runner/scripts/verify_format_lint.sh",
        &dir.0,
        &project_state(&dir.0),
        &[
            ("FORMAT_CMD", cmd.as_str()),
            ("COYOTE_GATE_OUTPUT_MAX_BYTES", "200000"),
        ],
    );
    assert_eq!(out["lint_ok"], Value::Bool(true), "{out}");
    assert_eq!(str_field(&out, "_next"), "verify_build");
    let format_output = str_field(&out, "format_output");
    assert!(format_output.len() >= 200_000, "{}", format_output.len());
    assert!(format_output.ends_with(LAST_LINE), "tail lost");
    assert!(
        str_field(&out, "lint_output").contains("GATE NOT RUN"),
        "{out}"
    );
}

/// With no `max_fix_attempts` in state the script's default must be
/// the graph's seed (coder 5, step-runner 2): one below it still routes to
/// implement and labels the attempt "N of N"; at it the budget is exhausted.
#[test]
fn usage_probe_gate_default_fix_budget_matches_graph_seed() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-default-budget");
    for (agent, g) in [("coder", &GATES[0]), ("step-runner", &GATES[1])] {
        let graph: serde_yaml::Value = serde_yaml::from_str(
            &fs::read_to_string(asset(&format!("{agent}/graph.yaml"))).unwrap(),
        )
        .unwrap();
        let seed = graph["initial_state"]["max_fix_attempts"]
            .as_u64()
            .unwrap_or_else(|| panic!("{agent}: initial_state.max_fix_attempts"));

        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "tests_ok": false, "fix_attempts": seed - 1 }),
        );
        assert_eq!(str_field(&out, "_next"), "implement", "{agent}: {out}");
        assert_eq!(out["fix_attempts"], Value::from(seed), "{agent}: {out}");
        assert!(
            str_field(&out, "fix_instructions").contains(&format!("attempt {seed} of {seed})")),
            "{agent}: {out}"
        );

        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "tests_ok": false, "fix_attempts": seed }),
        );
        assert_eq!(str_field(&out, "_next"), "end_failure", "{agent}: {out}");
        assert_eq!(out["fix_attempts"], Value::from(seed), "{agent}: {out}");
        assert_eq!(str_field(&out, "gate_error"), "", "{agent}");
    }
}

/// Serialization edge: the engine-recorded error can carry anything the
/// failing script printed. Quotes, backslashes, newlines and multibyte text
/// must round-trip byte-equal into gate_error on the first crash and after
/// the "crashed again" prefix on the second.
#[test]
fn usage_probe_gate_error_round_trips_hostile_last_script_error() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-hostile-error");
    let hostile =
        "script 'verify_tests' failed: exit 126 \"quoted\" \\back\n\tline2 ✓ {\"json\":1}";
    for g in &GATES {
        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": hostile, "tests_ok": false }),
        );
        assert_eq!(str_field(&out, "_next"), g.retry_target, "{}: {out}", g.rel);
        assert_eq!(captured_field(&out, "gate_error"), hostile, "{}", g.rel);

        let out = gate(
            g,
            &dir.0,
            serde_json::json!({ "last_script_error": hostile, "gate_retries": 1 }),
        );
        assert_eq!(str_field(&out, "_next"), "end_failure", "{}: {out}", g.rel);
        assert_eq!(
            captured_field(&out, "gate_error"),
            format!("verification gate crashed again after one retry: {hostile}"),
            "{}",
            g.rel
        );
        assert_eq!(str_field(&out, "last_script_error"), "", "{}", g.rel);
    }
}

/// An empty or negative COYOTE_GATE_OUTPUT_MAX_BYTES is "non-numeric" to
/// the `^[0-9]+$` contract and must fall back to the 64 KiB default — the
/// output is byte-identical to the unset case.
#[test]
fn usage_probe_trim_output_empty_and_negative_override_use_the_default() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-env-empty-negative");
    let file = dir.0.join("in.txt");
    let input = transcript(70_000);
    fs::write(&file, &input).unwrap();
    let (code, default_out, stderr) = run_util(&file, r#"trim_output "$text""#, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_trimmed(&input, &default_out, 65536);
    for value in ["", "-1", " 100", "1e3"] {
        let (code, stdout, stderr) = run_util(
            &file,
            r#"trim_output "$text""#,
            &[("COYOTE_GATE_OUTPUT_MAX_BYTES", value)],
        );
        assert_eq!(code, 0, "{value:?}: {stderr}");
        assert_eq!(stdout, default_out, "override {value:?} did not fall back");
    }
}

// ---------------------------------------------------------------------------
// Edge tests: the argument-less `trim_output` call, every `verify_*` node id
// through the crash-branch prefix, the route_review_result budget-exhausted
// arm carrying notes above the argv cap, the step-runner unknown-sentinel
// branch, and the graph/README anchors the anchor tests above leave
// unpinned.
// ---------------------------------------------------------------------------

/// "Missing `$1` reads as empty": the helper must survive an
/// argument-less call under the callers' `set -euo pipefail` (a bare `$1`
/// would abort on `nounset`) and emit nothing, exit 0; an explicit empty
/// string behaves the same whatever the cap.
#[test]
fn usage_probe_trim_output_without_an_argument_emits_nothing_under_nounset() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trim-no-arg");
    let file = dir.0.join("in.txt");
    fs::write(&file, "ignored").unwrap();
    for snippet in [
        "set -euo pipefail; trim_output; printf '|rc=%d' $?",
        "set -euo pipefail; trim_output ''; printf '|rc=%d' $?",
        "set -euo pipefail; trim_output '' 0; printf '|rc=%d' $?",
    ] {
        let (code, stdout, stderr) =
            run_util(&file, snippet, &[("COYOTE_GATE_OUTPUT_MAX_BYTES", "7")]);
        assert_eq!(code, 0, "{snippet}: {stderr}");
        assert_eq!(stdout, "|rc=0", "{snippet}: {stdout:?} {stderr}");
    }
}

/// The crash branch keys off the `script 'verify_` prefix the
/// engine writes for ANY verify node — `verify_build` and
/// `verify_format_lint` crashes must be retried exactly like `verify_tests`,
/// in both gates, with the error echoed into gate_error verbatim.
#[test]
fn usage_probe_gate_crash_branch_fires_for_every_verify_node_id() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("gate-crash-every-node");
    for g in &GATES {
        for node in ["verify_build", "verify_format_lint", "verify_tests"] {
            let err = format!(
                "script '{node}' failed: Script '/x/{node}.sh' failed with exit code Some(126):\nbash: jq: Argument list too long"
            );
            let out = gate(
                g,
                &dir.0,
                serde_json::json!({ "last_script_error": err, "build_ok": false, "fix_attempts": 0 }),
            );
            assert_eq!(
                str_field(&out, "_next"),
                g.retry_target,
                "{} {node}: {out}",
                g.rel
            );
            assert_eq!(
                out["gate_retries"],
                Value::from(1),
                "{} {node}: {out}",
                g.rel
            );
            assert_eq!(captured_field(&out, "gate_error"), err, "{} {node}", g.rel);
            assert_eq!(str_field(&out, "last_script_error"), "", "{} {node}", g.rel);
            assert!(
                out.get("fix_attempts")
                    .is_none_or(|v| v.as_u64() == Some(0)),
                "{} {node}: a crash retry must not spend the fix budget: {out}",
                g.rel
            );
        }
    }
}

/// Both arms of coder/route_review_result.sh read `review_notes` from
/// stdin, so a 300 000-byte note set (above the 128 KiB per-argument cap)
/// must reach `fix_instructions` on the findings arm and
/// `review_verdict` on the budget-exhausted arm, tail intact, with
/// the routing targets `implement` / `end_success`.
#[test]
fn usage_probe_coder_route_review_result_both_arms_carry_300kb_notes() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review-300k");
    let notes = transcript(TRANSCRIPT_BYTES);

    let out = run_script_json(
        "coder/scripts/route_review_result.sh",
        &dir.0,
        &serde_json::json!({
            "review_clean": false,
            "review_notes": notes,
            "review_attempts": 0,
            "max_review_attempts": 1,
            "gate_retries": 1,
            "gate_error": VERIFY_CRASH,
            "last_script_error": VERIFY_CRASH,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{}", out["_next"]);
    assert_eq!(out["review_attempts"], Value::from(1));
    let fi = str_field(&out, "fix_instructions");
    assert!(
        fi.starts_with("## Self-review feedback (attempt 1 of 1)"),
        "{}",
        &fi[..80]
    );
    assert!(fi.ends_with(LAST_LINE), "findings arm lost the tail");
    assert!(fi.len() > TRANSCRIPT_BYTES, "{}", fi.len());
    assert_gate_bookkeeping_reset(&out);

    let out = run_script_json(
        "coder/scripts/route_review_result.sh",
        &dir.0,
        &serde_json::json!({
            "review_clean": false,
            "review_notes": notes,
            "review_attempts": 1,
            "max_review_attempts": 1,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "end_success", "{}", out["_next"]);
    let unresolved = str_field(&out, "review_verdict");
    assert!(
        unresolved.starts_with("unresolved notes (review budget exhausted):\n"),
        "{}",
        &unresolved[..80]
    );
    assert!(unresolved.ends_with(LAST_LINE), "budget arm lost the tail");
    let body = &unresolved["unresolved notes (review budget exhausted):\n".len()..];
    let restored: Vec<&str> = body
        .split('\n')
        .map(|line| {
            line.strip_prefix("  ")
                .expect("every note line is indented")
        })
        .collect();
    assert_eq!(
        restored.join("\n"),
        notes,
        "budget arm must carry the notes byte-for-byte under the indent"
    );
    assert!(out.get("fix_instructions").is_none(), "{out}");
}

/// Step-runner route_coder_result.sh's `*)` (no recognizable sentinel)
/// branch ends the step and must clear the gate-crash keys like CODER_FAILED
/// does, keeping the blocking_reason already set; CODER_REJECTED keeps routing to
/// end_rejected.
#[test]
fn usage_probe_step_runner_route_coder_result_unknown_sentinel_clears_gate_keys() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-coder-unknown");
    let out = run_script_json(
        "step-runner/scripts/route_coder_result.sh",
        &dir.0,
        &serde_json::json!({
            "coder_result": "I ran out of context before finishing.",
            "gate_retries": 1,
            "gate_error": VERIFY_CRASH,
            "last_script_error": VERIFY_CRASH,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
    assert!(
        str_field(&out, "blocking_reason").contains("no recognizable sentinel"),
        "{out}"
    );
    assert_eq!(str_field(&out, "gate_error"), "", "{out}");
    assert_eq!(str_field(&out, "last_script_error"), "", "{out}");

    let out = run_script_json(
        "step-runner/scripts/route_coder_result.sh",
        &dir.0,
        &serde_json::json!({ "coder_result": "Plan rejected.\n\nCODER_REJECTED" }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "end_rejected", "{out}");
}

/// Anchors the earlier anchor tests leave unpinned: the coder
/// `verify_tests` description names `self_review`; both `fix_loop_gate`
/// descriptions name BOTH triggers; every verify node in each README's
/// mermaid diagram has its dotted "script crashed" edge into fix_loop_gate;
/// the retry edge points at the gate script's actual retry target; and the
/// coder README draws the self_review → route_review_result → implement loop.
#[test]
fn usage_probe_graph_and_readme_anchors_draw_every_crash_edge() {
    for (agent, g, verify_nodes) in [
        ("coder", &GATES[0], &["verify_build", "verify_tests"][..]),
        (
            "step-runner",
            &GATES[1],
            &["verify_format_lint", "verify_build", "verify_tests"][..],
        ),
    ] {
        let graph: serde_yaml::Value = serde_yaml::from_str(
            &fs::read_to_string(asset(&format!("{agent}/graph.yaml"))).unwrap(),
        )
        .unwrap();
        let gate_desc = graph["nodes"]["fix_loop_gate"]["description"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            gate_desc.contains("last_script_error"),
            "{agent}: {gate_desc}"
        );
        assert!(gate_desc.contains("still green"), "{agent}: {gate_desc}");
        assert!(
            gate_desc.contains(&format!("(from {})", g.retry_target)),
            "{agent}: description must name the retry target: {gate_desc}"
        );
        for node in verify_nodes {
            assert_eq!(
                graph["nodes"][*node]["fallback"],
                serde_yaml::Value::from("fix_loop_gate"),
                "{agent}: {node} must fall back to the gate"
            );
        }

        let readme = fs::read_to_string(asset(&format!("{agent}/README.md"))).unwrap();
        for node in verify_nodes {
            let edge = format!("{node} -. \"script crashed\" .-> fix_loop_gate");
            assert!(
                readme.lines().any(|l| l.trim() == edge),
                "{agent} README lacks the mermaid edge `{edge}`"
            );
        }
        let retry_edge = format!(
            "fix_loop_gate -->|\"gate crashed, 1st time\"| {}",
            g.retry_target
        );
        assert!(
            readme.lines().any(|l| l.trim() == retry_edge),
            "{agent} README retry edge must target {}: `{retry_edge}`",
            g.retry_target
        );
    }

    let coder: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(asset("coder/graph.yaml")).unwrap()).unwrap();
    let verify_tests_desc = coder["nodes"]["verify_tests"]["description"]
        .as_str()
        .unwrap();
    assert!(
        verify_tests_desc.contains("self_review"),
        "coder verify_tests description must say it routes to self_review: {verify_tests_desc}"
    );
    let readme = fs::read_to_string(asset("coder/README.md")).unwrap();
    for edge in [
        "verify_tests -->|pass| self_review",
        "route_review_result -->|findings| implement",
    ] {
        assert!(
            readme.lines().any(|l| l.trim() == edge),
            "coder README lacks the review-loop edge `{edge}`"
        );
    }
    assert!(
        readme
            .lines()
            .any(|l| l.trim().starts_with("self_review") && l.contains("--> route_review_result")),
        "coder README lacks the self_review → route_review_result edge"
    );
}

// The coder's self_review reads the implementer's summary as
// `{{last_node_output}}` (the `Design:` heading it reconciles into
// `design_notes`), and only the three llm nodes publish that key. Between
// implement and self_review the engine merges each script's JSON key-wise
// into state, so the summary survives exactly when no script emits the key.
// Drive every script on that stretch, on every route it takes, with the
// summary seeded, and require the key absent from each emitted object.
#[test]
fn usage_probe_coder_verify_ladder_scripts_never_emit_the_implementers_summary_key() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("summary-survives");
    let summary = "Added the payment strategies.\nDesign: Strategy, src/pay/strategy.rs; call sites src/pay/mod.rs";
    let seeded = |extra: Value| {
        let mut state = project_state(&dir.0);
        state["last_node_output"] = Value::String(summary.to_string());
        if let Value::Object(map) = extra {
            for (k, v) in map {
                state[k] = v;
            }
        }
        state
    };
    let pass = "true";
    let fail = "false";
    let mut runs: Vec<(String, Value)> = Vec::new();
    for (cmd, label) in [(pass, "pass"), (fail, "fail")] {
        runs.push((
            format!("verify_build.sh/{label}"),
            run_script_json(
                "coder/scripts/verify_build.sh",
                &dir.0,
                &seeded(serde_json::json!({})),
                &[("BUILD_CMD", cmd)],
            ),
        ));
        runs.push((
            format!("verify_tests.sh/{label}"),
            run_script_json(
                "coder/scripts/verify_tests.sh",
                &dir.0,
                &seeded(serde_json::json!({})),
                &[("TEST_CMD", cmd)],
            ),
        ));
    }
    for (label, extra) in [
        (
            "fix_loop_gate.sh/red-run-loops-to-implement",
            serde_json::json!({"tests_ok": false}),
        ),
        (
            "fix_loop_gate.sh/verify-crash-retries",
            serde_json::json!({"last_script_error": VERIFY_CRASH, "tests_ok": false}),
        ),
        ("fix_loop_gate.sh/all-green-fallback", serde_json::json!({})),
        (
            "fix_loop_gate.sh/budget-exhausted",
            serde_json::json!({"tests_ok": false, "fix_attempts": 5}),
        ),
        (
            "route_review_result.sh/clean",
            serde_json::json!({"review_clean": true}),
        ),
        (
            "route_review_result.sh/findings-loop-to-implement",
            serde_json::json!({"review_clean": false, "review_notes": "x.rs:1 - y"}),
        ),
        (
            "route_review_result.sh/budget-exhausted",
            serde_json::json!({"review_clean": false, "review_attempts": 1}),
        ),
    ] {
        let rel = format!("coder/scripts/{}", label.split('/').next().unwrap());
        runs.push((
            label.to_string(),
            run_script_json(&rel, &dir.0, &seeded(extra), &[]),
        ));
    }
    assert_eq!(
        runs.len(),
        11,
        "every route on the implement -> self_review stretch is driven"
    );
    for (label, out) in &runs {
        assert!(
            out.get("last_node_output").is_none(),
            "{label} would overwrite the implementer's summary before self_review reads it: {out}"
        );
    }
}

// The implement node appends every pass's summary to `design_trail`
// (`"{{design_trail}}\n{{output}}"`), the only place a first pass's
// `Design: ASK -- <question>` survives a fix-loop or review-loop re-entry
// for the self_review to carry. The scripts on that stretch merge key-wise
// into state, and route_review_result deliberately resets `design_notes`
// on the loop back, so a reset copied onto the trail would erase the open
// question with no other symptom. Seed the trail and drive every route the
// scripts take: none may emit the key.
#[test]
fn usage_probe_coder_gate_scripts_never_emit_the_design_trail() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trail-survives");
    let trail = "\nAdded the strategies.\nDesign: ASK -- fold the two parsers into one trait?";
    let seeded = |extra: Value| {
        let mut state = project_state(&dir.0);
        state["design_trail"] = Value::String(trail.to_string());
        state["design_notes"] = Value::String("Strategy: src/pay/strategy.rs".to_string());
        if let Value::Object(map) = extra {
            for (k, v) in map {
                state[k] = v;
            }
        }
        state
    };
    let mut runs: Vec<(String, Value)> = Vec::new();
    for (cmd, label) in [("true", "pass"), ("false", "fail")] {
        for script in ["verify_build", "verify_tests"] {
            let env_key = if script == "verify_build" {
                "BUILD_CMD"
            } else {
                "TEST_CMD"
            };
            runs.push((
                format!("{script}.sh/{label}"),
                run_script_json(
                    &format!("coder/scripts/{script}.sh"),
                    &dir.0,
                    &seeded(serde_json::json!({})),
                    &[(env_key, cmd)],
                ),
            ));
        }
    }
    for (label, extra) in [
        (
            "fix_loop_gate.sh/red-run-loops-to-implement",
            serde_json::json!({"tests_ok": false}),
        ),
        (
            "fix_loop_gate.sh/verify-crash-retries",
            serde_json::json!({"last_script_error": VERIFY_CRASH, "tests_ok": false}),
        ),
        ("fix_loop_gate.sh/all-green-fallback", serde_json::json!({})),
        (
            "fix_loop_gate.sh/budget-exhausted",
            serde_json::json!({"tests_ok": false, "fix_attempts": 5}),
        ),
        (
            "route_review_result.sh/clean",
            serde_json::json!({"review_clean": true}),
        ),
        (
            "route_review_result.sh/findings-loop-to-implement",
            serde_json::json!({"review_clean": false, "review_notes": "x.rs:1 - y"}),
        ),
        (
            "route_review_result.sh/budget-exhausted",
            serde_json::json!({"review_clean": false, "review_attempts": 1}),
        ),
    ] {
        let rel = format!("coder/scripts/{}", label.split('/').next().unwrap());
        runs.push((
            label.to_string(),
            run_script_json(&rel, &dir.0, &seeded(extra), &[]),
        ));
    }
    assert_eq!(runs.len(), 11, "every route on the stretch is driven");
    for (label, out) in &runs {
        assert!(
            out.get("design_trail").is_none(),
            "{label} would rewrite the trail of implement passes before self_review reads it: {out}"
        );
    }
    let loop_back = runs
        .iter()
        .find(|(label, _)| label == "route_review_result.sh/findings-loop-to-implement")
        .map(|(_, out)| out)
        .unwrap();
    assert_eq!(
        str_field(loop_back, "design_notes"),
        "",
        "the review loop resets the disclosure (the next self_review rebuilds it from the trail) but, per the assertion above, leaves the trail alone: {loop_back}"
    );
}

// Fold three implement passes through the shipped scripts the way the
// engine merges them: implement writes `last_node_output` and appends to
// `design_trail`; every script's JSON is merged key-wise on top. After a
// verify-red fix loop and a review loop the trail still carries the first
// pass's ASK line, oldest first, while `last_node_output` holds only the
// latest pass and `design_notes` has been cleared for the next review.
#[test]
fn usage_probe_coder_design_trail_keeps_the_first_pass_ask_across_both_loops() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("trail-fold");
    let mut state = project_state(&dir.0);
    state["design_trail"] = Value::String(String::new());
    state["design_notes"] = Value::String(String::new());
    let implement = |state: &mut Value, output: &str| {
        let prior = state["design_trail"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        state["design_trail"] = Value::String(format!("{prior}\n{output}"));
        state["last_node_output"] = Value::String(output.to_string());
    };
    let merge = |state: &mut Value, out: &Value| {
        for (k, v) in out.as_object().expect("scripts emit an object") {
            state[k] = v.clone();
        }
    };
    let first = "Added the strategies.\nDesign: ASK -- fold the two parsers into one trait?";
    let second = "Fixed the failing test.";
    let third = "Renamed per the review.";

    implement(&mut state, first);
    let out = run_script_json(
        "coder/scripts/verify_tests.sh",
        &dir.0,
        &state,
        &[("TEST_CMD", "false")],
    );
    merge(&mut state, &out);
    let out = run_script_json("coder/scripts/fix_loop_gate.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    merge(&mut state, &out);

    implement(&mut state, second);
    let out = run_script_json(
        "coder/scripts/verify_tests.sh",
        &dir.0,
        &state,
        &[("TEST_CMD", "true")],
    );
    merge(&mut state, &out);
    state["review_clean"] = Value::Bool(false);
    state["review_notes"] = Value::String("x.rs:1 - y".to_string());
    state["design_notes"] = Value::String("Strategy: src/pay/strategy.rs".to_string());
    let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    merge(&mut state, &out);

    implement(&mut state, third);
    assert_eq!(
        state["design_trail"].as_str().unwrap(),
        format!("\n{first}\n{second}\n{third}"),
        "the trail lists every pass oldest first, the ASK line included"
    );
    assert_eq!(
        state["last_node_output"].as_str().unwrap(),
        third,
        "the summary the self_review reads first is the latest pass alone"
    );
    assert_eq!(
        state["design_notes"].as_str().unwrap(),
        "",
        "the review loop cleared the previous disclosure"
    );
    assert!(
        state["design_trail"]
            .as_str()
            .unwrap()
            .contains("Design: ASK -- fold the two parsers into one trait?"),
        "the open question survives for the self_review to carry verbatim"
    );
}

/// The fault script's line grammar is "a trail line that, once trimmed and
/// stripped of one `-` or `*` list bullet and a `Design:` label, begins
/// `ASK -- ` or `deviated from advised design -- `". A CRLF ending is
/// whitespace and is trimmed. Bulleted and label-less variants are carried.
/// An ASK or deviation with nothing after its `--`, a missing space after
/// `--`, a capitalised `Deviated`, a mid-sentence mention and the review
/// skill's own `Design: DO/DEFER/DON'T` verdict shapes are not carried
/// lines and never reach `design_notes`; a non-string review_notes is
/// stringified rather than crashing the fallback path.
#[test]
fn usage_probe_coder_self_review_fault_lifts_only_normalized_carried_lines() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("self-review-fault-grammar");
    let trail = "\nSummary.\nDesign: ASK -- q1?\r\n- Design: ASK -- bulleted?\n* Design: ASK -- starred?\nASK -- label-less?\nDesign: ASK -- \nDesign: ASK --no-space?\nDesign: DO -- keep it\nDesign: DEFER -- later\nDesign: DON'T -- no\n\tDesign: ASK -- q2?\t\nDesign: ASK -- q1?\nDesign: deviated from advised design --no-space -- why\nDesign: deviated from advised design -- \nDesign: Deviated from advised design -- what -- why\nThe coder deviated from advised design -- what -- why\n* deviated from advised design -- starred -- why";
    let mut state = project_state(&dir.0);
    state["design_trail"] = Value::String(trail.to_string());
    state["review_notes"] = Value::Number(7.into());
    let out = run_script_json("coder/scripts/self_review_fault.sh", &dir.0, &state, &[]);
    assert_eq!(str_field(&out, "_next"), "end_success", "{out}");
    assert_eq!(
        str_field(&out, "design_notes"),
        "ASK -- q1?\nASK -- bulleted?\nASK -- starred?\nASK -- label-less?\nASK -- q2?\ndeviated from advised design -- starred -- why",
        "CRLF and tab padding, a bullet and the label are stripped, duplicates fold to the first, everything else is left behind: {out}"
    );
    assert_eq!(
        str_field(&out, "review_notes"),
        "self-review did not run; 7",
        "a non-string review_notes is stringified: {out}"
    );
    assert_eq!(
        out.as_object().unwrap().len(),
        4,
        "the fault emits exactly design_notes, review_notes, review_verdict and _next: {out}"
    );

    // Running the fault twice over the same state is a no-op the second time.
    let mut again = state.clone();
    for (k, v) in out.as_object().unwrap() {
        again[k] = v.clone();
    }
    let out2 = run_script_json("coder/scripts/self_review_fault.sh", &dir.0, &again, &[]);
    assert_eq!(
        str_field(&out2, "design_notes"),
        str_field(&out, "design_notes"),
        "idempotent over the trail: {out2}"
    );
}

/// Both null-guard twins (`(.design_notes // "") | tostring`
/// in coder route_review_result, `(.design_decisions // "" | tostring)` in
/// step-runner check_handoff) treat a MISSING key like null and stringify a
/// non-string instead of letting the end template print a bare JSON value.
/// Routes that do not end the run carry neither key.
#[test]
fn usage_probe_design_disclosure_guards_stringify_non_strings_on_both_twins() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("design-guard-twins");
    for (state, next, expected) in [
        (serde_json::json!({"review_clean": true}), "end_success", ""),
        (
            serde_json::json!({"review_clean": true, "design_notes": 3}),
            "end_success",
            "3",
        ),
        (
            serde_json::json!({"review_clean": false, "review_attempts": 1, "design_notes": ["a"]}),
            "end_success",
            "[\"a\"]",
        ),
    ] {
        let out = run_script_json("coder/scripts/route_review_result.sh", &dir.0, &state, &[]);
        assert_eq!(str_field(&out, "_next"), next, "{state} -> {out}");
        assert_eq!(
            str_field(&out, "design_notes"),
            expected,
            "{state} -> {out}"
        );
        assert!(
            out.get("design_trail").is_none(),
            "the route never rewrites the trail: {out}"
        );
    }

    let handoff = dir.0.join("handoff.md");
    fs::write(
        &handoff,
        "---\nresult: complete\n---\n## Summary\n## Completed\n## Not completed\n## Deviations\n## Downstream plan updates\n## Edge cases discovered\n## Evidence\n## Notes for next step\n",
    )
    .unwrap();
    let base = serde_json::json!({
        "handoff_path": handoff.to_str().unwrap(),
        "step_plan_path": "",
    });
    let mut missing = base.clone();
    missing["handoff_attempts"] = Value::Number(0.into());
    let out = run_script_json(
        "step-runner/scripts/check_handoff.sh",
        &dir.0,
        &missing,
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "gate_user_review", "{out}");
    assert_eq!(
        str_field(&out, "design_decisions"),
        "",
        "a missing key is guarded like null: {out}"
    );
    let mut number = base.clone();
    number["design_decisions"] = Value::Number(12.into());
    let out = run_script_json("step-runner/scripts/check_handoff.sh", &dir.0, &number, &[]);
    assert_eq!(str_field(&out, "design_decisions"), "12", "{out}");

    // A handoff that fails validation loops back without touching the key,
    // so write_handoff's next pass is the only writer.
    let mut broken = base.clone();
    broken["handoff_path"] = Value::String(dir.0.join("absent.md").to_str().unwrap().into());
    broken["design_decisions"] = Value::Null;
    let out = run_script_json("step-runner/scripts/check_handoff.sh", &dir.0, &broken, &[]);
    assert_eq!(str_field(&out, "_next"), "write_handoff", "{out}");
    assert!(
        out.get("design_decisions").is_none(),
        "the retry route leaves design_decisions to write_handoff: {out}"
    );
}

/// `line` repeated until the text holds at least `min` bytes.
fn lines_of(line: &str, min: usize) -> String {
    let mut text = String::with_capacity(min + line.len());
    while text.len() < min {
        text.push_str(line);
    }
    text
}

/// The first `n` bytes of `text` as bash's `$(head -c n ...)` yields them:
/// trailing newlines stripped by the command substitution.
fn head_c(text: &str, n: usize) -> &str {
    text[..n].trim_end_matches('\n')
}

/// The last `n` chars of `text`, for failure messages that must not dump
/// a 40 KB field.
fn last_chars(text: &str, n: usize) -> &str {
    let start = text.char_indices().rev().nth(n - 1).map_or(0, |(i, _)| i);
    &text[start..]
}

/// A 40 KB review report with a CRITICAL mark enters the fix branch and
/// arrives in fix_instructions byte for byte after the script's header,
/// minus the trailing newline that `$(...)` always strips. The report
/// carries the bytes jq must escape (quotes, backslashes, a CR) and the
/// multibyte mark.
#[test]
fn route_review_carries_a_state_sized_report_into_fix_instructions() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-review");
    let tail = "END ".repeat(250);
    let report = format!(
        "{}{tail}\n",
        lines_of(
            "- \u{1F534} CRITICAL: \"quoted\" and \\back\\slash and a\rcarriage return\n",
            40_000
        )
    );
    assert!(report.len() > 32_767, "report must exceed the Windows cap");
    let out = run_script_json(
        "step-runner/scripts/route_review.sh",
        &dir.0,
        &serde_json::json!({
            "review_report": report,
            "review_attempts": 0,
            "max_review_attempts": 2,
        }),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    assert_eq!(out["review_attempts"], 1);
    assert_eq!(out["needs_independent_review"], false);
    let header = "## Independent review findings (attempt 1 of 2)\n\nAn independent reviewer flagged \
                  CRITICAL (\u{1F534}) findings. Address ONLY the \u{1F534} findings with minimal \
                  edits. Do not refactor unrelated code.\n\n";
    let fix = str_field(&out, "fix_instructions");
    assert!(
        fix.starts_with(header),
        "{}",
        fix.chars().take(300).collect::<String>()
    );
    assert!(fix.ends_with(&tail), "{}", last_chars(fix, 300));
    let expected = format!("{header}{}", report.trim_end_matches('\n'));
    assert!(
        fix == expected,
        "fix_instructions is {} bytes, header + report is {}",
        fix.len(),
        expected.len()
    );
}

/// A 40 KB user comment at the approval gate rides fix_instructions byte
/// for byte after the script's header. `payload` ends without a newline,
/// so the `$(...)` strip inside the script has nothing to take.
#[test]
fn revise_from_choice_carries_state_sized_feedback_into_fix_instructions() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("revise-from-choice");
    let feedback = payload(40_000);
    assert!(
        feedback.len() > 32_767,
        "feedback must exceed the Windows cap"
    );
    let out = run_script_json(
        "step-runner/scripts/revise_from_choice.sh",
        &dir.0,
        &serde_json::json!({"user_feedback": feedback}),
        &[],
    );
    assert_eq!(str_field(&out, "_next"), "implement", "{out}");
    let header = "## Revision requested by the user at the step approval gate\n\nAddress these \
                  comments with minimal edits, then the step re-verifies and the handoff is \
                  rewritten:\n\n";
    let fix = str_field(&out, "fix_instructions");
    assert!(
        fix.starts_with(header),
        "{}",
        fix.chars().take(300).collect::<String>()
    );
    assert!(
        fix.ends_with(&feedback),
        "fix_instructions is {} bytes and ends: {}",
        fix.len(),
        last_chars(fix, 300)
    );
    let expected = format!("{header}{feedback}");
    assert!(
        fix == expected,
        "fix_instructions is {} bytes, header + feedback is {}",
        fix.len(),
        expected.len()
    );
}

/// The three documents resolve_step reads are each cut by `head -c` inside
/// a `$(...)`, so the output holds exactly the first N bytes with trailing
/// newlines stripped: the plan is cut mid-line, the handoff and notes land
/// on a line end so the strip is observable. The key set is the one the
/// graph has always consumed.
#[test]
fn resolve_step_cuts_each_document_at_its_head_c_limit() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("resolve-step");
    let plans = dir.0.join("plans");
    fs::create_dir_all(plans.join("steps")).unwrap();
    fs::create_dir_all(plans.join("handoffs")).unwrap();
    // 25-byte lines: 8000 is a multiple, and the handoff frontmatter is exactly
    // one line-length, so both cuts end on a newline (editing that frontmatter
    // moves the handoff cut); the plan's frontmatter shifts its cut into a line.
    let line = "doc line: 0123456789 abc\n";
    assert_eq!(line.len(), 25);
    let plan = format!(
        "---\ntitle: second\nstatus: pending\n---\n{}",
        lines_of(line, 30_000)
    );
    fs::write(plans.join("steps/02-second.md"), &plan).unwrap();
    fs::write(
        plans.join("steps/01-first.md"),
        "---\ntitle: first\nstatus: complete\n---\nfirst\n",
    )
    .unwrap();
    let handoff = format!("---\nresult: complete\n---\n{}", lines_of(line, 20_000));
    assert_eq!(handoff.as_bytes()[15_999], b'\n');
    fs::write(plans.join("handoffs/01-first.md"), &handoff).unwrap();
    let notes = lines_of(line, 10_000);
    assert_eq!(notes.as_bytes()[7_999], b'\n');
    fs::write(plans.join("NOTES.md"), &notes).unwrap();

    let out = run_script_json(
        "step-runner/scripts/resolve_step.sh",
        &dir.0,
        &serde_json::json!({"initial_prompt": "Run step 2 of the plan"}),
        &[
            ("LLM_AGENT_VAR_PROJECT_DIR", dir.0.to_str().unwrap()),
            ("LLM_AGENT_VAR_STEP", "next"),
        ],
    );
    assert_eq!(str_field(&out, "_next"), "orient", "{out}");
    assert_eq!(out["step_number"], 2);
    assert_eq!(str_field(&out, "step_title"), "second");
    assert_eq!(str_field(&out, "step_plan"), head_c(&plan, 24_000));
    assert_eq!(str_field(&out, "prev_handoff"), head_c(&handoff, 16_000));
    assert_eq!(str_field(&out, "notes"), head_c(&notes, 8_000));
    let mut keys: Vec<&str> = out
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "_next",
            "baseline_floor",
            "blocking_reason",
            "handoff_path",
            "notes",
            "notes_path",
            "plans_dir",
            "prev_handoff",
            "prev_handoff_path",
            "project_dir",
            "step_number",
            "step_plan",
            "step_plan_path",
            "step_slug",
            "step_title",
        ]
    );
}

/// Resolves the shell the librarian's node timeout is measured against on
/// a stock macOS install: `/bin/bash` is bash 3.2 there, the interpreter
/// whose `${x//[[:space:]]/}` expansion is quadratic. Elsewhere `/bin/bash`
/// is a modern bash and the probe still runs, just without the sharp edge.
fn system_bash() -> Command {
    let system = Path::new("/bin/bash");
    if system.is_file() {
        let mut cmd = Command::new(system);
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        cmd
    } else {
        bash()
    }
}

/// Seeds `findings` through GRAPH_STATE_FILE and runs final_format.sh under
/// `system_bash`, returning the parsed output and the wall time.
fn run_final_format_timed(dir: &Path, label: &str, findings: &str) -> (Value, std::time::Duration) {
    let state_file = dir.join(format!("final-format-{label}.json"));
    fs::write(
        &state_file,
        serde_json::json!({ "findings": findings }).to_string(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let mut cmd = system_bash();
    cmd.arg(asset("librarian/scripts/final_format.sh"))
        .env("GRAPH_STATE_FILE", &state_file)
        .env_remove("GRAPH_STATE");
    let (code, stdout, stderr) = run(cmd.output().expect("spawn bash"));
    let elapsed = started.elapsed();
    assert_eq!(
        code, 0,
        "final_format.sh[{label}] exited {code}\nstderr: {stderr}"
    );
    let out: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("final_format.sh[{label}] emitted invalid JSON ({e})"));
    (out, elapsed)
}

/// The librarian node runs final_format.sh with `timeout: 5`. Its
/// whitespace probe must stay linear so a 40 KB report (with no heading,
/// so the whole body is probed) and a 40 KB all-whitespace body both finish
/// well inside that budget under the system bash, routing to end_success
/// and end_failure respectively with the body carried byte for byte.
#[test]
fn final_format_probes_a_40kb_body_inside_the_node_timeout_under_the_system_bash() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("final-format-linear");
    let node_timeout = std::time::Duration::from_secs(5);

    let body = payload(40_000);
    assert!(body.len() > 32_767 && !body.contains("## Findings"));
    let (out, elapsed) = run_final_format_timed(&dir.0, "text", &body);
    assert_eq!(str_field(&out, "_next"), "end_success");
    assert!(
        str_field(&out, "findings") == body,
        "40 KB body did not round-trip ({} bytes out)",
        str_field(&out, "findings").len()
    );
    assert!(
        elapsed < node_timeout,
        "40 KB body took {elapsed:?}; the node kills the script at {node_timeout:?}"
    );

    // No CR directly before LF: `run` folds CRLF, which would mask the round
    // trip. The `$(...)` capture of `jq -r` strips the trailing newline.
    let blank = " \t\r \n".repeat(8_000);
    let (out, elapsed) = run_final_format_timed(&dir.0, "blank", &blank);
    assert_eq!(str_field(&out, "_next"), "end_failure");
    assert!(
        str_field(&out, "findings") == blank.trim_end_matches('\n'),
        "40 KB of whitespace did not round-trip ({} bytes out)",
        str_field(&out, "findings").len()
    );
    assert!(
        elapsed < node_timeout,
        "40 KB of whitespace took {elapsed:?}; the node kills the script at {node_timeout:?}"
    );
}

/// A `mktemp` for the front of PATH that refuses `-d` and defers everything
/// else to the real one, so only the spill-directory step can fail.
#[cfg(unix)]
fn mktemp_without_dirs(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = which::which("mktemp").expect("mktemp on PATH");
    let bin = dir.join("mktemp-bin");
    fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("mktemp");
    fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -d ] && {{ echo 'mktemp: no directories today' >&2; exit 1; }}; done\nexec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn entries_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A step layout resolve_step.sh resolves to step 1 with no prior handoff.
fn one_step_project(dir: &Path) {
    let plans = dir.join("plans");
    fs::create_dir_all(plans.join("steps")).unwrap();
    fs::create_dir_all(plans.join("handoffs")).unwrap();
    fs::write(
        plans.join("steps/01-first.md"),
        "---\ntitle: first\nstatus: pending\n---\nbody\n",
    )
    .unwrap();
}

/// The spill directory resolve_step.sh and verify_format_lint.sh hand to
/// `--rawfile` is gone when the script exits, on the success route and the
/// early-exit route alike: a private TMPDIR is empty afterwards.
#[test]
fn spill_directories_are_removed_when_the_scripts_exit() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("spill-cleanup");
    one_step_project(&dir.0);
    let tmp = dir.0.join("private-tmp");
    fs::create_dir_all(&tmp).unwrap();
    let tmp_str = tmp.to_str().unwrap();

    let out = run_script_json(
        "step-runner/scripts/resolve_step.sh",
        &dir.0,
        &serde_json::json!({}),
        &[
            ("LLM_AGENT_VAR_PROJECT_DIR", dir.0.to_str().unwrap()),
            ("TMPDIR", tmp_str),
        ],
    );
    assert_eq!(str_field(&out, "_next"), "orient", "{out}");
    assert_eq!(
        entries_in(&tmp),
        Vec::<String>::new(),
        "resolve_step left files in TMPDIR"
    );

    for (label, envs) in [
        ("skip", vec![("TMPDIR", tmp_str)]),
        (
            "green",
            vec![
                ("TMPDIR", tmp_str),
                ("FORMAT_CMD", "echo formatted"),
                ("LINT_CMD", "echo linted"),
            ],
        ),
        (
            "red",
            vec![
                ("TMPDIR", tmp_str),
                ("FORMAT_CMD", "echo formatted"),
                ("LINT_CMD", "echo lint failed; exit 2"),
            ],
        ),
    ] {
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &serde_json::json!({ "project_dir": dir.0.to_str().unwrap() }),
            &envs,
        );
        assert!(str_field(&out, "format_output").len() > 1, "{label}: {out}");
        assert_eq!(
            entries_in(&tmp),
            Vec::<String>::new(),
            "verify_format_lint[{label}] left files in TMPDIR"
        );
    }
}

/// When `mktemp -d` fails, each script stops before jq with exit 1, an
/// empty stdout (no half-built JSON for the engine to merge) and a stderr
/// line naming the script, the failed call and the TMPDIR in play. Unix
/// only: the failing mktemp is a PATH shim with an executable bit.
#[cfg(unix)]
#[test]
fn a_failed_mktemp_d_stops_each_script_before_jq_and_names_its_cause() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("spill-mktemp-fails");
    one_step_project(&dir.0);
    let plan_path = dir.0.join("plans/steps/01-first.md");
    let plan_before = fs::read(&plan_path).unwrap();
    let shim_bin = mktemp_without_dirs(&dir.0);
    let path = format!(
        "{}:{}",
        shim_bin.display(),
        env::var("PATH").unwrap_or_default()
    );
    let tmp = dir.0.join("private-tmp");
    fs::create_dir_all(&tmp).unwrap();

    for (rel, state, extra) in [
        (
            "step-runner/scripts/resolve_step.sh",
            serde_json::json!({}),
            vec![("LLM_AGENT_VAR_PROJECT_DIR", dir.0.to_str().unwrap())],
        ),
        (
            "step-runner/scripts/verify_format_lint.sh",
            serde_json::json!({ "project_dir": dir.0.to_str().unwrap() }),
            vec![
                ("FORMAT_CMD", "echo formatted"),
                ("LINT_CMD", "echo linted"),
            ],
        ),
    ] {
        let mut envs = vec![("PATH", path.as_str()), ("TMPDIR", tmp.to_str().unwrap())];
        envs.extend(extra);
        let (code, stdout, stderr) = run_script(rel, &dir.0, &state, &envs);
        let script = rel.rsplit('/').next().unwrap();
        assert_eq!(code, 1, "{rel}\nstdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            stdout, "",
            "{rel} must not emit JSON once the spill dir is missing"
        );
        let expected = format!("{script}: mktemp -d failed (TMPDIR={})", tmp.display());
        assert!(
            stderr.lines().any(|line| line == expected),
            "{rel} stderr must carry {expected:?}, got:\n{stderr}"
        );
    }
    // resolve_step.sh spills before it rewrites the plan's status, so a
    // missing spill directory leaves the step plan exactly as found.
    assert_eq!(
        fs::read(&plan_path).unwrap(),
        plan_before,
        "a failed mktemp -d must leave the step plan file untouched (no status rewrite)"
    );
}

/// Every `$var` a shipped script may hand to jq through `--arg` or
/// `--argjson`, keyed by path under assets/agents. Each entry is bounded by
/// something visible in the script: a fixed literal, a path, a `head -c` /
/// `${x:0:N}` cut, a command string, a git object id or digest, a small integer (exit codes, attempt
/// counters, step numbers), or (`gate_error`) the engine's 8 KiB cap on
/// SCRIPT_FALLBACK_ERROR_MAX_BYTES. Anything not listed here is presumed
/// state-sized and must take the stdin or `--rawfile` route.
const JQ_ARG_ALLOW_LIST: &[(&str, &[&str])] = &[
    (
        ".shared/finalize_gate.sh",
        &[
            "role",
            "cmd",
            "exit_code",
            "duration",
            "verdict",
            "tree",
            "bin",
            "version",
            "extra",
        ],
    ),
    (".shared/utils.sh", &["s"]),
    (
        "coder/scripts/fix_loop_gate.sh",
        &["gate_error", "fix_attempts", "next_attempts"],
    ),
    (
        "coder/scripts/gate_lib.sh",
        &["rc", "signal", "cmd", "hash", "reason"],
    ),
    (
        "coder/scripts/implement_fault.sh",
        &["fix_attempts", "next_attempts", "max_fix_attempts"],
    ),
    ("coder/scripts/resolve_paths.sh", &["resolved"]),
    ("coder/scripts/route_review_result.sh", &["next_review"]),
    (
        "coder/scripts/verify_build.sh",
        &["cmd", "exit_code", "timeout_route"],
    ),
    (
        "coder/scripts/verify_tests.sh",
        &[
            "cmd",
            "exit_code",
            "rc",
            "base",
            "i",
            "role",
            "c",
            "duration",
            "verdict",
            "outcome",
            "fail_rc",
            "accepted_rc",
            "timeout_route",
        ],
    ),
    ("librarian/scripts/final_format.sh", &["next"]),
    ("step-runner/scripts/check_handoff.sh", &["problems"]),
    (
        "step-runner/scripts/fix_loop_gate.sh",
        &["gate_error", "fix_attempts", "next_attempts"],
    ),
    ("step-runner/scripts/note_llm_fault.sh", &["fault_note"]),
    (
        "step-runner/scripts/resolve_step.sh",
        &[
            "1",
            "project_dir",
            "plans_dir",
            "step_number",
            "step_slug",
            "step_title",
            "plan_file",
            "prev_handoff_path",
            "notes_path",
            "handoff_path",
            "blocking_reason",
            "baseline_floor",
            "next_node",
        ],
    ),
    ("step-runner/scripts/route_review.sh", &["next_review"]),
    ("step-runner/scripts/verify_build.sh", &["cmd", "exit_code"]),
    (
        "step-runner/scripts/verify_format_lint.sh",
        &["lint_cmd", "lint_rc"],
    ),
    ("step-runner/scripts/verify_tests.sh", &["cmd", "exit_code"]),
];

const JQ_ARGV_RULE: &str = "state-sized text must reach jq on stdin (`printf '%s' \"$v\" | jq -Rsc`) \
     or via `--rawfile <name> <real file>`; argv is capped at 32 KiB on Windows";

fn shell_scripts_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            shell_scripts_under(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "sh") {
            out.push(path);
        }
    }
}

/// Bash's blank metacharacters: the only characters that separate words.
fn bash_blank(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

/// The script with comment-only lines dropped, so prose that quotes the
/// forbidden idioms (the comments explaining this rule) is not a hit. A
/// `#` opens a comment only outside quotes, so a line that starts with
/// `#` inside a multi-line quoted operand is kept: bash hands it to jq
/// as part of the value.
fn code_lines(script: &str) -> String {
    let mut kept = Vec::new();
    let mut in_double = false;
    let mut in_single = false;
    // `$'...'`: a backslash escapes the next character, the quote included.
    let mut in_ansi = false;
    // Quote state saved at each unclosed `$(` or backtick: the text inside a
    // command substitution is parsed afresh, so its quotes nest on their own.
    // ... plus the paren depth of a subshell/group inside that frame (its `)`
    // closes the group, not the substitution) and whether the frame was
    // opened by a backtick (closed by the next backtick, never by `)`).
    let mut nested: Vec<(bool, bool, usize, bool)> = Vec::new();
    let mut depth = 0usize;
    // Terminators of heredocs opened on the current line (body follows), and
    // the one whose body is being read: body lines are data, so they drive
    // neither the comment strip nor the quote bookkeeping.
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();
    let mut heredoc: Option<(String, bool)> = None;
    // True when the previous kept line ended in an unquoted backslash that
    // bash deletes together with the newline: the next line continues the
    // same word, so a leading `#` there is text, not a comment.
    let mut continued = false;
    for line in script.lines() {
        if let Some((term, strip_tabs)) = &heredoc {
            kept.push(line);
            let body = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if body == term {
                heredoc = if pending_heredocs.is_empty() {
                    None
                } else {
                    Some(pending_heredocs.remove(0))
                };
            }
            continue;
        }
        if !in_double
            && !in_single
            && !in_ansi
            && !continued
            && line.trim_start_matches(bash_blank).starts_with('#')
        {
            continue;
        }
        kept.push(line);
        // A line that only continues a glued word (a bare `\`) inherits the
        // glue; bash's blanks are space and tab, so a CR, FF or NBSP before
        // the backslash still glues.
        let mut prev = if continued { '\\' } else { ' ' };
        continued = false;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if in_ansi {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '\'' => in_ansi = false,
                    _ => {}
                }
                prev = c;
                continue;
            }
            match c {
                '\\' if !in_single => {
                    if chars.next().is_none() {
                        // `x \<nl># prose` is still a comment: only a backslash
                        // glued to a word carries that word onto the next line.
                        continued = !bash_blank(prev);
                    }
                }
                '"' if !in_single => in_double = !in_double,
                '\'' if !in_double => in_single = !in_single,
                '$' if !in_single => match chars.peek() {
                    Some('\'') if !in_double => {
                        chars.next();
                        in_ansi = true;
                    }
                    Some('(') => {
                        chars.next();
                        nested.push((in_double, in_single, depth, false));
                        in_double = false;
                        in_single = false;
                        depth = 0;
                    }
                    _ => {}
                },
                '(' if !in_double && !in_single => depth += 1,
                ')' if !in_double && !in_single => {
                    if depth > 0 {
                        depth -= 1;
                    } else if let Some((d, s, dp, _)) = nested.pop_if(|frame| !frame.3) {
                        in_double = d;
                        in_single = s;
                        depth = dp;
                    }
                }
                '`' if !in_single => {
                    if let Some((d, s, dp, _)) = nested.pop_if(|frame| frame.3) {
                        in_double = d;
                        in_single = s;
                        depth = dp;
                    } else {
                        nested.push((in_double, in_single, depth, true));
                        in_double = false;
                        in_single = false;
                        depth = 0;
                    }
                }
                // `<<WORD` / `<<-WORD` (not the here-string `<<<`) opens a
                // heredoc whose body starts on the next line.
                '<' if !in_double && !in_single && chars.peek() == Some(&'<') => {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                    } else {
                        let strip_tabs = chars.peek() == Some(&'-');
                        if strip_tabs {
                            chars.next();
                        }
                        while chars.peek().is_some_and(|c| bash_blank(*c)) {
                            chars.next();
                        }
                        let mut term = String::new();
                        while let Some(&c) = chars.peek() {
                            if bash_blank(c) || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')')
                            {
                                break;
                            }
                            chars.next();
                            if !matches!(c, '"' | '\'' | '\\') {
                                term.push(c);
                            }
                        }
                        pending_heredocs.push((term, strip_tabs));
                    }
                }
                '#' if !in_double && !in_single && bash_blank(prev) => break,
                _ => {}
            }
            prev = c;
        }
        if heredoc.is_none() && !pending_heredocs.is_empty() {
            heredoc = Some(pending_heredocs.remove(0));
        }
    }
    kept.join("\n")
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Blanks and backslash-newline continuations, so a value pushed onto the
/// next line is still read as the value.
fn skip_blanks(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start();
        match rest.strip_prefix("\\\n") {
            Some(after) => rest = after,
            None => return rest,
        }
    }
}

/// One `--arg <name> <value>` style operand: the whole shell word, quotes
/// included. `quoted` is false when any bare segment of the word carries an
/// expansion, whose size the scan cannot read with confidence.
struct JqFlagValue<'a> {
    name: &'a str,
    value: &'a str,
    quoted: bool,
}

/// Length of the shell word at the start of `rest` and whether every bare
/// segment of it is free of `$`, backtick and backslash. Bash joins
/// adjacent quoted and bare segments into one word (`"$a"$b`,
/// `"x""$(cmd)"`), so every segment is read up to an unquoted blank.
fn shell_word(rest: &str) -> (usize, bool) {
    let bytes = rest.as_bytes();
    let mut end = 0;
    let mut quoted = true;
    while end < bytes.len() {
        match bytes[end] {
            b'"' => {
                end += 1;
                while end < bytes.len() && bytes[end] != b'"' {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                end = (end + 1).min(bytes.len());
            }
            b'\'' => {
                end += 1;
                while end < bytes.len() && bytes[end] != b'\'' {
                    end += 1;
                }
                end = (end + 1).min(bytes.len());
            }
            // Only bash's blank metacharacters end a word; a CR or FF
            // inside the word is just a byte of it.
            b' ' | b'\t' | b'\n' => break,
            // Bash deletes a backslash-newline, so what follows it joins
            // this word unless it is blank: `"$a"\<nl>$big` is one word,
            // `"$a"\<nl>  --arg` is two.
            b'\\' if bytes.get(end + 1) == Some(&b'\n') => match bytes.get(end + 2) {
                Some(next) if !matches!(next, b' ' | b'\t' | b'\n') => end += 2,
                _ => break,
            },
            c => {
                if matches!(c, b'$' | b'`' | b'\\') {
                    quoted = false;
                }
                end += 1;
            }
        }
    }
    (end.min(rest.len()), quoted)
}

/// The shell words after a `--arg <name>` / `--rawfile <name>` flag: the
/// name word and the value word. jq binds any string as a name (`--arg
/// -r "$big"` is legal), so the name word is checked like the value and
/// an expansion sitting in name position is refused the same way.
fn jq_flag_value<'a>(code: &'a str, flag: &str) -> Vec<JqFlagValue<'a>> {
    let mut hits = Vec::new();
    for (idx, _) in code.match_indices(flag) {
        let rest = &code[idx + flag.len()..];
        if !(rest.starts_with(|c: char| c.is_whitespace()) || rest.starts_with("\\\n")) {
            continue;
        }
        let rest = skip_blanks(rest);
        let (name_end, name_quoted) = shell_word(rest);
        let name_word = &rest[..name_end];
        let name = name_word.trim_matches(|c| c == '\'' || c == '"');
        let rest = skip_blanks(&rest[name_end..]);
        let (end, quoted) = shell_word(rest);
        let value = &rest[..end];
        hits.push(JqFlagValue {
            name,
            value: name_word,
            quoted: name_quoted,
        });
        hits.push(JqFlagValue {
            name,
            value,
            quoted,
        });
    }
    hits
}

/// Every `$name` / `${name...}` expansion inside a double-quoted value.
fn expanded_vars(value: &str) -> Vec<&str> {
    let mut vars = Vec::new();
    let mut rest = value;
    while let Some(pos) = rest.find('$') {
        let after = &rest[pos + 1..];
        let body = after.strip_prefix('{').unwrap_or(after);
        let end = body.find(|c: char| !is_name_char(c)).unwrap_or(body.len());
        if end > 0 {
            vars.push(&body[..end]);
        }
        rest = &body[end..];
    }
    vars
}

/// The argv-pin violations in one script's text; `rel` is its path under
/// assets/agents, which selects the allow-list and prefixes each message.
fn jq_argv_violations(rel: &str, script: &str) -> Vec<String> {
    let code = code_lines(script);
    let allowed: &[&str] = JQ_ARG_ALLOW_LIST
        .iter()
        .find(|(script, _)| *script == rel)
        .map_or(&[], |(_, vars)| vars);
    let mut violations = Vec::new();

    for flag in ["--rawfile", "--slurpfile"] {
        for JqFlagValue { name, value, .. } in jq_flag_value(&code, flag) {
            // Any segment of the word may be the operand bash hands jq, so the
            // whole word is read, quotes included.
            let joined: String = value
                .chars()
                .filter(|c| !matches!(c, '"' | '\'' | '\\'))
                .collect();
            if value.contains("<(") {
                violations.push(format!(
                    "{rel}: `{flag} {name} <(...)` is a process substitution; jq.exe cannot open it"
                ));
            } else if joined.contains("/dev/") || joined.contains("/proc/") {
                violations.push(format!(
                    "{rel}: `{flag} {name} {value}` names an MSYS device or /proc entry; jq.exe cannot open it"
                ));
            }
        }
    }
    // Positional operands carry no name to allow-list, so the flags that
    // introduce them are refused outright.
    for flag in ["--args", "--jsonargs"] {
        for line in code.lines().filter(|line| {
            line.split_whitespace()
                .any(|token| token.trim_end_matches('\\') == flag)
        }) {
            violations.push(format!(
                "{rel}: `{flag}` puts positional operands on jq's argv ({}); {JQ_ARGV_RULE}",
                line.trim()
            ));
        }
    }
    for flag in ["--arg", "--argjson"] {
        for JqFlagValue {
            name,
            value,
            quoted,
        } in jq_flag_value(&code, flag)
        {
            if value.contains("$(") || value.contains('`') || value.contains("${!") {
                violations.push(format!(
                    "{rel}: `{flag} {name}` runs a command substitution or indirect expansion, whose size nothing bounds"
                ));
                continue;
            }
            if !quoted {
                violations.push(format!(
                    "{rel}: `{flag} {name} {value}` is an unquoted expansion; double-quote it so the scan can read it"
                ));
                continue;
            }
            for var in expanded_vars(value) {
                if !allowed.contains(&var) {
                    violations.push(format!(
                        "{rel}: `{flag} {name}` expands ${var}, which is not in the allow-list of bounded variables"
                    ));
                }
            }
        }
    }
    violations
}

/// Each bypass shape the scan must refuse, run against an in-memory script
/// so the pin itself is under test, next to the shapes it must accept. The
/// allow-list in play is resolve_step.sh's.
#[test]
fn jq_argv_pin_catches_every_known_bypass_shape() {
    let rel = "step-runner/scripts/resolve_step.sh";
    let slipped: Vec<&str> = [
        (
            "command substitution",
            r#"jq -nc --arg r "$(jq -r .review_report <<< "$GRAPH_STATE")" '{}'"#,
        ),
        ("backtick", "jq -nc --arg r \"`cat report`\" '{}'"),
        ("indirect expansion", r#"jq -nc --arg r "${!ref}" '{}'"#),
        (
            "line continuation",
            "jq -nc --arg sp \\\n  \"$step_plan\" '{}'",
        ),
        ("bare word", "jq -nc --arg sp $step_plan '{}'"),
        ("double-quoted name", r#"jq -nc --arg "r" "$big" '{}'"#),
        ("argjson", r#"jq -nc --argjson big "$big" '{}'"#),
        ("rawfile on /dev", r#"jq -nc --rawfile x /dev/stdin '{}'"#),
        (
            "rawfile process substitution",
            r#"jq -nc --rawfile x <(printf '%s' "$big") '{}'"#,
        ),
        (
            "slurpfile on /dev",
            r#"jq -nc --slurpfile x /dev/stdin '{}'"#,
        ),
        (
            "slurpfile process substitution",
            r#"jq -nc --slurpfile x <(printf '%s' "$big") '{}'"#,
        ),
        ("positional args", r#"jq -nc '$ARGS' --args "$big""#),
    ]
    .into_iter()
    .filter(|(_, script)| jq_argv_violations(rel, script).is_empty())
    .map(|(label, _)| label)
    .collect();
    assert!(slipped.is_empty(), "slipped past the pin: {slipped:?}");

    for (label, script) in [
        ("literal string", r#"jq -nc --arg r "fixed text" '{}'"#),
        (
            "allow-listed variable",
            r#"jq -nc --arg pd "$project_dir" '{}'"#,
        ),
        (
            "allow-listed argjson",
            r#"jq -nc --argjson sn "$step_number" '{}'"#,
        ),
        (
            "rawfile on a real file",
            r#"jq -nc --rawfile sp "$spill/sp" '{}'"#,
        ),
        (
            "slurpfile on a real file",
            r#"jq -nc --slurpfile x "$spill/fo" '{}'"#,
        ),
        (
            "quoted-value scan reaches the real variable",
            "jq -nc \\\n  --arg pd \\\n  \"$project_dir\" '{}'",
        ),
    ] {
        let found = jq_argv_violations(rel, script);
        assert!(found.is_empty(), "{label} was flagged: {found:?}");
    }
}

/// On Windows the graph engine's scripts run under MSYS bash but spawn the
/// native jq.exe, whose whole command line is capped at 32,767 chars and
/// which cannot open an MSYS `/dev/fd` pipe. MAX_STATE_SIZE_BYTES is 32 KiB,
/// so any state field handed to jq via `--arg "$var"` or
/// `--rawfile x <(...)` is broken there by construction. This walks every
/// shipped script and holds each `--arg` / `--argjson` to the allow-list of
/// variables whose size is visibly bounded, and refuses `--args` /
/// `--jsonargs` outright. It only reads files, so it runs on every OS,
/// Windows included.
#[test]
fn shipped_scripts_never_put_state_sized_text_on_jq_argv() {
    let root = asset("");
    let mut scripts = Vec::new();
    shell_scripts_under(&root, &mut scripts);
    scripts.sort();
    assert!(!scripts.is_empty(), "no scripts under {}", root.display());

    let mut violations = Vec::new();
    for path in &scripts {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        violations.extend(jq_argv_violations(&rel, &fs::read_to_string(path).unwrap()));
    }

    assert!(
        violations.is_empty(),
        "{JQ_ARGV_RULE}\n{}",
        violations.join("\n")
    );
    for (script, _) in JQ_ARG_ALLOW_LIST {
        assert!(
            scripts.iter().any(|p| p.ends_with(script)),
            "allow-list names a script that no longer ships: {script}"
        );
    }
}

// ---- the Windows argv contract, observed on this OS ----

/// A `jq` shim for the front of PATH that appends the byte total of every
/// argv it receives to `log`, then hands over to the real jq. The shipped
/// scripts call `jq` by bare name, so this sees exactly what jq.exe would
/// be asked to carry on its command line on Windows.
#[cfg(unix)]
fn jq_argv_shim(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let real = which::which("jq").expect("jq resolved by tools_missing");
    let log = dir.join("jq-argv.log");
    let bin = dir.join("shim-bin");
    fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("jq");
    fs::write(
        &shim,
        format!(
            "#!/bin/sh\nn=0\nfor a in \"$@\"; do n=$((n+${{#a}}+1)); done\n\
             printf '%s\\n' \"$n\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

/// `n` bytes of text with the characters jq must escape (quotes,
/// backslashes, tabs, a red mark, multibyte), ending without a newline so
/// `$(...)` capture cannot alter it.
fn payload(n: usize) -> String {
    let unit = "line \u{1F534} with \"quotes\" and \\back\\slash and\ttab and \u{FC}n\u{EF}\n";
    let mut text = String::new();
    while text.len() < n {
        text.push_str(unit);
    }
    text.push_str("PAYLOAD END");
    text
}

/// Every shipped script that forwards a state-sized field to jq must keep
/// that field off jq's argv: on Windows the whole jq.exe command line is
/// capped at 32,767 chars and MAX_STATE_SIZE_BYTES is 32 KiB. With ~40 KB
/// in every such field, every jq invocation the five scripts make stays
/// under 8 KiB of argv while the field still arrives intact in the output.
/// Unix only: the shim relies on an executable bit and `#!/bin/sh`.
#[cfg(unix)]
#[test]
fn state_sized_fields_reach_jq_off_argv_in_every_shipped_script() {
    if tools_missing() {
        return;
    }
    let fx = fixture_dir("jq-argv");
    let dir = fx.0.as_path();
    let (shim_bin, log) = jq_argv_shim(dir);
    let path = format!(
        "{}:{}",
        shim_bin.display(),
        env::var("PATH").unwrap_or_default()
    );
    let envs: &[(&str, &str)] = &[("PATH", path.as_str())];
    let big = payload(40_000);
    assert!(big.len() > 32_767, "payload must exceed the Windows cap");

    // route_review: the review report rides fix_instructions.
    let out = run_script_json(
        "step-runner/scripts/route_review.sh",
        dir,
        &serde_json::json!({"review_report": big, "review_attempts": 0, "max_review_attempts": 2}),
        envs,
    );
    assert_eq!(str_field(&out, "_next"), "implement");
    assert_eq!(out["review_attempts"], 1);
    assert!(str_field(&out, "fix_instructions").ends_with(&big));

    // revise_from_choice: the user's feedback rides fix_instructions.
    let out = run_script_json(
        "step-runner/scripts/revise_from_choice.sh",
        dir,
        &serde_json::json!({"user_feedback": big}),
        envs,
    );
    assert_eq!(str_field(&out, "_next"), "implement");
    assert!(str_field(&out, "fix_instructions").ends_with(&big));

    // final_format: the findings body is trimmed to its heading and kept.
    let out = run_script_json(
        "librarian/scripts/final_format.sh",
        dir,
        &serde_json::json!({"findings": format!("narrative preamble\n## Findings\n{big}")}),
        envs,
    );
    assert_eq!(str_field(&out, "_next"), "end_success");
    assert_eq!(str_field(&out, "findings"), format!("## Findings\n{big}"));

    // resolve_step: three document bodies, each cut by head -c.
    let plans = dir.join("plans");
    fs::create_dir_all(plans.join("steps")).unwrap();
    fs::create_dir_all(plans.join("handoffs")).unwrap();
    let ascii_line = "plan line with \"quotes\" and \\slash and\ttab 0123456789\n";
    let plan = format!(
        "---\ntitle: second\nstatus: pending\n---\n{}",
        lines_of(ascii_line, 30_000)
    );
    fs::write(plans.join("steps/02-second.md"), &plan).unwrap();
    fs::write(
        plans.join("steps/01-first.md"),
        "---\ntitle: first\nstatus: complete\n---\nfirst\n",
    )
    .unwrap();
    let handoff = format!(
        "---\nresult: complete\n---\n{}",
        lines_of(ascii_line, 20_000)
    );
    fs::write(plans.join("handoffs/01-first.md"), &handoff).unwrap();
    let notes = lines_of(ascii_line, 10_000);
    fs::write(plans.join("NOTES.md"), &notes).unwrap();
    let project = dir.to_str().unwrap();
    let out = run_script_json(
        "step-runner/scripts/resolve_step.sh",
        dir,
        &serde_json::json!({}),
        &[
            ("PATH", path.as_str()),
            ("LLM_AGENT_VAR_PROJECT_DIR", project),
            ("LLM_AGENT_VAR_STEP", "2"),
        ],
    );
    assert_eq!(str_field(&out, "_next"), "orient");
    assert_eq!(str_field(&out, "step_plan"), head_c(&plan, 24_000));
    assert_eq!(str_field(&out, "prev_handoff"), head_c(&handoff, 16_000));
    assert_eq!(str_field(&out, "notes"), head_c(&notes, 8_000));

    // verify_format_lint: a 40 KB format transcript and a 40 KB red lint.
    let fmt_cmd =
        "python3 -c \"import sys; sys.stdout.write(('fmt line ' + 'f'*70 + chr(10))*500)\"";
    let lint_cmd = "python3 -c \"import sys; sys.stdout.write(('lint line ' + 'l'*70 + chr(10))*500)\"; exit 2";
    if which::which("python3").is_ok() {
        let out = run_script_json(
            "step-runner/scripts/verify_format_lint.sh",
            dir,
            &serde_json::json!({"project_dir": project}),
            &[
                ("PATH", path.as_str()),
                ("FORMAT_CMD", fmt_cmd),
                ("LINT_CMD", lint_cmd),
            ],
        );
        assert_eq!(str_field(&out, "_next"), "fix_loop_gate");
        assert_eq!(out["lint_ok"], false);
        assert!(str_field(&out, "format_output").len() > 32_767);
        assert!(str_field(&out, "lint_output").len() > 32_767);
    } else {
        eprintln!("python3 not on PATH: verify_format_lint transcript leg skipped");
    }

    let sizes: Vec<usize> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| l.trim().parse().unwrap())
        .collect();
    assert!(sizes.len() >= 5, "expected one line per jq call: {sizes:?}");
    let largest = sizes.iter().copied().max().unwrap();
    assert!(
        largest < 8 * 1024,
        "a shipped script put {largest} bytes on jq's argv with ~40 KB fields; Windows caps the \
         whole jq.exe command line at 32,767 chars, so state-sized text must go on stdin or \
         through --rawfile on a real file (all argv totals: {sizes:?})"
    );
}

// ---- the bash resolver refuses a System32 launcher ----

/// Child half of the resolver probe: prints what `bash_program` resolves
/// to under the PATH the parent set. Ignored so a plain run never executes
/// it; the parent spawns this binary with `--ignored --exact`.
#[test]
#[ignore] // child half of a probe, run by its parent via --ignored --exact; not a skipped test
fn bash_program_probe_child() {
    match bash_program() {
        Some(p) => println!("BASH_PROGRAM={}", p.display()),
        None => println!("BASH_PROGRAM=none"),
    }
}

#[cfg(unix)]
fn resolver_answer(path_env: &str) -> String {
    let exe = env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "bash_program_probe_child",
            "--nocapture",
        ])
        .env("PATH", path_env)
        .output()
        .expect("spawn the test binary");
    let (_, stdout, stderr) = run(out);
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("BASH_PROGRAM="))
        .unwrap_or_else(|| panic!("no BASH_PROGRAM line\nstdout: {stdout}\nstderr: {stderr}"))
        .to_string()
}

/// A `bash` that lives under a `System32` component (any letter case) is
/// the WSL launcher, not a shell. The resolver must skip it even when it
/// leads PATH, and must report nothing when it is the only candidate. The
/// decoy is a real PATH hit: a plain lookup picks it first. Unix only: the
/// decoy needs an executable bit, which `which` on Windows reads as PATHEXT.
#[cfg(unix)]
#[test]
fn bash_program_skips_a_system32_launcher_that_leads_path() {
    use std::os::unix::fs::PermissionsExt;
    if tools_missing() {
        return;
    }
    let fx = fixture_dir("system32");
    let decoy_dir = fx.0.join("Windows").join("SYSTEM32");
    fs::create_dir_all(&decoy_dir).unwrap();
    let decoy = decoy_dir.join("bash");
    fs::write(
        &decoy,
        "#!/bin/sh\necho 'Windows Subsystem for Linux has no installed distributions.'\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o755)).unwrap();

    let real_path = env::var("PATH").unwrap();
    let expected = bash_program().unwrap();
    let led_by_decoy = format!("{}:{real_path}", decoy_dir.display());

    // Control: a plain PATH lookup takes the decoy, so skipping it is the
    // resolver's doing.
    let plain = which::which_in("bash", Some(&led_by_decoy), env::current_dir().unwrap()).unwrap();
    assert_eq!(plain, decoy, "the decoy must lead a plain PATH lookup");

    let chosen = resolver_answer(&led_by_decoy);
    assert_eq!(
        Path::new(&chosen),
        expected,
        "the resolver must step over the System32 entry to the real bash"
    );
    assert!(
        !Path::new(&chosen)
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case("system32")),
        "{chosen}"
    );

    let only_decoy = decoy_dir.display().to_string();
    assert_eq!(
        resolver_answer(&only_decoy),
        "none",
        "with only the launcher on PATH the harness must skip, not spawn it"
    );
}

/// Each listed routing gate draws a "script crashed" edge in its agent's
/// README to the node that crash lands on, so a reader of the diagram sees
/// where each crash goes. The step-runner README also keeps its engineered
/// fail-open edges, the debt_scan hop between verify_tests and
/// edge_case_sweep, and check_handoff's "failed twice" edge into
/// end_failure; the coder README keeps the edges into select_fault. Every
/// README names where a crashed gate's error surfaces.
#[test]
fn readme_diagrams_draw_the_fail_closed_gate_edges_and_keep_the_open_ones() {
    for (agent, crash_edges, open_edges) in [
        (
            "step-runner",
            &[
                ("route_staleness", "end_failure"),
                ("route_sweep", "end_failure"),
                ("route_review", "end_failure"),
                ("debt_scan", "edge_case_sweep"),
            ][..],
            &[
                "independent_review -. \"2 attempts failed\" .-> write_handoff",
                "edge_case_sweep -. \"LLM fault\" .-> write_handoff",
                "verify_tests -->|\"pass\"| debt_scan",
                "debt_scan --> edge_case_sweep",
                "check_handoff -->|\"failed twice\"| end_failure",
            ][..],
        ),
        (
            "coder",
            &[
                ("route_complexity", "gate_approval"),
                ("route_review_result", "end_failure"),
                ("self_review_fault", "end_failure"),
                ("analyze_fault", "end_failure"),
                ("implement_fault", "end_failure"),
                ("impact_facts", "select_fault"),
                ("select_fault", "end_failure"),
            ][..],
            &[
                "select_checks -. \"selection died\" .-> select_fault",
                "verify_tests -->|\"selected command ran no test\"| select_fault",
            ][..],
        ),
    ] {
        let readme = fs::read_to_string(asset(&format!("{agent}/README.md"))).unwrap();
        for (gate, target) in crash_edges {
            let edge = format!("{gate} -. \"script crashed\" .-> {target}");
            assert!(
                readme.lines().any(|l| l.trim() == edge),
                "{agent} README lacks the mermaid edge `{edge}`"
            );
        }
        for edge in open_edges {
            assert!(
                readme.lines().any(|l| l.trim() == *edge),
                "{agent} README lost the edge `{edge}`"
            );
        }
        assert!(
            readme.contains("Last script error:"),
            "{agent} README must tell the reader where a crashed gate's error surfaces"
        );
    }
}

/// A `mktemp -d` for the front of PATH that hands out a directory nobody can
/// write into and records its path, so the spill-directory step succeeds
/// and only the document writes can fail.
#[cfg(unix)]
fn mktemp_with_read_only_dirs(dir: &Path, record: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = which::which("mktemp").expect("mktemp on PATH");
    let bin = dir.join("mktemp-ro-bin");
    fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("mktemp");
    fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = -d ]; then\n    d=$('{real}' \"$@\") || exit 1\n    chmod 555 \"$d\" && printf '%s\\n' \"$d\" > '{record}' && printf '%s\\n' \"$d\"\n    exit $?\n  fi\ndone\nexec '{real}' \"$@\"\n",
            real = real.display(),
            record = record.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// When a spill write fails (here: the spill directory is read-only, the
/// shape of a full or read-only TMPDIR), resolve_step.sh stops before jq
/// with exit 1, an empty stdout and a stderr line naming the file it could
/// not write, and the EXIT trap still removes the spill directory. A
/// truncated document must never be read back as a valid, shorter plan.
/// Unix only: the failure is induced through file modes, which root
/// ignores, so the test states its reason and returns under uid 0.
#[cfg(unix)]
#[test]
fn a_failed_spill_write_stops_resolve_step_before_jq_and_names_the_file() {
    if tools_missing() {
        return;
    }
    let uid = Command::new("id").arg("-u").output().expect("id -u");
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        // Root writes through a 555 directory, so the induced failure
        // cannot happen; the mode-based shape has no root equivalent.
        eprintln!("skipping: running as root, read-only directories do not refuse writes");
        return;
    }
    let dir = fixture_dir("spill-write-fails");
    one_step_project(&dir.0);
    let plan_path = dir.0.join("plans/steps/01-first.md");
    let plan_before = fs::read(&plan_path).unwrap();
    let record = dir.0.join("spill-dir.txt");
    let shim_bin = mktemp_with_read_only_dirs(&dir.0, &record);
    let path = format!(
        "{}:{}",
        shim_bin.display(),
        env::var("PATH").unwrap_or_default()
    );
    let tmp = dir.0.join("private-tmp");
    fs::create_dir_all(&tmp).unwrap();

    let (code, stdout, stderr) = run_script(
        "step-runner/scripts/resolve_step.sh",
        &dir.0,
        &serde_json::json!({}),
        &[
            ("PATH", path.as_str()),
            ("TMPDIR", tmp.to_str().unwrap()),
            ("LLM_AGENT_VAR_PROJECT_DIR", dir.0.to_str().unwrap()),
        ],
    );
    let spill = fs::read_to_string(&record)
        .expect("the mktemp shim recorded the spill directory")
        .trim()
        .to_string();
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout, "",
        "resolve_step.sh must not emit JSON after a failed spill write"
    );
    let expected = format!("resolve_step.sh: write to {spill}/sp failed");
    assert!(
        stderr.lines().any(|line| line == expected),
        "stderr must carry {expected:?}, got:\n{stderr}"
    );
    assert!(
        !Path::new(&spill).exists(),
        "the EXIT trap must remove the spill directory {spill} on the failure route too"
    );
    assert_eq!(
        entries_in(&tmp),
        Vec::<String>::new(),
        "resolve_step left files in TMPDIR after the failed write"
    );
    // The spill block runs before the plan file is rewritten to
    // `status: in-progress`, so the step is left exactly as it was found.
    assert_eq!(
        fs::read(&plan_path).unwrap(),
        plan_before,
        "a failed spill write must leave the step plan file untouched (no status rewrite)"
    );
}

/// The lines of the markdown bullet that starts with `prefix`, including
/// its indented continuation lines.
fn bullet_lines<'a>(doc: &'a str, prefix: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = doc
        .lines()
        .skip_while(|l| !l.starts_with(prefix))
        .take_while(|l| l.starts_with(prefix) || l.starts_with("  "))
        .collect();
    assert!(!lines.is_empty(), "no bullet starting with {prefix:?}");
    lines
}

/// CODER_FAILED now has three causes (fix budget spent, verification gate
/// crashed twice, routing gate crashed), so the step-runner's
/// blocking_reason for it is cause-neutral: the same label for every
/// cause-shaped coder report, never a fix-loop label. The sisyphus
/// instructions that read that result name all three causes.
#[test]
fn step_runner_route_coder_result_failed_label_is_cause_neutral_and_sisyphus_names_the_causes() {
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("route-coder-failed-causes");
    let mut labels = Vec::new();
    for body in [
        "fix-loop exhausted; build/tests still failing\n\nCODER_FAILED",
        "Verification gate error: script 'verify_tests' failed: x\n\nCODER_FAILED",
        "Last script error: script 'route_review_result' failed: y\n\nCODER_FAILED",
        "CODER_FAILED",
    ] {
        let out = run_script_json(
            "step-runner/scripts/route_coder_result.sh",
            &dir.0,
            &serde_json::json!({
                "coder_result": body,
                "gate_error": VERIFY_CRASH,
                "last_script_error": VERIFY_CRASH,
            }),
            &[],
        );
        assert_eq!(str_field(&out, "_next"), "end_failure", "{out}");
        let label = str_field(&out, "blocking_reason").to_string();
        assert_eq!(label, "coder failed; see coder result", "{out}");
        assert!(
            !label.contains("fix-loop") && !label.contains("exhausted"),
            "label names one cause for a three-cause outcome: {label}"
        );
        labels.push(label);
    }
    labels.dedup();
    assert_eq!(
        labels.len(),
        1,
        "the label must not vary by cause: {labels:?}"
    );

    let sisyphus = fs::read_to_string(asset("sisyphus/instructions.md")).unwrap();
    let bullet = bullet_lines(&sisyphus, "- `CODER_FAILED`")
        .join(" ")
        .to_lowercase();
    assert!(
        bullet.contains("budget") || bullet.contains("exhausted"),
        "sisyphus CODER_FAILED bullet must name the spent fix budget: {bullet}"
    );
    assert!(
        bullet.contains("verification gate") && bullet.contains("crashed"),
        "sisyphus CODER_FAILED bullet must name the verification-gate crash: {bullet}"
    );
    assert!(
        bullet.contains("routing") && bullet.contains("crash"),
        "sisyphus CODER_FAILED bullet must name the routing-gate crash: {bullet}"
    );
    // The session-continuity rule is the twin an orchestrator reads first;
    // it must not send a crashed gate back to the coder as a fix prompt.
    let continuity = bullet_lines(&sisyphus, "- Coder returned `CODER_FAILED`").join(" ");
    assert!(
        continuity.contains("Last script error:")
            && continuity.to_lowercase().contains("crashed gate")
            && continuity.contains("surface"),
        "sisyphus session-continuity rule must carve out a crashed gate: {continuity}"
    );
    let step = fs::read_to_string(asset("step-runner/README.md")).unwrap();
    let failed = bullet_lines(&step, "- `STEP_FAILED`").join(" ");
    assert!(
        failed.contains("Last script error:") && failed.to_lowercase().contains("crash"),
        "STEP_FAILED bullet must name the routing-gate crash and `Last script error:`: {failed}"
    );
}

/// The memory prompt tells agents that run state kept as a memory must carry
/// `type: run-state` with an `expires` date. The sisyphus run-state drill
/// file is exactly that, so both places that describe it must say so or the
/// orchestrator guidance contradicts the prompt it runs under.
#[test]
fn sisyphus_run_state_memory_is_typed_and_expiring() {
    let sisyphus = fs::read_to_string(asset("sisyphus/instructions.md")).unwrap();
    assert!(
        sisyphus.contains("written with `type: run-state` and `expires` set to tomorrow"),
        "sisyphus Memory row must type the run-state drill file and set expires"
    );
    assert!(
        sisyphus.contains("one `type: run-state` drill file with `expires`"),
        "sisyphus do-not-hoard rule must name the typed, expiring drill file"
    );
    let hoard = sisyphus
        .lines()
        .find(|l| l.starts_with("4. Do not hoard"))
        .expect("sisyphus instructions have a `4. Do not hoard` rule");
    assert!(
        hoard.is_ascii(),
        "the do-not-hoard rule must stay ASCII: {hoard}"
    );
}

/// verify_format_lint.sh writes the format transcript to a spill file for
/// `--rawfile`. When that write fails (a read-only spill directory stands
/// in for a full or read-only TMPDIR) the gate must stop before any result
/// jq runs: exit 1, an empty stdout and a stderr line naming the file it
/// could not write, with the EXIT trap still removing the spill directory.
/// A truncated transcript handed to jq would otherwise pass as a shorter,
/// valid gate result. Both the no-lint-command branch and the lint branch
/// sit behind the same write, so each is driven. Unix only: the failure is
/// induced through file modes, which root ignores.
#[cfg(unix)]
#[test]
fn a_failed_spill_write_stops_verify_format_lint_before_jq_and_names_the_file() {
    if tools_missing() {
        return;
    }
    let uid = Command::new("id").arg("-u").output().expect("id -u");
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        // Root writes through a 555 directory, so the induced failure
        // cannot happen; the mode-based shape has no root equivalent.
        eprintln!("skipping: running as root, read-only directories do not refuse writes");
        return;
    }
    let dir = fixture_dir("vfl-spill-write-fails");
    let tmp = dir.0.join("private-tmp");
    fs::create_dir_all(&tmp).unwrap();

    for (label, extra) in [
        ("no-lint-command", vec![("FORMAT_CMD", "echo formatted")]),
        (
            "lint-green",
            vec![
                ("FORMAT_CMD", "echo formatted"),
                ("LINT_CMD", "echo linted"),
            ],
        ),
        (
            "lint-red",
            vec![
                ("FORMAT_CMD", "echo formatted"),
                ("LINT_CMD", "echo lint failed; exit 2"),
            ],
        ),
    ] {
        let record = dir.0.join(format!("spill-dir-{label}.txt"));
        let shim_bin = mktemp_with_read_only_dirs(&dir.0.join(label), &record);
        let path = format!(
            "{}:{}",
            shim_bin.display(),
            env::var("PATH").unwrap_or_default()
        );
        let mut envs = vec![("PATH", path.as_str()), ("TMPDIR", tmp.to_str().unwrap())];
        envs.extend(extra);
        let (code, stdout, stderr) = run_script(
            "step-runner/scripts/verify_format_lint.sh",
            &dir.0,
            &serde_json::json!({ "project_dir": dir.0.to_str().unwrap() }),
            &envs,
        );
        let spill = fs::read_to_string(&record)
            .unwrap_or_else(|e| {
                panic!("[{label}] the mktemp shim recorded the spill directory: {e}")
            })
            .trim()
            .to_string();
        assert_eq!(code, 1, "[{label}] stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            stdout, "",
            "[{label}] verify_format_lint.sh must not emit JSON after a failed spill write"
        );
        let expected = format!("verify_format_lint.sh: write to {spill}/fo failed");
        assert!(
            stderr.lines().any(|line| line == expected),
            "[{label}] stderr must carry {expected:?}, got:\n{stderr}"
        );
        assert!(
            !stderr.contains("Could not open"),
            "[{label}] jq ran against the unwritten spill file:\n{stderr}"
        );
        assert!(
            !Path::new(&spill).exists(),
            "[{label}] the EXIT trap must remove the spill directory {spill} on the failure route too"
        );
        assert_eq!(
            entries_in(&tmp),
            Vec::<String>::new(),
            "[{label}] verify_format_lint left files in TMPDIR after the failed write"
        );
    }
}

/// Bash joins adjacent quoted and unquoted segments into one word, so
/// `--arg x "$short"$big` or `--arg x "x""$(cat big)"` hands jq the whole
/// expansion while a scan that stopped at the first closing quote would
/// only read the bounded head. Every segment of the operand word is read,
/// so these shapes are refused like their single-segment forms. The
/// accepted shapes stay accepted when the quote merely closes the word.
#[test]
fn jq_argv_pin_reads_every_segment_of_a_concatenated_operand() {
    let rel = "step-runner/scripts/resolve_step.sh";
    let slipped: Vec<&str> = [
        (
            "allow-listed head, bare tail",
            r#"jq -nc --arg r "$project_dir"$big '{}'"#,
        ),
        (
            "allow-listed head, quoted tail",
            r#"jq -nc --arg r "$project_dir""$big" '{}'"#,
        ),
        (
            "literal head, command substitution tail",
            r#"jq -nc --arg r "x""$(cat report)" '{}'"#,
        ),
        (
            "literal head, indirect expansion tail",
            r#"jq -nc --arg r "x"${!ref} '{}'"#,
        ),
        (
            "empty head, process substitution tail",
            r#"jq -nc --rawfile x ""<(printf '%s' "$big") '{}'"#,
        ),
        (
            "argjson with a quoted tail",
            r#"jq -nc --argjson n "$step_number""$big" '{}'"#,
        ),
    ]
    .into_iter()
    .filter(|(_, script)| jq_argv_violations(rel, script).is_empty())
    .map(|(label, _)| label)
    .collect();
    assert!(slipped.is_empty(), "slipped past the pin: {slipped:?}");

    for (label, script) in [
        (
            "two allow-listed segments",
            r#"jq -nc --arg r "$plans_dir/""$step_slug" '{}'"#,
        ),
        (
            "literal tail after an allow-listed head",
            r#"jq -nc --arg r "$project_dir"/plans '{}'"#,
        ),
        (
            "closing quote followed by the next flag",
            r#"jq -nc --arg r "$project_dir" --arg s "$step_slug" '{}'"#,
        ),
    ] {
        let found = jq_argv_violations(rel, script);
        assert!(found.is_empty(), "{label} was flagged: {found:?}");
    }
}

/// The operand grammar past the six concatenated shapes: single-quoted
/// segments (literal in bash), punctuation that merely closes the word,
/// `$'...'` quoting, a lone or escaped `$`, tabs and continuations around
/// the name, an unterminated quote at end of file, multibyte text, and a
/// comment-looking line inside a multi-line quoted value. Every row either
/// hands jq an unbounded expansion (refused) or provably does not
/// (accepted); none may panic the scan.
#[test]
fn jq_argv_pin_holds_at_the_edges_of_the_operand_grammar() {
    let rel = "step-runner/scripts/resolve_step.sh";
    let slipped: Vec<&str> = [
        (
            "ansi-c quoted tail",
            "jq -nc --arg r \"$project_dir\"$'\\n' '{}'",
        ),
        (
            "escaped dollar tail",
            r#"jq -nc --arg r "$project_dir"\$big '{}'"#,
        ),
        (
            "lone trailing dollar",
            r#"jq -nc --arg r "$project_dir"$ '{}'"#,
        ),
        ("tab-separated big", "jq -nc --arg\tr\t\"$big\" '{}'"),
        (
            "continuation after the name",
            "jq -nc --arg r\\\n  \"$big\" '{}'",
        ),
        ("unterminated quote at eof", r#"jq -nc --arg r "$big"#),
        (
            "escaped quote keeps the segment open",
            r#"jq -nc --arg r "a\"$big" '{}'"#,
        ),
        (
            "escaped backslash closes the segment, bare tail",
            r#"jq -nc --arg r "a\\"$big '{}'"#,
        ),
        (
            "multibyte head",
            "jq -nc --arg r \"\u{e9}\u{1F534}$big\" '{}'",
        ),
        (
            "comment-looking line inside a multi-line value",
            "jq -nc --arg r \"\n# $big\n\" '{}'",
        ),
        (
            "rawfile under a quoted spill dir then /proc",
            r#"jq -nc --rawfile x "$spill"/proc/self/fd/3 '{}'"#,
        ),
        (
            "rawfile on a quoted /dev path",
            r#"jq -nc --rawfile x "/dev/stdin" '{}'"#,
        ),
        (
            "slurpfile on /proc",
            r#"jq -nc --slurpfile x /proc/self/fd/0 '{}'"#,
        ),
        ("jsonargs", r#"jq -nc '$ARGS' --jsonargs "$big""#),
        // Bash deletes a backslash-newline glued to the flag, so `--args\<nl>`
        // followed by a blank is the flag `--args` and the operands on the
        // next line are positional: the flag check must see through the
        // continuation the way the name and value readers do.
        (
            "args flag with a continuation glued to it",
            "jq -n '$ARGS' --args\\\n \"$big\"",
        ),
        (
            "jsonargs flag with a continuation glued to it",
            "jq -n '$ARGS' --jsonargs\\\n 7",
        ),
        // Adjacent quoted and bare segments are one word to bash, so a device
        // path split by an empty or partial quote (`/d"ev"/stdin`) is still
        // `/dev/stdin` on jq's argv; the path check reads the joined word.
        (
            "rawfile on a device path split by a quoted segment",
            r#"jq -nc --rawfile x /d"ev"/stdin '{}'"#,
        ),
        (
            "rawfile on a device path led by a single-quoted segment",
            r#"jq -nc --rawfile x '/d'ev/fd/0 '{}'"#,
        ),
        (
            "slurpfile on a device path split by empty quotes",
            r#"jq -nc --slurpfile x /de''v/stdin '{}'"#,
        ),
        // A backslash outside single quotes escapes the next byte and is
        // deleted, so `/de\v/stdin` and `/dev\/stdin` are `/dev/stdin` on
        // jq's argv just as a quote-split path is.
        (
            "rawfile on a device path with a backslash-escaped byte",
            r#"jq -nc --rawfile x /de\v/stdin '{}'"#,
        ),
        (
            "rawfile on a device path with a backslash-escaped slash",
            r#"jq -nc --rawfile x /dev\/stdin '{}'"#,
        ),
        (
            "slurpfile on a proc path with a backslash-escaped byte",
            r#"jq -nc --slurpfile x /pro\c/self/fd/0 '{}'"#,
        ),
        // Quotes and backslashes mixed in one path word, and an ANSI-C
        // path: bash hands jq `/dev/stdin` in every case.
        (
            "rawfile on a device path mixing escaped quotes",
            r#"jq -nc --rawfile x /d\"e\"v/stdin '{}'"#,
        ),
        (
            "rawfile on an ansi-c device path",
            r#"jq -nc --rawfile x $'/dev/stdin' '{}'"#,
        ),
        (
            "rawfile on a device path with a doubled slash",
            r#"jq -nc --rawfile x /dev//stdin '{}'"#,
        ),
        // The name is a shell word like any other: jq binds whatever bash
        // hands it (`$ARGS.named["-r"]`), so a name that is not a plain
        // identifier must not make the reader take the name for the value
        // and skip the expansion that follows it.
        ("dash-led name", r#"jq -nc --arg -r "$big" '{}'"#),
        ("dot-led name", r#"jq -nc --arg .r "$big" '{}'"#),
        (
            "name with a trailing dash",
            r#"jq -nc --arg r- "$big" '{}'"#,
        ),
        (
            "argjson with a dash-led name",
            r#"jq -nc --argjson -n "$big" '{}'"#,
        ),
        (
            "rawfile with a dash-led name on a process substitution",
            r#"jq -nc --rawfile -n <(printf x) '{}'"#,
        ),
        (
            "carriage return then hash leads the name",
            "jq -nc --arg \r#r \"$big\" '{}'",
        ),
        // The expansion can land in the NAME word too (bash joins
        // `r\<nl>"$big"` into one word); the name is on argv all the same.
        (
            "continuation glues the expansion into the name",
            "jq -nc --arg r\\\n\"$big\" '{}'",
        ),
        ("the name is the expansion", r#"jq -nc --arg "$big" x '{}'"#),
    ]
    .into_iter()
    .filter(|(_, script)| jq_argv_violations(rel, script).is_empty())
    .map(|(label, _)| label)
    .collect();
    assert!(slipped.is_empty(), "slipped past the pin: {slipped:?}");

    for (label, script) in [
        (
            "closing paren after the word",
            r#"x=$(jq -nc --arg r "$project_dir") '{}'"#,
        ),
        (
            "semicolon after the word",
            r#"jq -nc --arg r "$project_dir"; true"#,
        ),
        (
            "pipe after the word",
            r#"jq -nc --arg r "$project_dir"| cat"#,
        ),
        (
            "tab-separated allow-listed",
            "jq -nc --arg\tr\t\"$project_dir\" '{}'",
        ),
        (
            "continuation after the name",
            "jq -nc --arg r\\\n  \"$project_dir\" '{}'",
        ),
        (
            "continuation right after the closing quote",
            "jq -nc --arg r \"$project_dir\"\\\n  --arg s \"$step_slug\" '{}'",
        ),
        (
            "empty single-quoted tail",
            r#"jq -nc --arg r "$project_dir"'' '{}'"#,
        ),
        (
            "single-quoted literal",
            r#"jq -nc --arg r 'fixed text' '{}'"#,
        ),
        (
            "length expansion is a small integer",
            r#"jq -nc --arg r "${#big}" '{}'"#,
        ),
        (
            "double-quoted name",
            r#"jq -nc --arg "r" "$project_dir" '{}'"#,
        ),
        (
            "single-quoted name",
            r#"jq -nc --arg 'r' "$project_dir" '{}'"#,
        ),
    ] {
        let found = jq_argv_violations(rel, script);
        assert!(found.is_empty(), "{label} was flagged: {found:?}");
    }

    // A single-quoted segment is literal in bash; the scan may read it
    // conservatively, but it must not panic and must still refuse the
    // unbounded double-quoted segment beside it.
    let found = jq_argv_violations(rel, r#"jq -nc --arg r "$big"'$(cmd)' '{}'"#);
    assert!(
        !found.is_empty(),
        "single-quoted tail hid the unbounded head"
    );
}

/// The comment strip tracks quote state the way bash does: an escaped quote
/// keeps a multi-line value open, an escaped backslash does not, nothing is
/// special inside single quotes, a trailing comment ends the line's quote
/// bookkeeping, and a `#` glued to a word is text. A backslash-newline is
/// deleted by bash's lexer, so the characters on both sides join into ONE
/// word unless the next line starts with a blank; the word reader must keep
/// reading across the pair exactly when bash does.
#[test]
fn jq_argv_pin_tracks_quotes_across_lines_and_continuations() {
    let rel = "step-runner/scripts/resolve_step.sh";
    let slipped: Vec<&str> = [
        (
            "continuation then a bare expansion joins the word",
            "jq -nc --arg r \"$project_dir\"\\\n$big '{}'",
        ),
        (
            "continuation then a quoted expansion joins the word",
            "jq -nc --arg r \"$project_dir\"\\\n\"$big\" '{}'",
        ),
        (
            "escaped quote keeps a multi-line value open across a hash line",
            "jq -nc --arg r \"a \\\" b\n# $big\n\" '{}'",
        ),
        (
            "hash glued to the word is text, not a comment",
            "jq -nc --arg r \"$project_dir\"#\"\n$big\n\" '{}'",
        ),
        (
            "continuation glues a hash line onto the word",
            "jq -nc --arg r \"$project_dir\"\\\n#$big\n'{}'",
        ),
        (
            "continuation between the flag and its name still names a flag",
            "jq -nc --arg\\\n r \"$big\" '{}'",
        ),
        (
            "two continuations in a row still join one word",
            "jq -nc --arg r \"$project_dir\"\\\n\\\n$big '{}'",
        ),
        // Only space, tab and newline end a word in bash; a carriage return
        // or form feed is an ordinary word character, so the bare segment
        // after it is still part of the operand bash hands jq.
        (
            "carriage return inside the word is not a word break",
            "jq -nc --arg r \"$project_dir\"\r$big '{}'",
        ),
        (
            "continuation then a form feed joins the word",
            "jq -nc --arg r \"$project_dir\"\\\n\x0c$big '{}'",
        ),
        // The same blank set decides whether a continuation glues the next
        // line's `#` onto the word: bash deletes the pair and the `#` starts
        // a comment only when a space or tab precedes it. A carriage return,
        // form feed or non-breaking space is a word byte there too, so the
        // hash line is operand text, not prose.
        (
            "a carriage return before the continuation still glues the hash line",
            "jq -nc --arg r \"$project_dir\"\r\\\n#$big\n'{}'",
        ),
        (
            "a form feed before the continuation still glues the hash line",
            "jq -nc --arg r \"$project_dir\"\x0c\\\n#$big\n'{}'",
        ),
        (
            "a non-breaking space before the continuation still glues the hash line",
            "jq -nc --arg r \"$project_dir\"\u{a0}\\\n#$big\n'{}'",
        ),
        // Two deleted pairs in a row leave `"$project_dir"#$big` as one word,
        // so a line holding only the continuation backslash carries the glue.
        (
            "a bare continuation line carries the glue onto the hash line",
            "jq -nc --arg r \"$project_dir\"\\\n\\\n#$big\n'{}'",
        ),
        (
            "an escaped backslash then a continuation still glues the hash line",
            "jq -nc --arg r \"$project_dir\"\\\\\\\n#$big\n'{}'",
        ),
        // The hash line can itself end in a continuation, or open a quote
        // the next hash line closes: bash deletes each pair and the whole
        // run is one word (`"$project_dir"##$big`), so every line of it is
        // operand text.
        (
            "a glued hash line that itself continues glues the next hash line",
            "jq -nc --arg r \"$project_dir\"\\\n#\\\n#$big\n'{}'",
        ),
        (
            "a glued hash line that opens a quote keeps the next hash line",
            "jq -nc --arg r \"$project_dir\"\\\n#\"\\\n#$big\n\" '{}'",
        ),
        // Leading bytes outside bash's blank set do not make a line a
        // comment: `\r#$big` is a word, and after `--arg r \<nl>` bash hands
        // it to jq as the value. The line is live even when another line
        // follows, so the dangling backslash is not what the pin may rely on.
        (
            "a carriage return then a hash leads the value line",
            "jq -nc --arg r \\\n\r#$big '{}'\necho done\n",
        ),
        (
            "a non-breaking space then a hash leads the value line",
            "jq -nc --arg r \\\n\u{a0}#$big '{}'\necho done\n",
        ),
        (
            "a form feed then a hash leads the name line",
            "jq -nc --arg \\\n\x0c#r \"$big\" '{}'\necho done\n",
        ),
        // A quote character is not always a quote to bash: `\'` inside
        // `$'...'` is an escape, a heredoc body is data, and the quotes inside
        // `$( )` nest independently of the quotes around it. If the strip
        // counts those, its quote parity drifts from bash's and the
        // `#`-leading line of a LATER quoted operand is dropped as a comment
        // while bash hands it to jq with the expansion glued on. The quote
        // bookkeeping must not drift on these everyday idioms.
        (
            "an ansi-c string with an escaped quote does not drift the parity",
            "x=$'a\\'b'\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        (
            "a heredoc body with an odd apostrophe does not drift the parity",
            "cat <<EOF >/dev/null\nit's\nEOF\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        (
            "a heredoc body with an odd double quote does not drift the parity",
            "cat <<EOF >/dev/null\nsay \"hi\nEOF\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        (
            "an odd quote nested in a command substitution does not drift the parity",
            "y=\"$(echo \"a'b\")\"\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        // Bash recognises `$'...'` only outside double quotes: inside `"..."`
        // the `$` is a dollar and the `'` is a character, so the `"` that
        // follows still closes. Treating it as ANSI-C swallows that closing
        // quote and the strip's parity drifts the other way: the `#`-led line
        // of the SAME operand is dropped as a comment while bash joins
        // `"$'"` + `'x'` + `"<nl>#$big<nl>"` into one value word.
        (
            "a dollar-quote inside double quotes is not an ansi-c string",
            "jq -nc --arg r \"$'\"'x'\"\n#$big\n\" '{}'\n",
        ),
        // A subshell or grouping paren inside `$( )` is ordinary bash grammar
        // (`out=$( (cd "$d" && make) 2>&1 )`): its `)` closes the group, not
        // the substitution, so the saved quote state must not be restored
        // there. Restoring it early leaves the parity inverted for the rest
        // of the line and the LATER operand's `#`-led line is dropped.
        (
            "a subshell inside a command substitution does not end the substitution early",
            "y=\"$( (echo a) && echo \"it's\" )\"\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        (
            "a grouping paren inside a bare command substitution does not end it early",
            "y=$( (cd /) && echo 'it\"s' )\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // `$( )` nested inside backticks: its `)` closes the inner frame, so
        // the backtick that follows must restore the state saved at the
        // backtick, not the one saved at `$(`. Otherwise the outer `"` is
        // read as an opener and the LATER operand's `#`-led line is dropped.
        (
            "a command substitution inside backticks restores the outer quote state",
            "y=\"`echo $(echo a) b`\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // The reverse nesting: a backtick opened inside `$( )` must close
        // its own frame, not the one saved at `$(`, or the outer `"` is
        // left open and the LATER operand's `#`-led line is dropped.
        (
            "backticks inside a command substitution restore the outer quote state",
            "y=\"$(echo `date` x)\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // A paren inside quotes within a frame is a character, not a group
        // opener or closer: `$( echo "(" )` and `$( echo $')' )` are closed
        // by their own `)`. Counting the quoted paren would leave the frame
        // open (or pop it early) and the LATER dq operand's hash line would
        // be dropped.
        (
            "a paren inside double quotes within a command substitution is not a group",
            "y=\"$( echo \"(\" )\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        (
            "a paren inside single quotes within a command substitution is not a group",
            "y=\"$( echo '(' )\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        (
            "a closing paren inside an ansi-c string within a command substitution does not pop",
            "y=\"$( echo $')' )\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // The group depth is a property of the frame, not of the line: a
        // group opened before a continuation is still open after it.
        (
            "a group depth survives a continuation inside a command substitution",
            "y=\"$( (echo a) \\\n && echo b )\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // A heredoc body inside a frame is data for the frame too: its `)`
        // and its quotes drive nothing.
        (
            "a heredoc body inside a command substitution does not close it",
            "y=\"$(cat <<EOF\n)\nEOF\n)\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        (
            "an odd quote in a heredoc body inside a command substitution does not drift the parity",
            "y=\"$(cat <<EOF\nit's\nEOF\n)\"\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        // Inside a frame, outside quotes, a `#`-leading line is a comment
        // just as it is at the top level: a paren or a quote in it is prose.
        (
            "a comment line inside a command substitution does not count its paren",
            "y=\"$(\n# note (\necho a\n)\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        (
            "a comment line inside a command substitution does not open a quote",
            "y=\"$(\n# it's\necho a\n)\"\njq -nc --arg r '\n#'\"$big\"'\n' '{}'\n",
        ),
        // Three frames deep, each closer pops its own kind.
        (
            "backticks inside a command substitution with an inner substitution pop in order",
            "y=\"$( echo `echo $(echo a)` )\"\njq -nc --arg r \"\n#$big\n\" '{}'\n",
        ),
        // A top-level subshell around the jq call is plain grammar: its
        // parens never touch the quote state.
        (
            "a subshell around the jq call does not hide its operand",
            "( cd /tmp && jq -nc --arg r \"\n#$big\n\" '{}' )\n",
        ),
    ]
    .into_iter()
    .filter(|(_, script)| jq_argv_violations(rel, script).is_empty())
    .map(|(label, _)| label)
    .collect();
    assert!(slipped.is_empty(), "slipped past the pin: {slipped:?}");

    for (label, script) in [
        (
            "a blank before the continuation keeps the hash line a comment",
            "jq -nc --arg r \"$project_dir\" \\\n# --arg x \"$big\"\n'{}'",
        ),
        (
            "escaped backslash closes the quote before a comment line",
            "jq -nc --arg r \"a\\\\\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a double quote inside single quotes opens nothing",
            "jq -nc --arg r '\"' '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a backslash inside single quotes is literal",
            "jq -nc --arg r 'a\\' '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "an apostrophe in a trailing comment does not flip parity",
            "jq -nc --arg r \"$project_dir\" '{}' # don't\n# --arg x \"$big\"\n",
        ),
        (
            "a multi-line value closes, then a real comment follows",
            "jq -nc --arg r \"\ntext\n\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "continuation then a literal tail",
            "jq -nc --arg r \"$project_dir\"\\\n'x' '{}'",
        ),
        (
            "continuation then a closing paren",
            "x=$(jq -nc --arg r \"$project_dir\"\\\n)",
        ),
        (
            "continuation then an indented next operand",
            "jq -nc --arg r \"$project_dir\"\\\n\t--arg s \"$step_slug\" '{}'",
        ),
        (
            "continuation between the flag and its name, bounded value",
            "jq -nc --arg\\\n r \"$project_dir\" '{}'",
        ),
        (
            "a tab before the continuation keeps the hash line a comment",
            "jq -nc --arg r \"$project_dir\"\t\\\n#$big\n'{}'",
        ),
        (
            "a blank, then a bare continuation line, keeps the hash line a comment",
            "jq -nc --arg r \"$project_dir\" \\\n\\\n#$big\n'{}'",
        ),
        (
            "a space leading the glued line keeps its hash a comment",
            "jq -nc --arg r \"$project_dir\"\\\n #$big\n'{}'",
        ),
        (
            "a bare continuation line, then a space, keeps the hash line a comment",
            "jq -nc --arg r \"$project_dir\"\\\n\\\n #$big\n'{}'",
        ),
        // A comment ends at its newline whatever it ends in, so its trailing
        // backslash glues nothing onto the next hash line.
        (
            "a comment's own trailing backslash does not glue the next hash line",
            "jq -nc --arg r \"$project_dir\" \\\n# x \\\n#--arg q \"$big\"\n'{}'",
        ),
        // The mirror of the two drift rows above: bash is balanced after
        // `x="$'"` and after `$( (a) && b )`, so the hash line that follows
        // each is a comment.
        (
            "a dollar then a quote inside double quotes closes normally",
            "x=\"$'\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a subshell inside a command substitution leaves the parity balanced",
            "y=\"$( (echo a) && echo b )\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a quoted paren inside a command substitution leaves the parity balanced",
            "y=\"$( echo \"(\" )\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a heredoc inside a command substitution leaves the parity balanced",
            "y=\"$(cat <<EOF\n)\nEOF\n)\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "a comment line inside a command substitution leaves the parity balanced",
            "y=\"$(\n# note (\necho a\n)\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
        (
            "three frames deep leave the parity balanced",
            "y=\"$( echo `echo $(echo a)` )\"\njq -nc --arg r \"$project_dir\" '{}'\n# --arg x \"$big\"\n",
        ),
    ] {
        let found = jq_argv_violations(rel, script);
        assert!(found.is_empty(), "{label} was flagged: {found:?}");
    }

    // A single-quoted multi-line value is literal in bash; the scan may read
    // it either way but must not panic on the hash line inside it.
    let _ = jq_argv_violations(rel, "jq -nc --arg r '\n# $big\n' '{}'");

    // The ground truth the slipped rows rest on, taken from the bash that
    // runs the scripts: the pair is deleted and the two sides become one
    // word, two pairs in a row likewise, a pair between the flag and its
    // name leaves the flag intact, a carriage return never ends a word, and
    // a `#` after a deleted pair is a comment only when a blank (not a CR,
    // not a non-breaking space, not a bare continuation line) came before it;
    // a CR-led `#` line is a word even as the value, a glued hash line that
    // continues glues the next, and a comment's trailing backslash glues nothing.
    // A pair glued to `--args` leaves the flag intact, a device path split by
    // quotes is still the device path, and a `#`-led line inside a quoted
    // operand stays operand text after an ANSI-C escape, a heredoc body or a
    // nested command substitution with an odd quote; `$'` inside double
    // quotes is two characters, a subshell inside `$( )` does not end it,
    // a backslash-escaped byte in a bare path is deleted, and `$( )` inside
    // backticks inside `"..."` leaves the outer quote where bash leaves it.
    if tools_missing() {
        return;
    }
    let dir = env::temp_dir().join(format!(
        "coyote-gate-scripts-join-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("join.sh");
    // Each case is a script fragment and the words bash hands printf for it.
    let cases: [(&str, &str); 23] = [
        ("printf '<%s>' --arg r \"$a\"\\\n$big", "<--arg><r><ABBBB>"),
        (
            "printf '<%s>' --arg r \"$a\"\\\n  --arg s x",
            "<--arg><r><A><--arg><s><x>",
        ),
        (
            "printf '<%s>' --arg r \"$a\"\\\n\\\n$big",
            "<--arg><r><ABBBB>",
        ),
        ("printf '<%s>' --arg\\\n r \"$big\"", "<--arg><r><BBBB>"),
        ("printf '<%s>' --arg r \"$a\"\r$big", "<--arg><r><A\rBBBB>"),
        (
            "printf '<%s>' --arg r \"$a\"\r\\\n#$big",
            "<--arg><r><A\r#BBBB>",
        ),
        (
            "printf '<%s>' --arg r \"$a\"\u{a0}\\\n#$big",
            "<--arg><r><A\u{a0}#BBBB>",
        ),
        (
            "printf '<%s>' --arg r \"$a\"\\\n\\\n#$big",
            "<--arg><r><A#BBBB>",
        ),
        (
            "printf '<%s>' --arg r \"$a\" \\\n\\\n#$big",
            "<--arg><r><A>",
        ),
        ("printf '<%s>' --arg r \\\n\r#$big", "<--arg><r><\r#BBBB>"),
        (
            "printf '<%s>' --arg r \"$a\"\\\n#\\\n#$big",
            "<--arg><r><A##BBBB>",
        ),
        (
            "printf '<%s>' --arg r \"$a\" \\\n# x \\\n#--arg q \"$big\"",
            "<--arg><r><A>",
        ),
        ("printf '<%s>' --arg -r \"$big\"", "<--arg><-r><BBBB>"),
        ("printf '<%s>' --args\\\n \"$big\"", "<--args><BBBB>"),
        (
            "printf '<%s>' /d\"ev\"/stdin '/d'ev/fd/0",
            "</dev/stdin></dev/fd/0>",
        ),
        (
            "x=$'a\\'b'\nprintf '<%s>' --arg r '\n#'\"$big\"'\n'",
            "<--arg><r><\n#BBBB\n>",
        ),
        (
            "cat <<EOF >/dev/null\nit's\nEOF\nprintf '<%s>' --arg r '\n#'\"$big\"'\n'",
            "<--arg><r><\n#BBBB\n>",
        ),
        (
            "y=\"$(echo \"a'b\")\"\nprintf '<%s>' --arg r \"\n#$big\n\"",
            "<--arg><r><\n#BBBB\n>",
        ),
        (
            "printf '<%s>' --arg r \"$'\"'x'\"\n#$big\n\"",
            "<--arg><r><$'x\n#BBBB\n>",
        ),
        (
            "y=\"$( (echo a) && echo \"it's\" )\"\nprintf '<%s>' --arg r '\n#'\"$big\"'\n'",
            "<--arg><r><\n#BBBB\n>",
        ),
        (
            "printf '<%s>' /de\\v/stdin /dev\\/stdin",
            "</dev/stdin></dev/stdin>",
        ),
        (
            "y=\"`echo $(echo a) b`\"\nprintf '<%s>' --arg r \"\n#$big\n\"",
            "<--arg><r><\n#BBBB\n>",
        ),
        (
            "y=\"$(echo `date` x)\"\nprintf '<%s>' --arg r \"\n#$big\n\"",
            "<--arg><r><\n#BBBB\n>",
        ),
    ];
    // Git Bash deletes CR bytes while reading a script, so a CR inside a word
    // never reaches it there; those cases are unix ground truth only.
    let cases = cases
        .iter()
        .filter(|(fragment, _)| !(cfg!(windows) && fragment.contains('\r')));
    let mut source = String::from("a=A\nbig=BBBB\n");
    let mut expected = String::new();
    for (fragment, words) in cases {
        source.push_str(fragment);
        source.push('\n');
        expected.push_str(words);
    }
    fs::write(&script, source).unwrap();
    let (code, stdout, _) = run(bash().arg(&script).output().expect("spawn bash"));
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(code, 0);
    assert_eq!(
        stdout, expected,
        "bash did not join the continued word the way the pin assumes"
    );
}

/// Runs `snippet` in a bash that has sourced utils.sh, with git kept off
/// the caller's repository.
fn run_utils_snippet(snippet: &str, envs: &[(&str, &str)]) -> (i32, String, String) {
    let script = format!(
        "source '{}'; {snippet}",
        asset(".shared/utils.sh").display()
    );
    let mut cmd = bash();
    hermetic_git_env(&mut cmd).arg("-c").arg(script);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    run(cmd.output().expect("spawn bash"))
}

/// Runner targets are read under a shell that forces color. A `task` that
/// always colors its listing still yields its targets, which only the
/// escape-code strip allows. A `just` that lists nothing
/// while FORCE_COLOR or CLICOLOR_FORCE is set, and lists its targets only
/// under NO_COLOR=1, proves the listing runs without the one and with the
/// other. The make leg only checks the target regex: make targets are read
/// from the Makefile, with no runner.
#[cfg(unix)]
#[test]
fn detect_heuristic_reads_runner_targets_under_forced_color() {
    use std::os::unix::fs::PermissionsExt;
    if tools_missing() {
        return;
    }
    let dir = fixture_dir("forced-color");
    let bin = dir.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fakes = [
        (
            "task",
            r#"#!/bin/sh
[ "$1" = --list-all ] || exit 1
printf '\033[33m* \033[0m\033[32mbuild:\033[0m  compile\n\033[33m* \033[0m\033[32mtest:\033[0m  run\n'
"#,
        ),
        (
            "just",
            r#"#!/bin/sh
[ "$1" = --summary ] || exit 1
if [ -n "$FORCE_COLOR" ] || [ -n "$CLICOLOR_FORCE" ]; then
  exit 3
fi
if [ "$NO_COLOR" = 1 ]; then
  printf 'build test\n'
else
  printf '\033[1mcolored\033[0m\n'
fi
"#,
        ),
    ];
    for (name, body) in fakes {
        let fake = bin.join(name);
        fs::write(&fake, body).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // The system tools come first so macOS runs its own BSD sed even where a
    // GNU one leads PATH.
    let path = format!(
        "{}:/usr/bin:/bin:{}",
        bin.display(),
        env::var("PATH").unwrap_or_default()
    );
    let projects = [
        ("task", "Taskfile.yml", "version: '3'\n"),
        ("just", "justfile", "build:\n\techo build\n"),
        (
            "make",
            "Makefile",
            "build:\n\techo build\ntest:\n\techo test\n",
        ),
    ];
    for (runner, file, body) in projects {
        let project = dir.0.join(runner);
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(file), body).unwrap();
        let (code, stdout, stderr) = run_utils_snippet(
            &format!("_detect_heuristic '{}'", project.display()),
            &[
                ("PATH", path.as_str()),
                ("FORCE_COLOR", "1"),
                ("CLICOLOR_FORCE", "1"),
            ],
        );
        assert_eq!(code, 0, "{runner}: stdout: {stdout}\nstderr: {stderr}");
        let detected: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("{runner}: {e}: {stdout}"));
        assert_eq!(detected["build"], format!("{runner} build"), "{detected}");
        assert_eq!(detected["test"], format!("{runner} test"), "{detected}");
    }
}

/// detect_project keeps its cache under the user cache root, keyed by the
/// directory, and writes nothing into the project: a git work tree stays
/// clean even counting ignored files, and a plain directory gets an entry
/// too. A `.coyote-project.json` older runs left in a project is neither
/// read nor removed, and the cache entry is what a later call returns.
#[test]
fn detect_project_caches_under_the_cache_root_and_never_in_the_project() {
    if tools_missing() || which::which("git").is_err() || which::which("python3").is_err() {
        eprintln!("skipping: git or python3 not available");
        return;
    }
    let dir = fixture_dir("detect-cache");
    let repo = dir.0.join("repo");
    let plain = dir.0.join("plain");
    for project in [&repo, &plain] {
        fs::create_dir_all(project).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    }
    scratch_git(&repo, &["init", "-q"]);
    scratch_git(&repo, &["add", "-A"]);
    scratch_git(&repo, &["commit", "-qm", "base"]);
    let legacy = r#"{"type":"legacy","build":"","test":"","check":"","lint":"","fmt":""}"#;
    fs::write(plain.join(".coyote-project.json"), legacy).unwrap();

    for project in [&repo, &plain] {
        let (code, stdout, stderr) =
            run_utils_snippet(&format!("detect_project '{}'", project.display()), &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let detected: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(
            detected["type"],
            "rust",
            "{}: {detected}",
            project.display()
        );
        let cache = project_cache_file(project);
        // Both sides canonicalized: on Windows the script prints a plain
        // drive path and fs::canonicalize a verbatim `\\?\` one.
        assert!(
            fs::canonicalize(&cache)
                .unwrap()
                .starts_with(fs::canonicalize(test_cache_root()).unwrap()),
            "{}",
            cache.display()
        );
        let cached: Value = serde_json::from_str(&fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(cached["type"], "rust", "{}: {cached}", cache.display());
    }
    assert_eq!(
        scratch_git(&repo, &["status", "--porcelain", "--ignored", "-uall"]),
        ""
    );
    assert_eq!(
        fs::read_to_string(plain.join(".coyote-project.json")).unwrap(),
        legacy
    );
    let plain_repo_id = project_cache_file(&plain)
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(plain_repo_id.starts_with("nogit-"), "{plain_repo_id}");

    seed_project_cache(
        &repo,
        r#"{"type":"seeded","build":"","test":"","check":"","lint":"","fmt":""}"#,
    );
    let (_, stdout, stderr) =
        run_utils_snippet(&format!("detect_project '{}'", repo.display()), &[]);
    let detected: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("{e}: {stdout}\nstderr: {stderr}"));
    assert_eq!(detected["type"], "seeded", "{detected}");
}
