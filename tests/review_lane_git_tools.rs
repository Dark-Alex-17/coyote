//! The review lanes' diff tools fail with git's own error when git refuses a
//! revision, rather than handing that error to the reviewer as the change.

/// Runs the code-reviewer, security-reviewer, probe and domain-reviewer git
/// tools against scratch repositories.
#[cfg(unix)]
mod git_tools {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LANE_TOOLS: [(&str, &str); 7] = [
        ("code-reviewer", "get_diff"),
        ("code-reviewer", "get_changed_files"),
        ("security-reviewer", "get_diff"),
        ("security-reviewer", "get_changed_files"),
        ("probe", "get_diff"),
        ("probe", "get_changed_files"),
        ("domain-reviewer", "get_diff"),
    ];

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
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

    /// Runs one lane's tool with the argc variables in `envs`, returning
    /// (exit code, stdout, stderr). code-reviewer ships its argc dispatcher
    /// in tools.sh, so it is run as a script; the other lanes are sourced.
    fn run_tool(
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
            format!("bash '{}' {function}", tools.display())
        } else {
            format!("source '{}'; {function}", tools.display())
        };
        let prompt_utils = scratch.join("prompt-utils.sh");
        fs::write(
            &prompt_utils,
            "info() { echo \"$*\"; }\nwarn() { echo \"$*\"; }\n",
        )
        .unwrap();
        let output = isolated_git_env(&mut Command::new("bash"))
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
        lane: &str,
        function: &str,
        (code, out, err): (i32, String, String),
        revision: &str,
    ) {
        assert_eq!(
            code, 1,
            "{lane} {function} must fail when git refuses {revision}: out={out} err={err}"
        );
        assert!(
            out.contains("error: git diff failed: ") && out.contains(revision),
            "{lane} {function} must report git's failure on {revision}: out={out} err={err}"
        );
        assert!(
            !out.contains("Diff contains") && !out.contains("Changed files"),
            "{lane} {function} must not present git's error as the change: {out}"
        );
    }

    #[test]
    fn review_lane_git_tools_fail_on_a_bad_revision() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        for (lane, function) in LANE_TOOLS {
            let result = run_tool(
                &scratch.0,
                &repo,
                lane,
                function,
                &[("argc_base", "no-such-ref")],
            );
            assert_fails_with_git_error(lane, function, result, "no-such-ref");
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
        for (lane, function) in LANE_TOOLS {
            let result = run_tool(&scratch.0, &repo, lane, function, &[]);
            assert_fails_with_git_error(lane, function, result, "HEAD~1");
        }
    }

    /// An empty but successful step still falls through to the next one, so
    /// a clean tree with history diffs against HEAD~1.
    #[test]
    fn review_lane_git_tools_fall_back_to_the_previous_commit_on_a_clean_tree() {
        let Some((scratch, repo)) = scratch_repo(&["base.txt", "feature.txt"]) else {
            return;
        };
        for (lane, function) in LANE_TOOLS {
            let (code, out, err) = run_tool(&scratch.0, &repo, lane, function, &[]);
            assert_eq!(code, 0, "{lane} {function} failed: out={out} err={err}");
            assert!(
                out.contains("feature.txt") && !out.contains("base.txt"),
                "{lane} {function} must show the last commit's change: {out}"
            );
        }
    }
}
