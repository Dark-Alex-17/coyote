//! The review lanes' diff tools fail with git's own error when git refuses a
//! revision, rather than handing that error to the reviewer as the change,
//! and each lane's prompt names the fault marker its consumer reads.

use std::fs;
use std::path::Path;

fn repo_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// A lane whose diff cannot be fetched reports the marker its consumer
/// counts as a faulted lane, so each prompt and each consumer must keep the
/// same literal.
#[test]
fn review_lane_prompts_carry_the_fault_marker_their_consumer_reads() {
    for (prompt, marker) in [
        (
            "assets/agents/code-reviewer/graph.yaml",
            "> ⚠️ PIPELINE-FAULT: ",
        ),
        (
            "assets/agents/domain-reviewer/config.yaml",
            "> ⚠️ PIPELINE-FAULT: ",
        ),
        (
            "assets/agents/security-reviewer/instructions.md",
            "PIPELINE-FAULT: ",
        ),
        ("assets/agents/probe/config.yaml", "PIPELINE-FAULT: "),
    ] {
        assert!(
            repo_file(prompt).contains(&format!("`{marker}`")),
            "{prompt} must name the fault marker `{marker}` verbatim"
        );
    }
    for (consumer, literal) in [
        (
            "assets/agents/code-reviewer/scripts/verdict.py",
            r#"r.lstrip().startswith("> ⚠️ PIPELINE-FAULT:")"#,
        ),
        (
            "assets/agents/code-reviewer/scripts/domain_fault.py",
            r#"FAULT_MARKER = "> ⚠️ PIPELINE-FAULT: ""#,
        ),
        (
            "assets/agents/review-gauntlet/scripts/verdict_gate.py",
            r#"startswith("PIPELINE-FAULT:")"#,
        ),
    ] {
        assert!(
            repo_file(consumer).contains(literal),
            "{consumer} must still read the lane fault marker as `{literal}`"
        );
    }
}

/// Runs the code-reviewer, security-reviewer, probe and domain-reviewer git
/// tools against scratch repositories.
#[cfg(unix)]
mod git_tools {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type ArgcVars = &'static [(&'static str, &'static str)];

    /// Each lane's tool, with the argc variables it always runs with.
    /// domain-reviewer's `--files` row exercises the arm real leaders hit.
    const LANE_TOOLS: [(&str, &str, ArgcVars); 8] = [
        ("code-reviewer", "get_diff", &[]),
        ("code-reviewer", "get_changed_files", &[]),
        ("security-reviewer", "get_diff", &[]),
        ("security-reviewer", "get_changed_files", &[]),
        ("probe", "get_diff", &[]),
        ("probe", "get_changed_files", &[]),
        ("domain-reviewer", "get_diff", &[]),
        (
            "domain-reviewer",
            "get_diff",
            &[("argc_files", "feature.txt")],
        ),
    ];

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The shells to run each tool under: `bash` from PATH, and /bin/bash when
    /// present, which is bash 3.2 on macOS, where an empty array under
    /// `set -u` aborts.
    fn shells() -> Vec<&'static str> {
        ["bash", "/bin/bash"]
            .into_iter()
            .filter(|bash| !bash.starts_with('/') || Path::new(bash).exists())
            .collect()
    }

    /// `cmd` with the caller's repository variables removed and the host's
    /// global and system git config shut out, so neither the scratch-repo git
    /// calls nor the tools' own reach the repository running the tests.
    fn isolated_git_env(cmd: &mut Command) -> &mut Command {
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = isolated_git_env(&mut Command::new("git"))
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {args:?} failed in {}: {output:?}",
            dir.display()
        );
    }

    /// Runs one lane's tool under `bash` with the argc variables in `envs`,
    /// returning (exit code, stdout, stderr). code-reviewer ships its argc
    /// dispatcher in tools.sh, so it is run as a script; the other lanes are
    /// sourced.
    fn run_tool(
        bash: &str,
        scratch: &Path,
        project: &Path,
        lane: &str,
        function: &str,
        envs: &[(&str, &str)],
    ) -> (i32, String, String) {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let agent = assets.join("agents").join(lane);
        let tools = agent.join("tools.sh");
        let script = if fs::read_to_string(&tools)
            .expect("read tools.sh")
            .contains("# ARGC-BUILD {")
        {
            format!("'{bash}' '{}' {function}", tools.display())
        } else {
            format!("source '{}'; {function}", tools.display())
        };
        let prompt_utils = scratch.join("prompt-utils.sh");
        fs::write(
            &prompt_utils,
            "info() { echo \"$*\"; }\nwarn() { echo \"$*\"; }\n",
        )
        .unwrap();
        let output = isolated_git_env(&mut Command::new(bash))
            .arg("-c")
            .arg(script)
            .current_dir(project)
            .env("LLM_ROOT_DIR", &assets)
            .env("LLM_AGENT_ROOT_DIR", &agent)
            .env("LLM_PROMPT_UTILS_FILE", &prompt_utils)
            .env("LLM_OUTPUT", "/dev/stdout")
            .env("LLM_AGENT_VAR_PROJECT_DIR", project)
            .env_remove("argc_base")
            .env_remove("argc_files")
            .envs(envs.iter().copied())
            .output()
            .expect("spawn bash");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// A scratch repository with one commit per file in `files`, or None when
    /// bash or git is missing.
    fn scratch_repo(files: &[&str]) -> Option<(ScratchDir, PathBuf)> {
        for binary in ["bash", "git"] {
            if which::which(binary).is_err() {
                eprintln!("skipping: {binary} not available");
                return None;
            }
        }
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let scratch =
            ScratchDir(std::env::temp_dir().join(format!("coyote-review-lane-git-{unique}")));
        let _ = fs::remove_dir_all(&scratch.0);
        let repo = scratch.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for file in files {
            fs::write(repo.join(file), format!("{file} body\n")).unwrap();
            git(&repo, &["add", file]);
            git(&repo, &["commit", "-q", "-m", &format!("add {file}")]);
        }
        Some((scratch, repo))
    }

    fn assert_fails_with_git_error(
        row: &str,
        (code, out, err): (i32, String, String),
        revision: &str,
    ) {
        assert_eq!(
            code, 1,
            "{row} must fail when git refuses {revision}: out={out} err={err}"
        );
        assert!(
            out.contains("error: git diff failed: ") && out.contains(revision),
            "{row} must report git's failure on {revision}: out={out} err={err}"
        );
        assert!(
            !out.contains("Diff contains") && !out.contains("Changed files"),
            "{row} must not present git's error as the change: {out}"
        );
    }

    fn assert_shows_the_last_commit(row: &str, (code, out, err): (i32, String, String)) {
        assert_eq!(code, 0, "{row} failed: out={out} err={err}");
        assert!(
            out.contains("feature.txt") && !out.contains("base.txt"),
            "{row} must show the last commit's change: out={out} err={err}"
        );
    }

    #[test]
    fn review_lane_git_tools_fail_on_a_bad_revision() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        for bash in shells() {
            for (lane, function, envs) in LANE_TOOLS {
                let envs = [envs, &[("argc_base", "no-such-ref")]].concat();
                let result = run_tool(bash, &scratch.0, &repo, lane, function, &envs);
                let row = format!("{bash}: {lane} {function} {envs:?}");
                assert_fails_with_git_error(&row, result, "no-such-ref");
            }
        }
    }

    /// With no --base, a clean tree and a single commit, the HEAD~1 fallback
    /// cannot resolve, and that failure ends the tool instead of being read
    /// as the diff.
    #[test]
    fn review_lane_git_tools_fail_when_the_head_fallback_cannot_resolve() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt"]) else {
            return;
        };
        for bash in shells() {
            for (lane, function, envs) in LANE_TOOLS {
                let result = run_tool(bash, &scratch.0, &repo, lane, function, envs);
                let row = format!("{bash}: {lane} {function} {envs:?}");
                assert_fails_with_git_error(&row, result, "HEAD~1");
            }
        }
    }

    /// An empty but successful step still falls through to the next one, so
    /// a clean tree with history diffs against HEAD~1.
    #[test]
    fn review_lane_git_tools_fall_back_to_the_previous_commit_on_a_clean_tree() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        for bash in shells() {
            for (lane, function, envs) in LANE_TOOLS {
                let result = run_tool(bash, &scratch.0, &repo, lane, function, envs);
                assert_shows_the_last_commit(
                    &format!("{bash}: {lane} {function} {envs:?}"),
                    result,
                );
            }
        }
    }

    /// A git that succeeds but writes a warning to stderr leaves each empty
    /// step empty, so the fallback chain still reaches HEAD~1.
    #[test]
    fn review_lane_git_tools_keep_git_stderr_out_of_a_successful_step() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        let real_git = which::which("git").expect("git on PATH");
        let shim_dir = scratch.0.join("shim");
        fs::create_dir_all(&shim_dir).unwrap();
        let shim = shim_dir.join("git");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho 'warning: from the git shim' >&2\nexec '{}' \"$@\"\n",
                real_git.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            shim_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        for bash in shells() {
            for (lane, function, envs) in LANE_TOOLS {
                let envs = [envs, &[("PATH", path.as_str())]].concat();
                let result = run_tool(bash, &scratch.0, &repo, lane, function, &envs);
                let row = format!("{bash}: {lane} {function}");
                assert!(
                    !result.1.contains("warning: from the git shim"),
                    "{row} must keep git's stderr out of the change: {}",
                    result.1
                );
                assert_shows_the_last_commit(&row, result);
            }
        }
    }

    /// An option-shaped --base is refused with resolve_diff_base's error on
    /// the tool's output, and git never sees it as a flag.
    #[test]
    fn review_lane_git_tools_report_the_refusal_of_an_option_shaped_base() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        let target = scratch.0.join("written-by-git");
        let option_base = format!("--output={}", target.display());
        for bash in shells() {
            for (lane, function, envs) in LANE_TOOLS {
                let envs = [envs, &[("argc_base", option_base.as_str())]].concat();
                let (code, out, err) = run_tool(bash, &scratch.0, &repo, lane, function, &envs);
                let row = format!("{bash}: {lane} {function}");
                assert_ne!(
                    code, 0,
                    "{row} must refuse {option_base:?}: out={out} err={err}"
                );
                assert!(
                    out.contains(&format!("error: --base '{option_base}' starts with '-'")),
                    "{row} must report the refusal on its output: out={out} err={err}"
                );
                assert!(
                    !target.exists(),
                    "{row} let git write {} through an option-shaped base",
                    target.display()
                );
            }
        }
    }
}
