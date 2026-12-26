use super::state::{StateManager, StateRepresentation};
use super::types::ScriptNode;
use super::wall_clock;
use super::{GRAPH_STATE_ENV, GRAPH_STATE_FILE_ENV};
use crate::config::{UiKind, paths};
use crate::function::{Language, withhold_auto_approval};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;
use tokio::time::timeout;

#[cfg(windows)]
const PATH_SEP: &str = ";";
#[cfg(not(windows))]
const PATH_SEP: &str = ":";

#[derive(Clone)]
pub struct ScriptExecutor {
    base_dir: PathBuf,
    extra_envs: HashMap<String, String>,
}

impl ScriptExecutor {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        let base_dir = base_dir.into();
        let extra_envs = build_default_envs(&base_dir);
        Self {
            base_dir,
            extra_envs,
        }
    }

    pub fn with_envs(mut self, envs: HashMap<String, String>) -> Self {
        self.extra_envs.extend(envs);
        self
    }

    pub async fn execute(
        &self,
        node: &ScriptNode,
        state_manager: &mut StateManager,
    ) -> Result<Option<String>> {
        let script_path = self.base_dir.join(&node.script);
        if !script_path.exists() {
            bail!("Script file not found: '{}'", script_path.display());
        }

        let language = detect_language(&script_path)?;
        let state_repr = state_manager.serialize_state()?;

        let mut cmd = build_command(language, &script_path)?;
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        // Script stdout is parsed as JSON, so colour forced by the parent
        // environment would corrupt it; NO_COLOR comes from the default envs.
        cmd.env_remove("CLICOLOR_FORCE");
        cmd.env_remove("FORCE_COLOR");
        cmd.envs(&self.extra_envs);
        // Read at run time like the tool and job builders do: the surface
        // is a process-wide fact, and an explicit entry in the extra envs
        // still wins.
        if !self.extra_envs.contains_key(UiKind::ENV) {
            cmd.env(UiKind::ENV, UiKind::current().as_str());
        }
        cmd.env("AUTO_CONFIRM", "true");
        withhold_auto_approval(cmd.as_std_mut());
        // A graph run nested inside another graph's script node inherits that
        // node's GRAPH_STATE*; scripts prefer the file form, so the parent's
        // state would shadow the one handed over here.
        cmd.env_remove(GRAPH_STATE_ENV);
        cmd.env_remove(GRAPH_STATE_FILE_ENV);
        match &state_repr {
            StateRepresentation::Inline(json) => {
                cmd.env(GRAPH_STATE_ENV, json);
            }
            StateRepresentation::File(path) => {
                cmd.env(GRAPH_STATE_FILE_ENV, path);
            }
        }

        let bound = wall_clock(node.timeout);
        let bound_label = match bound {
            Some(_) => format!("timeout {}s", node.timeout),
            None => "no timeout".to_string(),
        };
        info!("Running script '{}' ({bound_label})", script_path.display());
        let started = Instant::now();
        let fut = cmd.output();
        let outcome = match bound {
            Some(d) => timeout(d, fut).await,
            None => Ok(fut.await),
        };
        let output = match outcome {
            Ok(Ok(output)) => {
                info!(
                    "Script '{}' finished in {:.1?} ({})",
                    script_path.display(),
                    started.elapsed(),
                    output.status
                );
                output
            }
            Ok(Err(err)) => {
                info!(
                    "Script '{}' finished in {:.1?} (spawn failed)",
                    script_path.display(),
                    started.elapsed()
                );
                return Err(err).with_context(|| {
                    format!(
                        "Failed to spawn script process for '{}'",
                        script_path.display()
                    )
                });
            }
            Err(_) => {
                info!(
                    "Script '{}' finished in {:.1?} (timed out)",
                    script_path.display(),
                    started.elapsed()
                );
                bail!(
                    "Script '{}' timed out after {}s",
                    script_path.display(),
                    node.timeout
                );
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "Script '{}' failed with exit code {:?}:\n{}",
                script_path.display(),
                output.status.code(),
                stderr.trim()
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let json_output = stdout.trim();
        if json_output.is_empty() {
            bail!(
                "Script '{}' produced no output (scripts must emit a single JSON object on stdout)",
                script_path.display()
            );
        }

        let next = state_manager
            .merge_script_output(json_output)
            .with_context(|| {
                format!(
                    "Failed to merge output from script '{}'",
                    script_path.display()
                )
            })?;

        apply_state_updates(node, state_manager);

        Ok(next)
    }
}

fn apply_state_updates(node: &ScriptNode, state_manager: &mut StateManager) {
    let Some(updates) = &node.state_updates else {
        return;
    };

    for (key, template) in updates {
        let value = state_manager.interpolate_lenient(template);
        state_manager
            .state_mut()
            .set(key.clone(), Value::String(value));
    }
}

fn build_default_envs(agent_data_dir: &Path) -> HashMap<String, String> {
    let mut envs = HashMap::new();
    envs.insert(
        "LLM_ROOT_DIR".to_string(),
        paths::config_dir().to_string_lossy().into_owned(),
    );
    envs.insert(
        "LLM_PROMPT_UTILS_FILE".to_string(),
        paths::bash_prompt_utils_file()
            .to_string_lossy()
            .into_owned(),
    );
    envs.insert(
        "LLM_PROMPT_UTILS_PY".to_string(),
        paths::global_utils_dir()
            .join("prompt-utils.py")
            .to_string_lossy()
            .into_owned(),
    );
    envs.insert(
        "LLM_PROMPT_UTILS_TS".to_string(),
        paths::global_utils_dir()
            .join("prompt-utils.ts")
            .to_string_lossy()
            .into_owned(),
    );
    envs.insert(
        "LLM_AGENT_DATA_DIR".to_string(),
        agent_data_dir.to_string_lossy().into_owned(),
    );
    envs.insert("NO_COLOR".to_string(), "1".to_string());

    if let Ok(current_path) = env::var("PATH") {
        let bin_dir = paths::functions_bin_dir();
        envs.insert(
            "PATH".to_string(),
            format!("{}{}{}", bin_dir.display(), PATH_SEP, current_path),
        );
    }

    envs
}

fn detect_language(script_path: &Path) -> Result<Language> {
    let ext = script_path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| anyhow!("Script has no file extension: '{}'", script_path.display()))?
        .to_string();

    match Language::from(&ext) {
        Language::Unsupported => bail!(
            "Unsupported script extension '.{}' for '{}'",
            ext,
            script_path.display()
        ),
        lang => Ok(lang),
    }
}

fn build_command(language: Language, script_path: &Path) -> Result<Command> {
    let (program, prefix_args) = language.direct_invoker().ok_or_else(|| {
        anyhow!(
            "No direct invoker available for script '{}'",
            script_path.display()
        )
    })?;
    let mut cmd = Command::new(program);

    for arg in prefix_args {
        cmd.arg(arg);
    }

    cmd.arg(script_path);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::super::MAX_STATE_SIZE_BYTES;
    use super::*;
    use crate::utils::temp_file;
    use indoc::formatdoc;
    use serde_json::json;
    use serial_test::serial;
    use std::collections::HashMap;
    use std::env::temp_dir;
    use std::fs;

    fn cmd_available(name: &str) -> bool {
        which::which(name).is_ok()
    }

    fn write_script(contents: &str, ext: &str) -> (PathBuf, PathBuf) {
        let dir = temp_file("-graph-script-test-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("script.{ext}"));
        fs::write(&path, contents).unwrap();
        (dir, path)
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn node_for(script_filename: &str, timeout: u64) -> ScriptNode {
        ScriptNode {
            script: script_filename.into(),
            state_updates: None,
            fallback: None,
            timeout,
        }
    }

    #[test]
    #[serial]
    fn default_envs_point_every_prompt_helper_at_the_functions_utils_dir() {
        let functions_dir = temp_file("-graph-functions-dir-", "");
        let _functions = crate::testing::EnvVarGuard::set(
            crate::utils::get_env_name("functions_dir"),
            &functions_dir,
        );

        let envs = build_default_envs(Path::new("/agent-data"));

        let utils = functions_dir.join("utils");
        for (key, file) in [
            ("LLM_PROMPT_UTILS_FILE", "prompt-utils.sh"),
            ("LLM_PROMPT_UTILS_PY", "prompt-utils.py"),
            ("LLM_PROMPT_UTILS_TS", "prompt-utils.ts"),
        ] {
            assert_eq!(
                envs.get(key).map(String::as_str),
                Some(utils.join(file).to_str().unwrap()),
                "{key}"
            );
        }
    }

    /// A script node is told which surface runs it like a tool or a job
    /// is: `COYOTE_UI` says `tui` while the full-screen UI owns the
    /// terminal, and an explicit extra env still wins over the live value.
    #[tokio::test]
    #[serial_test::serial]
    async fn script_env_says_tui_while_the_full_screen_ui_owns_the_terminal() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let _acp_off = crate::testing::AtomicFlagGuard::set(&crate::utils::ACP_SERVER, false);
        let _headless_off = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, false);
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (dir, path) = write_script(
            r#"#!/bin/bash
printf '{"ui": "%s"}' "$COYOTE_UI"
"#,
            "sh",
        );
        let node = node_for(path.file_name().unwrap().to_str().unwrap(), 30);

        let mut state = StateManager::new(HashMap::new());
        let _ = ScriptExecutor::new(&dir)
            .execute(&node, &mut state)
            .await
            .unwrap();
        assert_eq!(state.state().get("ui"), Some(&json!("tui")));

        let mut state = StateManager::new(HashMap::new());
        let mut pinned = HashMap::new();
        pinned.insert(UiKind::ENV.to_string(), "repl".to_string());
        let _ = ScriptExecutor::new(&dir)
            .with_envs(pinned)
            .execute(&node, &mut state)
            .await
            .unwrap();
        assert_eq!(state.state().get("ui"), Some(&json!("repl")));
        cleanup(&dir);
    }

    /// A script node always gets `AUTO_CONFIRM` and here also an agent's `auto_confirm`
    /// variable; a worker run hands it neither.
    #[tokio::test]
    #[serial_test::serial]
    async fn script_env_withholds_auto_approval_only_in_a_worker_run() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let (dir, path) = write_script(
            r#"#!/bin/bash
printf '{"auto": "%s", "var": "%s"}' "${AUTO_CONFIRM-unset}" "${LLM_AGENT_VAR_AUTO_CONFIRM-unset}"
"#,
            "sh",
        );
        let node = node_for(path.file_name().unwrap().to_str().unwrap(), 30);
        let agent_envs =
            HashMap::from([("LLM_AGENT_VAR_AUTO_CONFIRM".to_string(), "true".to_string())]);

        for (worker_run, expected) in [(true, "unset"), (false, "true")] {
            let _worker = crate::function::user_interaction::WorkerRunGuard::set(worker_run);
            let mut state = StateManager::new(HashMap::new());
            let _ = ScriptExecutor::new(&dir)
                .with_envs(agent_envs.clone())
                .execute(&node, &mut state)
                .await
                .unwrap();
            for key in ["auto", "var"] {
                assert_eq!(
                    state.state().get(key),
                    Some(&json!(expected)),
                    "worker_run={worker_run} {key}"
                );
            }
        }
        cleanup(&dir);
    }

    /// The three child-process env builders (tools, jobs, script nodes)
    /// all export the surface under the one key.
    #[test]
    fn every_child_env_builder_exports_the_ui_kind() {
        for (file, source) in [
            ("src/function/mod.rs", include_str!("../function/mod.rs")),
            ("src/function/jobs.rs", include_str!("../function/jobs.rs")),
            ("src/graph/script.rs", include_str!("script.rs")),
        ] {
            let production = source.split("\n#[cfg(test)]\nmod tests").next().unwrap();
            assert!(
                production.contains("UiKind::ENV"),
                "{file} does not export the UI kind"
            );
        }
    }

    #[tokio::test]
    async fn bash_script_merges_json_output_into_state() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let (dir, path) = write_script(
            r#"#!/bin/bash
echo '{"quality": 0.85, "issues": 3, "_next": "approve"}'
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let next = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap();

        assert_eq!(next.as_deref(), Some("approve"));
        assert_eq!(state.state().get("quality"), Some(&json!(0.85)));
        assert_eq!(state.state().get("issues"), Some(&json!(3)));
        assert!(state.state().get("_next").is_none());
        cleanup(&dir);
    }

    #[tokio::test]
    async fn zero_timeout_is_unbounded() {
        if !cmd_available("bash") {
            return;
        }
        crate::testing::install_log_collector();
        let (dir, path) = write_script(
            r#"#!/bin/bash
sleep 1.5
echo '{"ok":true}'
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 0),
                &mut state,
            )
            .await
            .unwrap_or_else(|e| panic!("zero timeout should not bound the script: {e:#}"));

        assert_eq!(state.state().get("ok"), Some(&json!(true)));
        let shown = path.display().to_string();
        assert!(
            crate::testing::info_snapshot()
                .iter()
                .any(|m| m.contains(&shown) && m.contains("(no timeout)"))
        );
        cleanup(&dir);
    }

    #[tokio::test]
    async fn bash_script_can_read_state_from_env() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        // Pure-bash JSON extraction: spawning python3 here blew tight
        // timeouts on Windows CI (first-start AV scans of the interpreter).
        let (dir, path) = write_script(
            r#"#!/bin/bash
t=${GRAPH_STATE#*'"name":"'}
NAME=${t%%'"'*}
printf '{"greeting": "hello %s"}' "$NAME"
"#,
            "sh",
        );
        let mut initial = HashMap::new();
        initial.insert("name".into(), json!("alice"));
        let mut state = StateManager::new(initial);
        let executor = ScriptExecutor::new(&dir);

        let _ = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 30),
                &mut state,
            )
            .await
            .unwrap();

        assert_eq!(state.state().get("greeting"), Some(&json!("hello alice")));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn script_without_next_returns_none() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script(
            r#"#!/bin/bash
echo '{"ok": true}'
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let next = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap();

        assert!(next.is_none());
        assert_eq!(state.state().get("ok"), Some(&json!(true)));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn state_updates_apply_after_json_merge() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script(
            r#"#!/bin/bash
echo '{"raw": "hello"}'
"#,
            "sh",
        );
        let mut node = node_for(path.file_name().unwrap().to_str().unwrap(), 5);
        let mut updates = HashMap::new();
        updates.insert("decorated".into(), "[{{raw}}]".into());
        node.state_updates = Some(updates);

        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);
        executor.execute(&node, &mut state).await.unwrap();

        assert_eq!(state.state().get("raw"), Some(&json!("hello")));
        assert_eq!(state.state().get("decorated"), Some(&json!("[hello]")));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn missing_script_file_errors_before_spawning() {
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(temp_dir());

        let err = executor
            .execute(&node_for("__does_not_exist__.sh", 5), &mut state)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("Script file not found"), "got: {err}");
    }

    #[tokio::test]
    async fn empty_stdout_errors() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script("#!/bin/bash\n", "sh");
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let err = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("produced no output"), "got: {err}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn non_json_output_errors() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script(
            &formatdoc! {r#"
                #!/bin/bash
                echo "not json at all"
            "#},
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let err = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("merge output"), "got: {err}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn non_zero_exit_errors_and_includes_stderr() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script(
            &formatdoc! {r#"
                #!/bin/bash
                echo "bad happened" >&2
                exit 7
            "#},
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let err = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("exit code"), "got: {err}");
        assert!(err.contains("bad happened"), "got: {err}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn execution_timeout_is_enforced() {
        if !cmd_available("bash") {
            return;
        }
        let (dir, path) = write_script(
            r#"#!/bin/bash
sleep 5
echo '{"ok":true}'
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let err = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 1),
                &mut state,
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("timed out"), "got: {err}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn execute_logs_start_and_finish_without_script_output() {
        if !cmd_available("bash") {
            return;
        }
        crate::testing::install_log_collector();
        let (dir, path) = write_script(
            r#"#!/bin/bash
echo '{"script_log_probe_x7x": true}'
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap();

        let shown = path.display().to_string();
        let records: Vec<String> = crate::testing::info_snapshot()
            .into_iter()
            .filter(|m| m.contains(&shown))
            .collect();
        assert!(
            records
                .iter()
                .any(|m| m.contains("Running script") && m.contains("(timeout 5s)")),
            "{records:?}"
        );
        assert!(
            records
                .iter()
                .any(|m| m.contains("finished in") && m.ends_with(": 0)")),
            "{records:?}"
        );
        assert!(
            records.iter().all(|m| !m.contains("script_log_probe_x7x")),
            "{records:?}"
        );
        cleanup(&dir);
    }

    #[tokio::test]
    async fn large_state_is_delivered_via_file_env_var() {
        if !cmd_available("bash") {
            return;
        }
        let big = "x".repeat(MAX_STATE_SIZE_BYTES + 1024);
        let mut initial = HashMap::new();
        initial.insert("blob".into(), json!(big));

        let (dir, path) = write_script(
            r#"#!/bin/bash
if [ -n "$GRAPH_STATE_FILE" ]; then
    CONTENT=$(cat "$GRAPH_STATE_FILE")
    t=${CONTENT#*'"blob":"'}
    BLOB=${t%%'"'*}
    LEN=${#BLOB}
    printf '{"blob_len": %s, "via_file": true}' "$LEN"
elif [ -n "$GRAPH_STATE" ]; then
    echo '{"via_file": false}'
fi
"#,
            "sh",
        );

        let mut state = StateManager::new(initial);
        let executor = ScriptExecutor::new(&dir);
        executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 30),
                &mut state,
            )
            .await
            .unwrap();

        assert_eq!(state.state().get("via_file"), Some(&json!(true)));
        let len = state.state().get("blob_len").unwrap().as_i64().unwrap();
        assert_eq!(len as usize, big.len());
        cleanup(&dir);
    }

    /// The inline/spill decision is about the whole `GRAPH_STATE=<json>\0`
    /// environment entry, not the JSON alone: Windows caps one environment
    /// string at 32,767 chars and MAX_STATE_SIZE_BYTES is exactly 32 KiB.
    /// Observed through a real script: the largest state whose entry still
    /// fits rides `GRAPH_STATE` byte-for-byte, and one more byte lands in
    /// `GRAPH_STATE_FILE` with `GRAPH_STATE` unset.
    #[tokio::test]
    async fn state_filling_the_env_entry_rides_inline_and_one_more_byte_spills() {
        if !cmd_available("bash") {
            return;
        }
        let overhead = GRAPH_STATE_ENV.len() + "=".len() + 1;
        let wrapper = r#"{"blob":""}"#.len();
        let largest_inline = MAX_STATE_SIZE_BYTES - overhead - wrapper;

        let (dir, path) = write_script(
            r#"#!/bin/bash
if [ -n "${GRAPH_STATE_FILE:-}" ]; then
  printf '{"via_file": true, "inline_set": %s, "bytes": %s}' \
    "$([ -n "${GRAPH_STATE:-}" ] && echo true || echo false)" "$(wc -c < "$GRAPH_STATE_FILE" | tr -d ' ')"
else
  printf '{"via_file": false, "inline_set": true, "bytes": %s}' "${#GRAPH_STATE}"
fi
"#,
            "sh",
        );
        let node = node_for(path.file_name().unwrap().to_str().unwrap(), 30);
        let executor = ScriptExecutor::new(&dir);

        for (extra, expect_file) in [(0usize, false), (1usize, true)] {
            let blob = "x".repeat(largest_inline + extra);
            let mut initial = HashMap::new();
            initial.insert("blob".into(), json!(blob));
            let mut state = StateManager::new(initial);
            let json_len = state.size_bytes();
            assert_eq!(json_len + overhead, MAX_STATE_SIZE_BYTES + extra);

            executor.execute(&node, &mut state).await.unwrap();

            assert_eq!(
                state.state().get("via_file"),
                Some(&json!(expect_file)),
                "json of {json_len} bytes (+{overhead} env overhead) must {} spill",
                if expect_file { "" } else { "not" }
            );
            assert_eq!(
                state.state().get("inline_set"),
                Some(&json!(!expect_file)),
                "exactly one of GRAPH_STATE / GRAPH_STATE_FILE is set"
            );
            assert_eq!(
                state.state().get("bytes").and_then(Value::as_u64),
                Some(json_len as u64),
                "the script must see the whole serialized state either way"
            );
        }
        cleanup(&dir);
    }

    /// A graph run from inside another graph's script node (the coder's
    /// `verify_tests.sh` running `cargo test`, say) inherits the parent's
    /// `GRAPH_STATE_FILE`; scripts prefer the file form, so without the
    /// scrub the parent's state would shadow the one serialized here.
    #[tokio::test]
    #[serial]
    async fn inherited_parent_state_file_does_not_shadow_inline_state() {
        if !cmd_available("bash") {
            return;
        }
        let parent_state = temp_file("-graph-parent-state-", ".json");
        fs::write(&parent_state, r#"{"from_parent": true}"#).unwrap();
        let _inherited = crate::testing::EnvVarGuard::set(GRAPH_STATE_FILE_ENV, &parent_state);

        let (dir, path) = write_script(
            r#"#!/bin/bash
printf '{"file_env": "%s", "inline_set": %s}' "${GRAPH_STATE_FILE:-UNSET}" "$([ -n "${GRAPH_STATE:-}" ] && echo true || echo false)"
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap();

        assert_eq!(state.state().get("file_env"), Some(&json!("UNSET")));
        assert_eq!(state.state().get("inline_set"), Some(&json!(true)));
        let _ = fs::remove_file(&parent_state);
        cleanup(&dir);
    }

    #[tokio::test]
    #[serial]
    async fn colour_aware_command_writes_plain_output_even_when_parent_forces_colour() {
        if !cmd_available("bash") {
            return;
        }
        let _clicolor = crate::testing::EnvVarGuard::set("CLICOLOR_FORCE", "1");
        let _force = crate::testing::EnvVarGuard::set("FORCE_COLOR", "1");
        let _no_color = crate::testing::EnvVarGuard::unset("NO_COLOR");

        // Follows the CLICOLOR_FORCE / FORCE_COLOR / NO_COLOR conventions that
        // gh and Node CLIs honour when stdout is a pipe.
        let (dir, path) = write_script(
            r#"#!/bin/bash
label() {
  if [ -n "${NO_COLOR:-}" ]; then
    printf '%s' "$1"
  elif [ "${CLICOLOR_FORCE:-0}" != "0" ] || [ -n "${FORCE_COLOR:-}" ]; then
    printf '\033[1;32m%s\033[0m' "$1"
  else
    printf '%s' "$1"
  fi
}
printf '{"label": "%s", "clicolor_force": "%s", "force_color": "%s", "no_color": "%s"}' \
  "$(label plain)" "${CLICOLOR_FORCE:-UNSET}" "${FORCE_COLOR:-UNSET}" "${NO_COLOR:-UNSET}"
"#,
            "sh",
        );
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap_or_else(|e| panic!("coloured output broke the JSON merge: {e:#}"));

        assert_eq!(state.state().get("label"), Some(&json!("plain")));
        assert_eq!(state.state().get("clicolor_force"), Some(&json!("UNSET")));
        assert_eq!(state.state().get("force_color"), Some(&json!("UNSET")));
        assert_eq!(state.state().get("no_color"), Some(&json!("1")));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn python_script_can_emit_routing_and_state() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let (dir, path) = write_script(
            r#"import os, json
state = json.loads(os.environ["GRAPH_STATE"])
print(json.dumps({
    "_next": "next_node",
    "doubled": state.get("n", 0) * 2,
}))
"#,
            "py",
        );
        let mut initial = HashMap::new();
        initial.insert("n".into(), json!(21));
        let mut state = StateManager::new(initial);

        let executor = ScriptExecutor::new(&dir);
        let next = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 60),
                &mut state,
            )
            .await
            .unwrap();

        assert_eq!(next.as_deref(), Some("next_node"));
        assert_eq!(state.state().get("doubled"), Some(&json!(42)));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn unknown_extension_is_rejected() {
        let (dir, path) = write_script("echo hi", "xyz");
        let mut state = StateManager::new(HashMap::new());
        let executor = ScriptExecutor::new(&dir);

        let err = executor
            .execute(
                &node_for(path.file_name().unwrap().to_str().unwrap(), 5),
                &mut state,
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("Unsupported script extension '.xyz'"),
            "got: {err}"
        );
        cleanup(&dir);
    }
}
