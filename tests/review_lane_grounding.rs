//! Review lanes read the code under review and report only what the diff
//! holds. These tests pin the deterministic guards behind that:
//!
//! - the read-only tools (`assets/functions/tools/{fs_*,ast_grep}.sh` through
//!   `assets/functions/utils/review-paths.sh`) resolve a relative path against
//!   the review checkout and refuse a read of tracked code inside another
//!   clone of the same origin repository, while other repositories, untracked
//!   local files and every non-review agent are unaffected; with the default
//!   `project_dir` of `.` the guard is inert;
//! - the review agents declare the `review_grounding` variable that turns the
//!   guard on;
//! - every agent node whose child declares `project_dir` seats it in the
//!   checkout its own script resolved, and a spawn variable carries that path
//!   JSON-encoded;
//! - code-reviewer keeps an unverified finding at its stated severity (only a
//!   verifier refutation drops one), and the review gauntlet reads a
//!   verification that failed as a whole as an incomplete review;
//! - a faulted code-reviewer context lane (org-context, prior-art) reaches
//!   the gauntlet as a DEGRADED code-review row, never a clean one;
//! - code-reviewer's anchor gate marks findings that do not point at a change
//!   of this diff and keeps them whole, a severity with no icon keeps its
//!   stated level, and facts.py keeps generated files out of review;
//! - code-reviewer's facts.py faults a diff that resolves to no changed files
//!   and a caller file list its own resolution does not cover, and the
//!   gauntlet's code-review lane passes its resolved diff and file list on
//!   fixed prompt lines;
//! - the gauntlet reads every adversary complaint whole, whatever line
//!   boundaries its model-written fields carry;
//! - the synthesis wording keeps prior-art notes as context and anchors
//!   consumer findings at the changed line.
//!
//! The fixtures mirror the failures they guard against: a review checkout, a
//! stale clone of the same repository in the working directory under the
//! repository's name, a worktree of the main clone, and an unrelated shared
//! library.

use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::Duration;

const TOOLS: [&str; 6] = [
    "fs_read.sh",
    "fs_cat.sh",
    "fs_grep.sh",
    "fs_glob.sh",
    "fs_ls.sh",
    "ast_grep.sh",
];

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn tool_path(tool: &str) -> PathBuf {
    manifest().join("assets/functions/tools").join(tool)
}

/// The first bash on PATH outside System32. The one Windows puts there is
/// the WSL launcher, which is not a shell: it prints a banner about missing
/// distributions and exits 1.
fn bash_program() -> Option<PathBuf> {
    which::which_all("bash")
        .ok()?
        .find(|path| is_outside_system32(path))
}

/// Keep in step with the System32 rule in .shared/base_suite.py, src/testing.rs
/// and tests/{agent_gate_scripts,verify_tiers,coder_gate_pins}.rs.
/// Splits on both separators because `Path::components` leaves a Windows
/// path whole on unix, where this is unit-tested.
fn is_outside_system32(path: &Path) -> bool {
    !path
        .to_string_lossy()
        .split(['/', '\\'])
        .any(|part| part.eq_ignore_ascii_case("system32"))
}

fn tools_available() -> bool {
    let ok = bash_program().is_some() && which::which("git").is_ok();
    if !ok {
        eprintln!("skipping: bash/git not available");
    }
    ok
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Unique per call: tests run in parallel threads of one process, so the pid
/// alone (or a clock) would hand two of them the same directory.
fn temp_dir(label: &str) -> TempDir {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = env::temp_dir().join(format!(
        "coyote-grounding-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `root/review` (the checkout under review, origin in scp form), `root/billing`
/// (a stale clone of the same repository, origin in https form) and
/// `root/shared-lib` (another repository). `root` is named by the caller, so
/// a root holding a space or a quote is exercised too.
struct Clones {
    _dir: TempDir,
    root: PathBuf,
    review: PathBuf,
    shadow: PathBuf,
    other: PathBuf,
}

fn clones_in(root_name: &str) -> Clones {
    let dir = temp_dir("clones");
    let root = dir.0.join(root_name);
    let seed = root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q"]);
    write(&seed.join("internal/plan.go"), "package plan // HEAD\n");
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "seed"]);
    let review = root.join("review");
    let shadow = root.join("billing");
    for clone in [&review, &shadow] {
        git(&root, &["clone", "-q", &s(&seed), &s(clone)]);
    }
    git(
        &review,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:Org/Billing.git",
        ],
    );
    git(
        &shadow,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/org/billing/",
        ],
    );
    write(&shadow.join("internal/plan.go"), "package plan // STALE\n");
    let other = root.join("shared-lib");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    git(
        &other,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:org/shared-lib.git",
        ],
    );
    write(&other.join("caller.go"), "package lib // CALLER\n");
    Clones {
        _dir: dir,
        root,
        review,
        shadow,
        other,
    }
}

fn clones() -> Clones {
    clones_in("root")
}

/// How a tool is run: the agent variables, and whether LLM_PROMPT_UTILS_FILE
/// points at a utils dir the way the engine's run-tool shim sets it.
#[derive(Default, Clone)]
struct Run<'a> {
    vars: Vec<(&'a str, String)>,
    utils_file: Option<PathBuf>,
}

fn review_run(review: &Path) -> Run<'static> {
    Run {
        vars: vec![
            ("LLM_AGENT_VAR_PROJECT_DIR", s(review)),
            ("LLM_AGENT_VAR_REVIEW_GROUNDING", "1".to_string()),
        ],
        utils_file: None,
    }
}

/// Runs one tool the way the engine does for an agent: `main` with the
/// `argc_*` options in the environment, cwd = `cwd`, the agent variables in
/// the env and the tool output collected from `$LLM_OUTPUT`.
fn run_script_tool(
    script: &Path,
    cwd: &Path,
    args: &[(&str, &str)],
    run: &Run,
    cache: &Path,
) -> String {
    let scratch = temp_dir("out");
    let output = scratch.0.join("llm-output");
    let mut cmd = Command::new(bash_program().unwrap());
    cmd.arg("-c")
        .arg("source \"$TOOL_UNDER_TEST\"; main")
        .current_dir(cwd)
        .env("TOOL_UNDER_TEST", script)
        .env("LLM_OUTPUT", &output)
        .env("COYOTE_REVIEW_ORIGIN_CACHE", cache)
        .env("COYOTE_CACHE_DIR", scratch.0.join("cache"))
        .env_remove("XDG_CACHE_HOME")
        .env_remove("LLM_PROMPT_UTILS_FILE")
        .env_remove("LLM_AGENT_VAR_PROJECT_DIR")
        .env_remove("LLM_AGENT_VAR_REVIEW_GROUNDING");
    for (k, v) in args {
        cmd.env(format!("argc_{k}"), v);
    }
    for (k, v) in &run.vars {
        cmd.env(k, v);
    }
    if let Some(utils) = &run.utils_file {
        cmd.env("LLM_PROMPT_UTILS_FILE", utils);
    }
    let out = cmd.output().unwrap();
    let text = fs::read_to_string(&output).unwrap_or_default();
    format!(
        "{text}{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run_tool(tool: &str, cwd: &Path, args: &[(&str, &str)], run: &Run, cache: &Path) -> String {
    run_script_tool(&tool_path(tool), cwd, args, run, cache)
}

fn assert_refused(out: &str, checkout_path_tail: &str, label: &str) {
    assert!(
        out.contains("Refused:") && out.contains("another clone of the repository under review"),
        "{label}: must refuse: {out}"
    );
    let named = out
        .lines()
        .find_map(|l| {
            l.strip_prefix(
                "It may not match the code being reviewed. Read the review checkout instead: ",
            )
        })
        .unwrap_or_else(|| panic!("{label}: no checkout path named: {out}"));
    assert!(
        named.replace('\\', "/").ends_with(checkout_path_tail),
        "{label}: must name {checkout_path_tail}: {out}"
    );
}

/// The #1001 shape: the engine's cwd holds a stale clone under the repo name
/// and the reviewer passes a relative path. Every read tool resolves it in the
/// review checkout, whatever characters the checkout's path holds.
#[test]
fn relative_paths_resolve_against_the_review_checkout() {
    if !tools_available() {
        return;
    }
    for root_name in ["root", "root with space", "root's quote"] {
        let c = clones_in(root_name);
        let cache = c.root.join("cache");
        let run = review_run(&c.review);
        for tool in ["fs_cat.sh", "fs_read.sh"] {
            let out = run_tool(tool, &c.root, &[("path", "internal/plan.go")], &run, &cache);
            assert!(out.contains("// HEAD"), "{root_name} {tool}: {out}");
            assert!(
                !out.contains("STALE"),
                "{root_name} {tool} read the stale clone: {out}"
            );
        }
        let out = run_tool(
            "fs_grep.sh",
            &c.root,
            &[("pattern", "package plan")],
            &run,
            &cache,
        );
        assert!(
            out.contains("// HEAD") && !out.contains("STALE"),
            "{root_name}: fs_grep with no path must search the checkout: {out}"
        );
        let out = run_tool("fs_glob.sh", &c.root, &[("pattern", "*.go")], &run, &cache);
        assert!(
            out.contains("review/internal/plan.go") && !out.contains("billing/"),
            "{root_name}: fs_glob with no path must search the checkout: {out}"
        );
        let out = run_tool("fs_ls.sh", &c.root, &[("path", "internal")], &run, &cache);
        assert!(out.contains("plan.go"), "{root_name}: {out}");

        let out = run_tool(
            "fs_read.sh",
            &c.root,
            &[("path", "billing/internal/plan.go")],
            &run,
            &cache,
        );
        assert!(!out.contains("STALE"), "{root_name}: {out}");
        assert!(
            out.contains("did you mean") && out.contains("internal/plan.go"),
            "{root_name}: the miss must name the checkout file it most likely means: {out}"
        );
    }
}

/// The engine's run-tool shim exports LLM_PROMPT_UTILS_FILE; the tools find
/// the guard next to it.
#[test]
fn tools_find_the_guard_through_the_engine_utils_file() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let mut run = review_run(&c.review);
    run.utils_file = Some(manifest().join("assets/functions/utils/prompt-utils.sh"));
    let out = run_tool(
        "fs_cat.sh",
        &c.root,
        &[("path", "internal/plan.go")],
        &run,
        &c.root.join("cache"),
    );
    assert!(out.contains("// HEAD"), "{out}");
}

/// A tool installed without the guard refuses in a review lane and reads
/// normally everywhere else.
#[test]
fn a_missing_guard_refuses_only_in_a_review_lane() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let lone = temp_dir("lone-tool");
    let tools = lone.0.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let script = tools.join("fs_cat.sh");
    fs::copy(tool_path("fs_cat.sh"), &script).unwrap();
    let target = c.review.join("internal/plan.go");
    let target = s(&target);
    let cache = c.root.join("cache");
    let out = run_script_tool(
        &script,
        &c.root,
        &[("path", &target)],
        &review_run(&c.review),
        &cache,
    );
    assert!(
        out.contains("Refused: the review path guard") && out.contains("is not installed"),
        "{out}"
    );
    let out = run_script_tool(
        &script,
        &c.root,
        &[("path", &target)],
        &Run::default(),
        &cache,
    );
    assert!(out.contains("// HEAD"), "{out}");
}

/// A tool with the guard block and its call lines removed: the tool as it was
/// before review grounding existed.
fn ungrounded_copy(tool: &str, dir: &Path) -> PathBuf {
    let text = fs::read_to_string(tool_path(tool)).unwrap();
    let start = text.find("# Review lanes ground relative paths").unwrap();
    let end_marker = "        REVIEW_GROUNDED_PATH=\"$1\"\n    }\nfi\n";
    let end = text[start..].find(end_marker).unwrap() + start + end_marker.len();
    let mut stripped = format!("{}{}", &text[..start], &text[end..]);
    stripped = stripped
        .lines()
        .filter(|l| {
            !l.contains("review_ground_path \"") && !l.contains("=\"$REVIEW_GROUNDED_PATH\"")
        })
        .map(|l| format!("{l}\n"))
        .collect();
    let path = dir.join(tool);
    fs::write(&path, stripped).unwrap();
    path
}

/// Every non-review agent (no grounding variable) gets byte-identical output
/// from all six tools, project_dir set or not.
#[test]
fn non_review_agents_get_byte_identical_tool_output() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let cache = c.root.join("cache");
    let baselines = temp_dir("baseline");
    let shadow_file = c.shadow.join("internal/plan.go");
    let shadow_file = s(&shadow_file);
    let shadow_dir = s(&c.shadow);
    let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("fs_read.sh", vec![("path", "billing/internal/plan.go")]),
        ("fs_read.sh", vec![("path", &*shadow_file)]),
        ("fs_cat.sh", vec![("path", "billing/internal/plan.go")]),
        ("fs_cat.sh", vec![("path", "missing.go")]),
        ("fs_grep.sh", vec![("pattern", "package")]),
        (
            "fs_grep.sh",
            vec![("pattern", "STALE"), ("path", &*shadow_dir)],
        ),
        ("fs_glob.sh", vec![("pattern", "*.go")]),
        ("fs_ls.sh", vec![("path", "billing")]),
        (
            "ast_grep.sh",
            vec![("pattern", "package $X"), ("path", &*shadow_dir)],
        ),
    ];
    let project = Run {
        vars: vec![("LLM_AGENT_VAR_PROJECT_DIR", s(&c.review))],
        utils_file: None,
    };
    for (tool, args) in &cases {
        let baseline = ungrounded_copy(tool, &baselines.0);
        for run in [Run::default(), project.clone()] {
            let expected = run_script_tool(&baseline, &c.root, args, &run, &cache);
            let actual = run_tool(tool, &c.root, args, &run, &cache);
            assert_eq!(actual, expected, "{tool} {args:?}");
        }
    }
}

/// The guard block is the same text in every tool, so no tool drifts.
#[test]
fn the_guard_block_is_identical_in_every_tool() {
    let block = |tool: &str| {
        let text = fs::read_to_string(tool_path(tool)).unwrap();
        let start = text.find("# Review lanes ground relative paths").unwrap();
        let end_marker = "        REVIEW_GROUNDED_PATH=\"$1\"\n    }\nfi\n";
        let end = text[start..].find(end_marker).unwrap() + start + end_marker.len();
        text[start..end].to_string()
    };
    let first = block(TOOLS[0]);
    for tool in TOOLS {
        assert_eq!(block(tool), first, "{tool}");
        assert!(
            fs::read_to_string(tool_path(tool))
                .unwrap()
                .contains("review_ground_path \""),
            "{tool} must ground its path argument"
        );
    }
}

/// A read that lands on tracked code in another clone of the reviewed
/// repository is refused, naming the same file in the review checkout,
/// whether it is absolute or relative, a file or a directory.
#[test]
fn reads_in_a_same_origin_clone_are_redirected_to_the_checkout() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let cache = c.root.join("cache");
    let run = review_run(&c.review);
    let shadow_file = c.shadow.join("internal/plan.go");
    let shadow_file = s(&shadow_file);
    let shadow_dir = s(&c.shadow);
    let shadow_sub = s(&c.shadow.join("internal"));
    for (tool, args, tail) in [
        (
            "fs_cat.sh",
            vec![("path", &*shadow_file)],
            "review/internal/plan.go",
        ),
        (
            "fs_read.sh",
            vec![("path", &*shadow_file)],
            "review/internal/plan.go",
        ),
        (
            "fs_read.sh",
            vec![("path", "../billing/internal/plan.go")],
            "review/internal/plan.go",
        ),
        ("fs_ls.sh", vec![("path", &*shadow_dir)], "review"),
        (
            "fs_grep.sh",
            vec![("pattern", "STALE"), ("path", &*shadow_sub)],
            "review/internal",
        ),
        (
            "fs_glob.sh",
            vec![("pattern", "*.go"), ("path", &*shadow_dir)],
            "review",
        ),
        (
            "ast_grep.sh",
            vec![("pattern", "package $X"), ("path", &*shadow_sub)],
            "review/internal",
        ),
    ] {
        let out = run_tool(tool, &c.root, &args, &run, &cache);
        assert_refused(&out, tail, &format!("{tool} {args:?}"));
        assert!(!out.contains("package plan // STALE"), "{tool}: {out}");
    }
}

/// Owner rule: reviewers still read callers and shared libraries in other
/// repositories, files outside any repository, the review checkout itself by
/// absolute path, and untracked local files of a same-origin clone.
#[test]
fn reads_in_other_repositories_and_untracked_files_still_succeed() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let cache = c.root.join("cache");
    let run = review_run(&c.review);
    let caller = s(&c.other.join("caller.go"));
    let out = run_tool("fs_cat.sh", &c.root, &[("path", &caller)], &run, &cache);
    assert!(out.contains("// CALLER"), "{out}");
    let other = s(&c.other);
    let out = run_tool(
        "fs_grep.sh",
        &c.root,
        &[("pattern", "CALLER"), ("path", &other)],
        &run,
        &cache,
    );
    assert!(out.contains("// CALLER"), "{out}");
    let own = s(&c.review.join("internal/plan.go"));
    let out = run_tool("fs_read.sh", &c.root, &[("path", &own)], &run, &cache);
    assert!(out.contains("// HEAD"), "{out}");
    let outside = c.root.join("notes.txt");
    write(&outside, "NOT A REPO\n");
    let out = run_tool(
        "fs_cat.sh",
        &c.root,
        &[("path", &s(&outside))],
        &run,
        &cache,
    );
    assert!(out.contains("NOT A REPO"), "{out}");
    let local = c.shadow.join("plans/x.md");
    write(&local, "LOCAL PLAN\n");
    let out = run_tool("fs_cat.sh", &c.root, &[("path", &s(&local))], &run, &cache);
    assert!(
        out.contains("LOCAL PLAN"),
        "an untracked file only the other clone has stays readable: {out}"
    );
}

/// A main clone and a worktree of it (same origin, shared config), the way a
/// task worktree sits next to the checkout coyote was started in.
struct Worktree {
    _dir: TempDir,
    main: PathBuf,
    worktree: PathBuf,
}

fn worktree() -> Worktree {
    let dir = temp_dir("worktree");
    let main = dir.0.join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(
        &main,
        &["remote", "add", "origin", "git@github.com:org/coyote.git"],
    );
    write(&main.join("src/lib.rs"), "// MAIN\n");
    write(&main.join("src/gone.rs"), "// GONE IN THE WORKTREE\n");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "base"]);
    let worktree = dir.0.join("task-1");
    git(
        &main,
        &["worktree", "add", "-q", &s(&worktree), "-b", "task"],
    );
    write(&worktree.join("src/lib.rs"), "// TASK\n");
    fs::remove_file(worktree.join("src/gone.rs")).unwrap();
    write(&main.join("plans/x.md"), "LOCAL PLAN\n");
    let exclude = main.join(".git/info/exclude");
    let mut text = fs::read_to_string(&exclude).unwrap_or_default();
    text.push_str("plans/\n");
    fs::write(&exclude, text).unwrap();
    Worktree {
        _dir: dir,
        main,
        worktree,
    }
}

/// The default project_dir (`.`, or none at all) names no checkout, so the
/// guard is inert even when the cwd is a same-origin clone of the reviewed
/// repository: reads behave exactly as without the guard.
#[test]
fn the_default_project_dir_leaves_reads_untouched() {
    if !tools_available() {
        return;
    }
    let w = worktree();
    let cache = w.main.join("../cache");
    let task_file = s(&w.worktree.join("src/lib.rs"));
    for project_dir in [None, Some("."), Some("./")] {
        let mut run = Run {
            vars: vec![("LLM_AGENT_VAR_REVIEW_GROUNDING", "1".to_string())],
            utils_file: None,
        };
        if let Some(p) = project_dir {
            run.vars.push(("LLM_AGENT_VAR_PROJECT_DIR", p.to_string()));
        }
        let out = run_tool(
            "fs_cat.sh",
            &w.main,
            &[("path", "src/lib.rs")],
            &run,
            &cache,
        );
        assert_eq!(out.trim(), "// MAIN", "{project_dir:?}: {out}");
        let out = run_tool("fs_cat.sh", &w.main, &[("path", &task_file)], &run, &cache);
        assert_eq!(out.trim(), "// TASK", "{project_dir:?}: {out}");
    }
    // An inherited project_dir that repeats the cwd's checkout says nothing
    // about which checkout is under review: inert too.
    let run = review_run(&w.main);
    let out = run_tool("fs_cat.sh", &w.main, &[("path", &task_file)], &run, &cache);
    assert_eq!(out.trim(), "// TASK", "{out}");
}

/// project_dir names the task worktree and coyote runs in the main clone: the
/// worktree reads normally, the main clone's tracked code is redirected to the
/// worktree, and only to a path that exists there.
#[test]
fn a_worktree_review_from_the_main_clone_is_grounded() {
    if !tools_available() {
        return;
    }
    let w = worktree();
    let cache = w.main.join("../cache");
    let run = review_run(&w.worktree);
    let out = run_tool(
        "fs_cat.sh",
        &w.main,
        &[("path", "src/lib.rs")],
        &run,
        &cache,
    );
    assert_eq!(out.trim(), "// TASK", "{out}");
    let task_file = s(&w.worktree.join("src/lib.rs"));
    let out = run_tool("fs_read.sh", &w.main, &[("path", &task_file)], &run, &cache);
    assert!(out.contains("1: // TASK"), "{out}");
    let main_file = s(&w.main.join("src/lib.rs"));
    let out = run_tool("fs_cat.sh", &w.main, &[("path", &main_file)], &run, &cache);
    assert_refused(
        &out,
        "task-1/src/lib.rs",
        "main clone file with a counterpart",
    );
    let gone = s(&w.main.join("src/gone.rs"));
    let out = run_tool("fs_cat.sh", &w.main, &[("path", &gone)], &run, &cache);
    assert_refused(&out, "task-1", "tracked file the worktree deleted");
    assert!(!out.contains("GONE IN THE WORKTREE"), "{out}");
    let plan = s(&w.main.join("plans/x.md"));
    let out = run_tool("fs_cat.sh", &w.main, &[("path", &plan)], &run, &cache);
    assert_eq!(
        out.trim(),
        "LOCAL PLAN",
        "an excluded local file stays readable: {out}"
    );
}

/// The origin lookup is cached per checkout root under a hashed key and
/// refreshed when the repository config changes.
#[test]
fn origin_lookups_are_cached_and_refreshed_with_the_config() {
    if !tools_available() {
        return;
    }
    let c = clones();
    let cache = c.root.join("cache");
    let run = review_run(&c.review);
    let shadow_file = s(&c.shadow.join("internal/plan.go"));
    let out = run_tool(
        "fs_cat.sh",
        &c.root,
        &[("path", &shadow_file)],
        &run,
        &cache,
    );
    assert!(out.contains("Refused:"), "{out}");
    let entries = || -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = fs::read_dir(&cache)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read_to_string(e.path()).unwrap(),
                )
            })
            .collect();
        v.sort();
        v
    };
    let first = entries();
    assert_eq!(first.len(), 2, "one entry per checkout root: {first:?}");
    assert!(
        first.iter().all(|(k, v)| k.len() == 40
            && k.chars().all(|c| c.is_ascii_hexdigit())
            && v == "github.com/org/billing"),
        "hashed keys; scp and https origins normalize to one form: {first:?}"
    );
    // A coarse mtime clock must still see the config as newer.
    sleep(Duration::from_millis(1100));
    git(
        &c.shadow,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:org/other.git",
        ],
    );
    let out = run_tool(
        "fs_cat.sh",
        &c.root,
        &[("path", &shadow_file)],
        &run,
        &cache,
    );
    assert!(
        out.contains("// STALE"),
        "a clone whose origin changed is no longer the reviewed repository: {out}"
    );
    assert!(
        entries().iter().any(|(_, v)| v == "github.com/org/other"),
        "{:?}",
        entries()
    );
}

/// Every review agent that reads code with the fs tools declares the variable
/// that turns the guard on, defaulting to on.
#[test]
fn review_agents_declare_review_grounding_on_by_default() {
    for rel in [
        "code-reviewer/graph.yaml",
        "domain-reviewer/config.yaml",
        "file-reviewer/config.yaml",
        "finding-verifier/graph.yaml",
        "adversary/graph.yaml",
        "security-reviewer/config.yaml",
    ] {
        let path = manifest().join("assets/agents").join(rel);
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let var = doc["variables"]
            .as_sequence()
            .unwrap_or_else(|| panic!("{rel}: variables"))
            .iter()
            .find(|v| v["name"].as_str() == Some("review_grounding"))
            .unwrap_or_else(|| panic!("{rel}: no review_grounding variable"));
        assert_eq!(var["default"].as_str(), Some("1"), "{rel}");
    }
}

fn python_available() -> bool {
    let ok = which::which("python3").is_ok();
    if !ok {
        eprintln!("skipping: python3 not available");
    }
    ok
}

fn jq_available() -> bool {
    let ok = which::which("jq").is_ok();
    if !ok {
        eprintln!("skipping: jq not available");
    }
    ok
}

fn agent_doc(rel: &str) -> serde_yaml::Value {
    let path = manifest().join("assets/agents").join(rel);
    serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

fn declares_project_dir(agent: &str) -> bool {
    ["graph.yaml", "config.yaml"]
        .iter()
        .map(|file| format!("{agent}/{file}"))
        .find(|rel| manifest().join("assets/agents").join(rel).is_file())
        .map(|rel| agent_doc(&rel))
        .and_then(|doc| doc["variables"].as_sequence().cloned())
        .is_some_and(|vars| {
            vars.iter()
                .any(|v| v["name"].as_str() == Some("project_dir"))
        })
}

/// An agent node's `inputs.project_dir` as the engine resolves it: a lone
/// `{{key}}` yields that state value; None when the node passes none, so
/// the child keeps the value inherited from the root run.
fn rendered_project_dir(node: &serde_yaml::Value, state: &Value) -> Option<String> {
    let template = node["inputs"]["project_dir"].as_str()?.trim();
    let key = template.strip_prefix("{{")?.strip_suffix("}}")?;
    state[key].as_str().map(str::to_string)
}

/// The project_dir an llm node tells the model to hand to agent__spawn: the
/// `{"project_dir": ...}` object in its instructions with its first `{{key}}`
/// replaced by the state value, as the engine interpolates it, then read back
/// as JSON. Err when the instructions name no such object or the rendered
/// object is not valid JSON.
fn spawned_project_dir(node: &serde_yaml::Value, state: &Value) -> Result<String, String> {
    let marker = r#"{"project_dir": "#;
    let instructions = node["instructions"].as_str().unwrap_or_default();
    let start = instructions.find(marker).ok_or_else(|| {
        format!("the instructions never tell the model to pass a {marker}...}} spawn variable")
    })?;
    let snippet = &instructions[start..];
    let open = snippet
        .find("{{")
        .ok_or("the spawn variable names no state key")?;
    let close = open
        + snippet[open..]
            .find("}}")
            .ok_or("the spawn variable's state key is unterminated")?;
    let key = snippet[open + 2..close].trim();
    let value = state[key]
        .as_str()
        .ok_or_else(|| format!("state holds no string {key}"))?;
    let rendered = format!("{}{value}{}", &snippet[..open], &snippet[close + 2..]);
    let spawned: Value = serde_json::Deserializer::from_str(&rendered)
        .into_iter()
        .next()
        .ok_or("the rendered spawn variables are empty")?
        .map_err(|e| {
            let head: String = rendered.chars().take(200).collect();
            format!("the rendered spawn variables are not JSON ({e}): {head}")
        })?;
    spawned["project_dir"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("the rendered spawn variables hold no project_dir: {spawned}"))
}

/// Merges a script's output into `state` key by key, as the engine does.
fn merge_into(state: &mut Value, update: &Value) {
    for (key, value) in update.as_object().unwrap() {
        state[key] = value.clone();
    }
}

/// Each review graph with the state its facts/signals script resolves when
/// the root run sits in the main clone and the caller names the worktree.
fn resolved_review_states(w: &Worktree) -> Vec<(&'static str, Value)> {
    [
        (
            "review-gauntlet/graph.yaml",
            "review-gauntlet/scripts/signals.py",
        ),
        ("code-reviewer/graph.yaml", "code-reviewer/scripts/facts.py"),
    ]
    .into_iter()
    .map(|(graph, script)| {
        let mut state = json!({
            "project_dir": s(&w.main),
            "project_dir_in": s(&w.worktree),
            "diff_spec": "worktree",
        });
        let resolved = run_script(script, &state);
        merge_into(&mut state, &resolved);
        (graph, state)
    })
    .collect()
}

/// A lane seated in `seated` reads `src/lib.rs` from the main clone's cwd;
/// only a seat in the worktree under review returns the task's file.
fn assert_seated_in_worktree(w: &Worktree, seated: &str, label: &str) {
    let run = review_run(Path::new(seated));
    let out = run_tool(
        "fs_cat.sh",
        &w.main,
        &[("path", "src/lib.rs")],
        &run,
        &w.main.join("../cache"),
    );
    assert_eq!(
        out.trim(),
        "// TASK",
        "{label}: the lane is seated in {seated}, not the worktree under review: {out}"
    );
}

/// The root run was started in the main clone, so every child inherits it
/// as `project_dir`; the caller names a task worktree as the checkout under
/// review. Each lane child must be seated in the worktree, so its grounded
/// read of `src/lib.rs` from the main clone's cwd returns the task's file.
#[test]
fn review_lanes_are_seated_in_the_worktree_under_review() {
    if !tools_available() || !python_available() {
        return;
    }
    let w = worktree();
    let inherited = s(&w.main);
    for (graph, state) in resolved_review_states(&w) {
        let doc = agent_doc(graph);
        let lanes: Vec<(String, serde_yaml::Value)> = doc["nodes"]
            .as_mapping()
            .unwrap()
            .iter()
            .filter(|(_, node)| node["type"].as_str() == Some("agent"))
            .map(|(id, node)| (id.as_str().unwrap().to_string(), node.clone()))
            .collect();
        assert!(!lanes.is_empty(), "{graph}: no agent nodes");
        for (id, node) in lanes {
            assert!(
                declares_project_dir(node["agent"].as_str().unwrap()),
                "{graph} {id}: the child agent declares no project_dir to seat"
            );
            let seated = rendered_project_dir(&node, &state).unwrap_or_else(|| inherited.clone());
            assert_seated_in_worktree(&w, &seated, &format!("{graph} {id}"));
        }
    }
}

/// Lanes an llm node starts with agent__spawn get no `inputs:`; the model
/// seats them only by passing project_dir as a spawn variable, so the
/// node's instructions must name it from the state key the script resolved.
#[test]
fn spawned_review_lanes_are_seated_in_the_worktree_under_review() {
    if !tools_available() || !python_available() {
        return;
    }
    let w = worktree();
    let mut spawners = 0;
    for (graph, state) in resolved_review_states(&w) {
        let doc = agent_doc(graph);
        for (id, node) in doc["nodes"].as_mapping().unwrap() {
            let spawns = node["type"].as_str() == Some("llm")
                && node["instructions"]
                    .as_str()
                    .is_some_and(|text| text.contains("agent__spawn"));
            if !spawns {
                continue;
            }
            spawners += 1;
            let label = format!("{graph} {}", id.as_str().unwrap());
            let seated =
                spawned_project_dir(node, &state).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_seated_in_worktree(&w, &seated, &label);
        }
    }
    assert!(spawners > 0, "no llm node spawns lane agents");
}

/// The spawn variables are a JSON object the model copies verbatim, so a
/// checkout path holding a quote, a backslash, a newline or a non-ASCII
/// letter must reach the spawned lane unchanged rather than break or extend
/// that object. facts.py takes a named path only when it is a directory, so
/// the test creates it; Windows forbids quotes, backslashes and newlines in a
/// name, so there the awkward letters are the ones it allows.
#[test]
fn spawn_variables_carry_an_awkward_project_dir_intact() {
    if !python_available() {
        return;
    }
    let dir = temp_dir("awkward");
    let outer = if cfg!(windows) {
        "say 'hi' & there; next"
    } else {
        "say \"hi\" \\ there\nnext"
    };
    let awkward_path = dir.0.join(outer).join("jos\u{e9}");
    fs::create_dir_all(&awkward_path).unwrap();
    let awkward = s(&awkward_path);
    let mut state = json!({
        "project_dir": s(&dir.0),
        "project_dir_in": awkward,
        "diff_spec": "worktree",
    });
    let resolved = run_script("code-reviewer/scripts/facts.py", &state);
    merge_into(&mut state, &resolved);
    let doc = agent_doc("code-reviewer/graph.yaml");
    assert_eq!(
        spawned_project_dir(&doc["nodes"]["aux_lanes"], &state),
        Ok(awkward)
    );
}

/// The parse step copies the caller's words for the checkout. A caller that
/// wrote "the configured project_dir" instead of a path once sent a review
/// lane to a directory named after that prose, and the lane died with no
/// changed files. Each fact script takes a named checkout only when it is a
/// directory and otherwise keeps the project_dir variable.
#[test]
fn a_prose_checkout_name_falls_back_to_the_project_dir_variable() {
    if !python_available() {
        return;
    }
    let dir = temp_dir("prose-checkout");
    let checkout = s(&dir.0);
    for script in [
        "code-reviewer/scripts/facts.py",
        "adversary/scripts/diff_facts.py",
        "review-gauntlet/scripts/signals.py",
    ] {
        let prose = json!({
            "project_dir": checkout,
            "project_dir_in": "the configured project_dir (the only checkout to review)",
            "diff_spec": "worktree",
        });
        let out = run_script(script, &prose);
        assert_eq!(out["project_dir"], json!(checkout), "{script}: {out}");

        let other = temp_dir("named-checkout");
        let named = json!({
            "project_dir": checkout,
            "project_dir_in": s(&other.0),
            "diff_spec": "worktree",
        });
        let out = run_script(script, &named);
        assert_eq!(out["project_dir"], json!(s(&other.0)), "{script}: {out}");
    }
}

/// Runs step-runner's resolve_step.sh from `cwd` with `project_dir` as the
/// caller's variable and returns the state it emits.
fn resolve_step_state(cwd: &Path, project_dir: &str) -> Value {
    let out = Command::new(bash_program().unwrap())
        .arg(manifest().join("assets/agents/step-runner/scripts/resolve_step.sh"))
        .current_dir(cwd)
        .env("LLM_AGENT_VAR_PROJECT_DIR", project_dir)
        .env("GRAPH_STATE", "{}")
        .env_remove("GRAPH_STATE_FILE")
        .env_remove("LLM_AGENT_VAR_PLANS_DIR")
        .env_remove("LLM_AGENT_VAR_STEP")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "resolve_step.sh: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "resolve_step.sh emitted invalid JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// step-runner is started with a relative project_dir; resolve_step, the
/// only way into the step's agent nodes, makes it absolute. Each agent node
/// whose child declares project_dir must pass that resolved value, or the
/// child keeps the root run's checkout.
#[test]
fn step_runner_agents_are_seated_in_the_resolved_project_dir() {
    if !tools_available() || !jq_available() {
        return;
    }
    let dir = temp_dir("step-runner");
    write(
        &dir.0.join("checkout/plans/steps/01-first.md"),
        "---\ntitle: first\nstatus: pending\n---\nfirst\n",
    );
    let state = resolve_step_state(&dir.0, "checkout");
    let resolved = state["project_dir"].as_str().unwrap();
    assert!(
        resolved != "checkout"
            && resolved.ends_with("checkout")
            && (resolved.starts_with('/') || Path::new(resolved).is_absolute()),
        "resolve_step.sh left project_dir unresolved: {resolved}"
    );
    let doc = agent_doc("step-runner/graph.yaml");
    let mut seated = 0;
    for (id, node) in doc["nodes"].as_mapping().unwrap() {
        if node["type"].as_str() != Some("agent") {
            continue;
        }
        seated += 1;
        let id = id.as_str().unwrap();
        assert!(
            declares_project_dir(node["agent"].as_str().unwrap()),
            "step-runner {id}: the child agent declares no project_dir to seat"
        );
        assert_eq!(
            node["inputs"]["project_dir"].as_str(),
            Some("{{project_dir}}"),
            "step-runner {id}: inputs.project_dir"
        );
        assert_eq!(
            rendered_project_dir(node, &state).as_deref(),
            Some(resolved),
            "step-runner {id}"
        );
    }
    assert!(seated > 0, "step-runner: no agent node seats a child");
}

/// Runs a shipped graph script with `state` delivered via GRAPH_STATE_FILE.
/// Python's stdio is set to Windows' cp1252 and UTF-8 mode is off, as on a
/// windows-latest runner where the engine sets neither, so a script that
/// leans on a platform default fails here too.
fn run_script(rel: &str, state: &Value) -> Value {
    run_script_env(rel, state, &[])
}

fn run_script_env(rel: &str, state: &Value, envs: &[(&str, &str)]) -> Value {
    let dir = temp_dir("state");
    let state_file = dir.0.join("state.json");
    fs::write(&state_file, state.to_string()).unwrap();
    let mut cmd = Command::new("python3");
    cmd.arg(manifest().join("assets/agents").join(rel))
        .env("GRAPH_STATE_FILE", &state_file)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "0")
        .env("PYTHONIOENCODING", "cp1252")
        .env("COYOTE_CACHE_DIR", dir.0.join("cache"))
        .env_remove("XDG_CACHE_HOME")
        .env_remove("GRAPH_STATE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{rel}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{rel} emitted invalid JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn critical(id: &str, file: &str, lines: &str) -> Value {
    json!({
        "id": id, "severity": "🔴 CRITICAL", "marker": "", "file": file, "lines": lines,
        "title": format!("critical {id}"), "block": format!("#### critical {id}")
    })
}

/// verdict.py, render.py and the gauntlet's verdict_gate.py over one state.
fn review_round(state: Value) -> (Value, String, Value) {
    review_round_with(state, json!({}))
}

/// `review_round` with `gauntlet_extra`'s keys added to the gauntlet's state.
fn review_round_with(mut state: Value, gauntlet_extra: Value) -> (Value, String, Value) {
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    state["verdict_out"] = verdict.clone();
    let report = run_script("code-reviewer/scripts/render.py", &state)["final_report"]
        .as_str()
        .unwrap()
        .to_string();
    let mut gauntlet_state = json!({
        "code_review_results": [report],
        "adversary_results": [],
        "security_results": [],
        "probe_results": []
    });
    for (key, value) in gauntlet_extra.as_object().unwrap() {
        gauntlet_state[key] = value.clone();
    }
    let gauntlet = run_script("review-gauntlet/scripts/verdict_gate.py", &gauntlet_state);
    (verdict, report, gauntlet)
}

/// Every unverified critical still blocks: it is counted, rendered under the
/// detailed findings with its unverified note, and the gauntlet routes it as
/// a finding to fix. Only a verifier refutation removes a finding.
fn unverified_criticals_block(
    label: &str,
    n: usize,
    verdict: &Value,
    report: &str,
    gauntlet: &Value,
) {
    assert_eq!(verdict["counts"]["🔴"], n, "{label}: {verdict}");
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{label}: {verdict}");
    assert!(
        verdict["findings_final"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["section"] == "blocking"),
        "{label}: an unverified critical stays blocking: {verdict}"
    );
    assert!(
        report.contains(&format!("found {n} critical")),
        "{label}: {report}"
    );
    let detailed = report.split("## Detailed Findings").nth(1).unwrap();
    assert!(
        detailed.contains("#### critical f1") && detailed.contains("*(unverified: "),
        "{label}: an unverified finding renders whole with its note: {report}"
    );
    let text = gauntlet["gauntlet_report"].as_str().unwrap();
    assert!(
        text.contains(&format!("code-review: {n} 🔴 CRITICAL finding(s)")),
        "{label}: the gauntlet must route unverified criticals as findings: {text}"
    );
    assert_eq!(
        gauntlet["gauntlet_verdict"], "BLOCKED",
        "{label}: {gauntlet}"
    );
}

fn code_review_row(gauntlet: &Value) -> String {
    gauntlet["gauntlet_report"]
        .as_str()
        .unwrap()
        .lines()
        .find(|l| l.starts_with("| code-review |"))
        .unwrap_or_default()
        .to_string()
}

/// A verifier that faults, returns no verdict for a finding, or dies never
/// turns a critical into a pass: the finding keeps blocking at its stated
/// severity. A verification that failed as a whole is also an incomplete
/// review. Each row pins its exact signal.
#[test]
fn unverified_criticals_keep_blocking() {
    if !python_available() {
        return;
    }
    let base = json!({
        "changed_files": ["internal/plan.go"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [critical("f1", "internal/plan.go", "10-12"), critical("f2", "internal/plan.go", "20")]
    });
    let soft = r#"[{"id":"f1","verdict":"UNVERIFIABLE","evidence":"","note":"PIPELINE-FAULT: verifier lane failed after retries"},{"id":"f2","verdict":"VERIFIED","evidence":"line 20","note":""}]"#;
    let mut state = base.clone();
    state["verifier_output"] = json!(soft);
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(
        verdict["counts"]["🔴"], 2,
        "a verified and an unverified critical both block: {verdict}"
    );
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .starts_with("1 finding(s) unverified, kept at their stated severity"),
        "{verdict}"
    );
    assert!(report.contains("found 2 critical"), "{report}");
    assert_eq!(gauntlet["gauntlet_incomplete_line"], "", "{gauntlet}");
    assert_eq!(
        code_review_row(&gauntlet),
        "| code-review | BLOCKED | 2 🔴 finding(s) |",
        "{gauntlet}"
    );

    // (label, verifier output, reason prefix, incomplete line, code-review row)
    let whole = "review incomplete: finding verification failed, 2 finding(s) unverified";
    let incomplete_line = "\nGAUNTLET_REVIEW_INCOMPLETE: code-review";
    let degraded_row = "| code-review | BLOCKED | PIPELINE-FAULT (degraded lane); 2 🔴 |";
    let blocked_row = "| code-review | BLOCKED | 2 🔴 finding(s) |";
    let kept = "2 finding(s) unverified, kept at their stated severity";
    for (label, verifier_output, reason, machine, row) in [
        (
            "per-finding faults",
            json!(
                r#"[{"id":"f1","verdict":"UNVERIFIABLE","evidence":"","note":"PIPELINE-FAULT: x"},{"id":"f2","verdict":"UNVERIFIABLE","evidence":"","note":"PIPELINE-FAULT: x"}]"#
            ),
            kept,
            "",
            blocked_row,
        ),
        ("no verdicts returned", json!("[]"), kept, "", blocked_row),
        (
            "dead verifier",
            json!("Agent node failed: timed out"),
            whole,
            incomplete_line,
            degraded_row,
        ),
        (
            "verified nothing",
            json!(
                r#"FINDING_VERIFIER_RESULTS
[{"id":"pipeline-fault","verdict":"UNVERIFIABLE","evidence":"","note":"PIPELINE-FAULT: parse failed"}]"#
            ),
            whole,
            incomplete_line,
            degraded_row,
        ),
    ] {
        let mut state = base.clone();
        state["verifier_output"] = verifier_output;
        let (verdict, report, gauntlet) = review_round(state);
        unverified_criticals_block(label, 2, &verdict, &report, &gauntlet);
        assert!(
            verdict["reason"].as_str().unwrap().starts_with(reason),
            "{label}: {verdict}"
        );
        assert_eq!(
            gauntlet["gauntlet_incomplete_line"], machine,
            "{label}: {gauntlet}"
        );
        assert_eq!(code_review_row(&gauntlet), row, "{label}: {gauntlet}");
        let text = gauntlet["gauntlet_report"].as_str().unwrap();
        assert!(
            !text.contains("not blocking"),
            "{label}: an unverified finding is never called non-blocking: {text}"
        );
        if machine.is_empty() {
            assert!(
                text.contains(
                    "- code-review: 2 unverified finding(s) kept at their stated severity"
                ),
                "{label}: {text}"
            );
        } else {
            assert!(
                text.contains("- code-review: review incomplete \u{2014} finding verification failed; 2 unverified finding(s)"),
                "{label}: {text}"
            );
        }
    }

    // Rigor folding still applies to an unverified finding: a deferred
    // convention warning stays deferred, never promoted to a blocker.
    let mut state = base;
    state["resolved_rigor"] = json!("prototype");
    state["findings"] = json!([{
        "id": "f1", "severity": "🟡 WARNING", "marker": "convention", "file": "internal/plan.go",
        "lines": "10", "title": "naming", "block": "#### naming"
    }]);
    state["verifier_output"] = json!("[]");
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_eq!(
        verdict["findings_final"][0]["section"], "deferred",
        "{verdict}"
    );
}

/// Control: a completed verification keeps its verified criticals blocking and
/// drops the provably false ones, with no review-incomplete wording.
#[test]
fn completed_verification_keeps_verified_criticals_blocking() {
    if !python_available() {
        return;
    }
    let state = json!({
        "changed_files": ["internal/plan.go"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [critical("f1", "internal/plan.go", "10"), critical("f2", "internal/plan.go", "20")],
        "verifier_output": r#"[{"id":"f1","verdict":"VERIFIED","evidence":"line 10","note":""},{"id":"f2","verdict":"FALSE","evidence":"","note":"no such call"}]"#
    });
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["counts"]["🔴"], 1, "{verdict}");
    assert_eq!(verdict["dropped_count"], 1, "{verdict}");
    assert!(
        !verdict["reason"]
            .as_str()
            .unwrap()
            .contains("review incomplete"),
        "{verdict}"
    );
    assert!(!report.contains("## Unverified findings"), "{report}");
    assert!(
        gauntlet["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("1 🔴 CRITICAL finding(s)"),
        "{gauntlet}"
    );
    assert_eq!(gauntlet["gauntlet_incomplete_line"], "", "{gauntlet}");
}

/// The engine starts a node as soon as any branch of a fan-out reaches it, so
/// cover_gate's lanes must all arrive at synthesize in the same super-step. A
/// lane that detours through a fallback marker arrives a step late: synthesize
/// then runs twice, the second time beside anchor_gate, and both write
/// `findings` in one super-step, which kills the graph. Every lane, and
/// aux_lanes' fallback, routes to the one `lanes_join` node instead.
#[test]
fn code_reviewer_lanes_meet_at_one_join() {
    let doc = agent_doc("code-reviewer/graph.yaml");
    let nodes = &doc["nodes"];
    let lanes: Vec<&str> = nodes["cover_gate"]["next"]
        .as_sequence()
        .expect("cover_gate fans out")
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .collect();
    assert_eq!(lanes, ["map_domains", "aux_lanes", "downstream_sweep"]);
    for lane in lanes {
        assert_eq!(
            nodes[lane]["next"].as_str(),
            Some("lanes_join"),
            "{lane}.next"
        );
        if let Some(fallback) = nodes[lane].get("fallback") {
            assert_eq!(fallback.as_str(), Some("lanes_join"), "{lane}.fallback");
        }
    }
    assert_eq!(nodes["aux_lanes"]["fallback"].as_str(), Some("lanes_join"));
    assert_eq!(nodes["lanes_join"]["next"].as_str(), Some("synthesize"));
    assert!(nodes["lanes_join"].get("fallback").is_none());
}

/// lanes_join runs after every round, so its fault marker must tell aux_lanes'
/// answer from its failure: state_updates store both as text, the answer as
/// its JSON object and a failure as the engine's message.
#[test]
fn lanes_join_marks_only_a_failed_aux_lane() {
    if !python_available() {
        return;
    }
    let answer = json!({
        "org_context_notes": "a recorded decision",
        "prior_art_notes": "",
        "aux_note": "",
        "aux_faulted": []
    })
    .to_string();
    for (label, aux_failure) in [
        ("the lanes' answer", json!(answer)),
        ("no aux run", json!("")),
        ("no aux_failure key", Value::Null),
    ] {
        let mut state = json!({"org_context_agent": "org-ctx", "prior_art_agent": "prior"});
        if !aux_failure.is_null() {
            state["aux_failure"] = aux_failure;
        }
        let out = run_script("code-reviewer/scripts/aux_fault.py", &state);
        assert_eq!(out, json!({}), "{label}: {out}");
    }
    for failure in [
        "LLM node failed: timed out",
        "LLM node structured-extraction failed: no JSON object",
    ] {
        let state = json!({"aux_failure": failure, "org_context_agent": "org-ctx"});
        let out = run_script("code-reviewer/scripts/aux_fault.py", &state);
        let note = out["aux_note"].as_str().unwrap_or_default();
        assert!(
            note.starts_with("PIPELINE-FAULT:") && note.contains(failure),
            "{out}"
        );
        assert_eq!(out["aux_faulted"], json!(["org-context"]), "{out}");
    }
}

/// A faulted aux context lane never leaves a clean code-review row: render.py
/// names it under the verdict line, and the gauntlet turns a green row into
/// DEGRADED (not green, so a re-review never settles it) with a machine line,
/// while a blocked row stays blocked and names the lanes.
#[test]
fn degraded_aux_lanes_reach_the_gauntlet() {
    if !python_available() {
        return;
    }
    let aux_fault = |agents: Value| {
        let mut state = json!({"aux_failure": "LLM node failed: timed out"});
        for (key, agent) in agents.as_object().unwrap() {
            state[key] = agent.clone();
        }
        run_script("code-reviewer/scripts/aux_fault.py", &state)["aux_faulted"].clone()
    };
    let both = aux_fault(json!({"org_context_agent": "org-ctx", "prior_art_agent": "prior"}));
    let prior_only = aux_fault(json!({"org_context_agent": "", "prior_art_agent": "prior"}));
    let none = aux_fault(json!({"org_context_agent": "", "prior_art_agent": ""}));
    let verified = r#"[{"id":"f1","verdict":"VERIFIED","evidence":"line 10","note":""}]"#;
    let critical_finding = json!({
        "findings": [critical("f1", "internal/plan.go", "10")],
        "verifier_output": verified
    });
    let none_extra = json!({});
    // (label, aux_faulted, code-reviewer state extra, gauntlet state extra,
    //  gauntlet verdict, code-review row, degraded lanes)
    for (label, aux_faulted, review_extra, gauntlet_extra, verdict, row, lanes) in [
        (
            "org-context faulted",
            json!(["org-context"]),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: org-context |",
            "org-context",
        ),
        (
            "aux_fault with both lanes configured",
            both,
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: org-context, prior-art |",
            "org-context, prior-art",
        ),
        (
            "aux_fault with one lane configured",
            prior_only,
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: prior-art |",
            "prior-art",
        ),
        (
            "aux_fault with no lane configured",
            none,
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: aux |",
            "aux",
        ),
        (
            "not a list",
            json!("org-context"),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: aux |",
            "aux",
        ),
        (
            "explicit null",
            Value::Null,
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: aux |",
            "aux",
        ),
        (
            "a non-str item",
            json!(["org-context", 7]),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: org-context, aux |",
            "org-context, aux",
        ),
        (
            "an unknown lane name",
            json!(["security"]),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: aux |",
            "aux",
        ),
        (
            "a lane name carrying the line's separators",
            json!(["org-context", "prior-art, x)"]),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | MERGE-READY; degraded: org-context, aux |",
            "org-context, aux",
        ),
        (
            "faulted lane on a NEEDS-HUMAN review",
            json!(["org-context"]),
            &json!({"touches_auth": true}),
            &none_extra,
            "PASS",
            "| code-review | DEGRADED | NEEDS-HUMAN, no 🔴; degraded: org-context |",
            "org-context",
        ),
        (
            "no faulted lane",
            json!([]),
            &none_extra,
            &none_extra,
            "PASS",
            "| code-review | GREEN | MERGE-READY |",
            "",
        ),
        (
            "faulted lane with a critical",
            json!(["prior-art"]),
            &critical_finding,
            &none_extra,
            "BLOCKED",
            "| code-review | BLOCKED | 1 🔴 finding(s); degraded: prior-art |",
            "prior-art",
        ),
        (
            "faulted lane on an incomplete code review",
            json!(["org-context"]),
            &none_extra,
            &json!({"review_incomplete": ["code-review"]}),
            "BLOCKED",
            "| code-review | BLOCKED | review incomplete; degraded: org-context |",
            "org-context",
        ),
    ] {
        let mut state = json!({
            "changed_files": ["internal/plan.go"],
            "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
            "findings": [],
            "verifier_output": "[]",
            "aux_faulted": aux_faulted
        });
        for (key, value) in review_extra.as_object().unwrap() {
            state[key] = value.clone();
        }
        let (_, report, gauntlet) = review_round_with(state, gauntlet_extra.clone());
        let under_verdict = report.lines().nth(3).unwrap_or_default();
        let text = gauntlet["gauntlet_report"].as_str().unwrap();
        assert_eq!(gauntlet["gauntlet_verdict"], verdict, "{label}: {gauntlet}");
        assert_eq!(code_review_row(&gauntlet), row, "{label}: {gauntlet}");
        if lanes.is_empty() {
            assert!(
                !under_verdict.starts_with("Degraded lanes:"),
                "{label}: {report}"
            );
            assert_eq!(
                gauntlet["gauntlet_degraded_line"], "",
                "{label}: {gauntlet}"
            );
            assert!(!text.contains("DEGRADED"), "{label}: {text}");
        } else {
            assert_eq!(
                under_verdict,
                format!(
                    "Degraded lanes: {lanes} -- faulted; their context is missing from this review"
                ),
                "{label}: {report}"
            );
            assert_eq!(
                gauntlet["gauntlet_degraded_line"],
                format!("\nGAUNTLET_DEGRADED: code-review ({lanes})"),
                "{label}: {gauntlet}"
            );
            assert!(
                text.contains(&format!(
                    "- code-review: sub-lane(s) {lanes} faulted -- their context is missing from this review"
                )),
                "{label}: {text}"
            );
        }
    }

    // A `Degraded lanes:` line that drifted from the contract wording still
    // degrades the row.
    let label = "reworded Degraded lanes line";
    let gauntlet = run_script(
        "review-gauntlet/scripts/verdict_gate.py",
        &json!({
            "code_review_results": ["**Verdict: MERGE-READY**\nDegraded lanes: org-context faulted"],
            "adversary_results": [],
            "security_results": [],
            "probe_results": []
        }),
    );
    assert_eq!(gauntlet["gauntlet_verdict"], "PASS", "{label}: {gauntlet}");
    assert_eq!(
        code_review_row(&gauntlet),
        "| code-review | DEGRADED | MERGE-READY; degraded: aux |",
        "{label}: {gauntlet}"
    );
    assert_eq!(
        gauntlet["gauntlet_degraded_line"], "\nGAUNTLET_DEGRADED: code-review (aux)",
        "{label}: {gauntlet}"
    );
}

/// A dead context brief degrades the code-review row the same way a dead aux
/// lane does, ahead of any aux lane, and never changes the verdict; a marker
/// that is not a bool still degrades it.
#[test]
fn degraded_context_brief_reaches_the_gauntlet() {
    if !python_available() {
        return;
    }
    let faulted = run_script(
        "code-reviewer/scripts/context_fault.py",
        &json!({"context_failure": "LLM node failed: timed out"}),
    )["context_faulted"]
        .clone();
    // (label, context_faulted, aux_faulted, code-review row, degraded lanes)
    for (label, context_faulted, aux_faulted, row, lanes) in [
        (
            "context brief faulted",
            faulted.clone(),
            json!([]),
            "| code-review | DEGRADED | MERGE-READY; degraded: context-brief |",
            "context-brief",
        ),
        (
            "context brief and an aux lane faulted",
            faulted,
            json!(["prior-art"]),
            "| code-review | DEGRADED | MERGE-READY; degraded: context-brief, prior-art |",
            "context-brief, prior-art",
        ),
        (
            "context brief marker not a bool",
            json!("true"),
            json!([]),
            "| code-review | DEGRADED | MERGE-READY; degraded: context-brief |",
            "context-brief",
        ),
        (
            "context brief not faulted",
            json!(false),
            json!([]),
            "| code-review | GREEN | MERGE-READY |",
            "",
        ),
    ] {
        let state = json!({
            "changed_files": ["internal/plan.go"],
            "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
            "findings": [],
            "verifier_output": "[]",
            "context_faulted": context_faulted,
            "aux_faulted": aux_faulted
        });
        let (verdict, report, gauntlet) = review_round(state);
        assert_eq!(verdict["verdict"], "MERGE-READY", "{label}: {verdict}");
        assert_eq!(gauntlet["gauntlet_verdict"], "PASS", "{label}: {gauntlet}");
        assert_eq!(code_review_row(&gauntlet), row, "{label}: {gauntlet}");
        let under_verdict = report.lines().nth(3).unwrap_or_default();
        let text = gauntlet["gauntlet_report"].as_str().unwrap();
        if lanes.is_empty() {
            assert!(
                !under_verdict.starts_with("Degraded lanes:"),
                "{label}: {report}"
            );
            assert_eq!(
                gauntlet["gauntlet_degraded_line"], "",
                "{label}: {gauntlet}"
            );
            assert!(!text.contains("DEGRADED"), "{label}: {text}");
        } else {
            assert_eq!(
                under_verdict,
                format!(
                    "Degraded lanes: {lanes} -- faulted; their context is missing from this review"
                ),
                "{label}: {report}"
            );
            assert_eq!(
                gauntlet["gauntlet_degraded_line"],
                format!("\nGAUNTLET_DEGRADED: code-review ({lanes})"),
                "{label}: {gauntlet}"
            );
            assert!(
                text.contains(&format!(
                    "- code-review: sub-lane(s) {lanes} faulted -- their context is missing from this review"
                )),
                "{label}: {text}"
            );
        }
    }
}

/// The gauntlet's reply carries the degraded machine line right after the
/// incomplete line, and the state default keeps it empty when the gate never
/// ran.
#[test]
fn gauntlet_reply_interpolates_the_degraded_line() {
    let doc = agent_doc("review-gauntlet/graph.yaml");
    let output = doc["nodes"]["done"]["output"].as_str().unwrap();
    assert!(
        output.starts_with(
            "GAUNTLET: {{gauntlet_verdict}}{{gauntlet_incomplete_line}}{{gauntlet_degraded_line}}\n"
        ),
        "{output}"
    );
    assert_eq!(
        doc["initial_state"]["gauntlet_degraded_line"].as_str(),
        Some(""),
        "the reply must not render a raw placeholder when the gate never ran"
    );
}

/// The reply's first lines as a caller reads them: the verdict alone on line
/// one, the incomplete line directly under it, then the degraded line.
#[test]
fn gauntlet_reply_orders_the_machine_lines() {
    let doc = agent_doc("review-gauntlet/graph.yaml");
    let template = doc["nodes"]["done"]["output"].as_str().unwrap();
    let render = |verdict: &str, incomplete: &str| {
        template
            .replace("{{gauntlet_verdict}}", verdict)
            .replace("{{gauntlet_incomplete_line}}", incomplete)
            .replace(
                "{{gauntlet_degraded_line}}",
                "\nGAUNTLET_DEGRADED: code-review (org-context)",
            )
            .replace("{{gauntlet_report}}", "report")
    };
    let blocked = render("BLOCKED", "\nGAUNTLET_REVIEW_INCOMPLETE: probe");
    assert_eq!(
        blocked.lines().take(3).collect::<Vec<_>>(),
        [
            "GAUNTLET: BLOCKED",
            "GAUNTLET_REVIEW_INCOMPLETE: probe",
            "GAUNTLET_DEGRADED: code-review (org-context)"
        ],
        "{blocked}"
    );
    let pass = render("PASS", "");
    assert_eq!(
        pass.lines().take(2).collect::<Vec<_>>(),
        [
            "GAUNTLET: PASS",
            "GAUNTLET_DEGRADED: code-review (org-context)"
        ],
        "{pass}"
    );
}

const DEGRADED_MERGE_READY: &str = "**Verdict: MERGE-READY**\nDegraded lanes: org-context -- faulted; their context is missing from this review";

/// An incomplete lane blocks as before, and a degraded code-review report on
/// the same run still reaches the caller as its own line.
#[test]
fn incomplete_and_degraded_lanes_both_reach_the_reply() {
    if !python_available() {
        return;
    }
    let out = run_script(
        "review-gauntlet/scripts/verdict_gate.py",
        &json!({
            "code_review_results": [DEGRADED_MERGE_READY],
            "adversary_results": [],
            "security_results": [],
            "probe_results": [],
            "review_incomplete": ["probe"]
        }),
    );
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: probe",
        "{out}"
    );
    assert_eq!(
        out["gauntlet_degraded_line"], "\nGAUNTLET_DEGRADED: code-review (org-context)",
        "{out}"
    );
}

/// The round record never shows a degraded code-review lane as green, so a
/// later re-review cannot settle it.
#[test]
fn a_degraded_lane_is_recorded_not_green() {
    if !python_available() || which::which("git").is_err() {
        return;
    }
    let dir = temp_dir("degraded-round");
    let repo = dir.0.join("repo");
    let cache = dir.0.join("cache");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let out = run_script_env(
        "review-gauntlet/scripts/verdict_gate.py",
        &json!({
            "project_dir": repo.to_string_lossy(),
            "code_review_results": [DEGRADED_MERGE_READY],
            "adversary_results": [],
            "security_results": [],
            "probe_results": []
        }),
        &[("COYOTE_CACHE_DIR", cache.to_str().unwrap())],
    );
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    let repos: Vec<PathBuf> = fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(repos.len(), 1, "{repos:?}");
    let record_path = repos[0]
        .join("gauntlet-rounds")
        .join(format!("{head}.json"));
    let record: Value = serde_json::from_str(&fs::read_to_string(record_path).unwrap()).unwrap();
    let lane = record["lanes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["lane"] == "code-review")
        .unwrap_or_else(|| panic!("{record}"));
    assert_eq!(lane["verdict"], "DEGRADED", "{record}");
    assert_eq!(lane["green"], false, "{record}");
}

/// Both callers read a degraded line as a degraded pass, never a clean one.
#[test]
fn callers_never_read_a_degraded_pass_as_clean() {
    for rel in ["sisyphus/instructions.md", "architect/instructions.md"] {
        let text = fs::read_to_string(manifest().join("assets/agents").join(rel))
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for needle in [
            "`GAUNTLET_DEGRADED: <lane> (<sub-lanes>)`",
            "is a degraded pass, not a clean one",
            "never call the review clean",
        ] {
            assert!(text.contains(needle), "{rel} lacks {needle:?}");
        }
    }
}

/// A git repository with a base commit and a head commit, the shape a PR
/// review checks out: `internal/plan.go` grows from 30 to 38 lines with line 5
/// changed, and the head adds generated files of every recognised kind.
struct PrRepo {
    _dir: TempDir,
    root: PathBuf,
    repo: PathBuf,
    base: String,
}

fn numbered(n: usize, changed: Option<usize>) -> String {
    (1..=n)
        .map(|i| {
            if Some(i) == changed {
                format!("changed {i}\n")
            } else {
                format!("line {i}\n")
            }
        })
        .collect()
}

fn pr_repo() -> PrRepo {
    let dir = temp_dir("pr");
    let root = dir.0.clone();
    let repo = root.join("pr-review-billing-1001");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join("internal/plan.go"), &numbered(30, None));
    write(&repo.join("internal/other.go"), "package other\n");
    write(
        &repo.join(".gitattributes"),
        "api/*.ts linguist-generated\n",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let base = String::from_utf8_lossy(&out.stdout).trim().to_string();
    write(&repo.join("internal/plan.go"), &numbered(38, Some(5)));
    write(
        &repo.join("gen/go/admin/v1/service.pb.go"),
        "// Code generated by a tool. DO NOT EDIT.\npackage v1\n",
    );
    write(
        &repo.join("internal/rpc/admin.connect.go"),
        "// Code generated by a tool. DO NOT EDIT.\n\npackage rpc\n",
    );
    write(
        &repo.join("internal/store/plan_gen.go"),
        "// @generated\npackage store\n",
    );
    write(
        &repo.join("internal/msgs_pb.ts"),
        "/* This file is generated. Do not edit. */\nexport {}\n",
    );
    write(&repo.join("api/client.ts"), "export {}\n");
    write(
        &repo.join("internal/codec.go"),
        "// Code generated by protoc-gen-x. DO NOT EDIT.\npackage internal\n",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "head"]);
    PrRepo {
        _dir: dir,
        root,
        repo,
        base,
    }
}

fn finding(id: &str, severity: &str, file: &str, lines: &str) -> Value {
    json!({
        "id": id, "severity": severity, "marker": "", "file": file, "lines": lines,
        "title": format!("finding {id}"), "block": format!("#### finding {id}")
    })
}

fn facts(pr: &PrRepo) -> Value {
    run_script(
        "code-reviewer/scripts/facts.py",
        &json!({"project_dir_in": pr.repo.to_string_lossy(), "diff_spec": pr.base}),
    )
}

/// Generated files never reach domain grouping or review, and the report
/// lists them as generated, not reviewed.
#[test]
fn generated_files_are_excluded_from_review_and_listed() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let f = facts(&pr);
    assert_eq!(f["changed_files"], json!(["internal/plan.go"]), "{f}");
    assert_eq!(f["file_count"], 1, "{f}");
    let mut generated: Vec<&str> = f["generated_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g.as_str().unwrap())
        .collect();
    generated.sort_unstable();
    assert_eq!(
        generated,
        [
            "api/client.ts",
            "gen/go/admin/v1/service.pb.go",
            "internal/codec.go",
            "internal/msgs_pb.ts",
            "internal/rpc/admin.connect.go",
            "internal/store/plan_gen.go",
        ],
        "linguist-generated and every generated-header form: {f}"
    );
    let groups = run_script("code-reviewer/scripts/group_domains.py", &f);
    let grouped: Vec<&str> = groups["proposed_groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["files"].as_array().unwrap())
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(grouped, ["internal/plan.go"], "{groups}");

    let mut state = f.clone();
    state["domain_reports"] = json!(["clean report. DOMAIN_REVIEW_COMPLETE"]);
    state["findings"] = json!([]);
    let (verdict, report, _) = review_round(state);
    assert_eq!(verdict["verdict"], "MERGE-READY", "{verdict}");
    let section = report
        .split("## Generated, not reviewed")
        .nth(1)
        .unwrap_or_else(|| panic!("the report must list generated files: {report}"));
    assert!(
        section.contains("`gen/go/admin/v1/service.pb.go`"),
        "{report}"
    );
}

/// The anchor gate is advisory. Every finding goes on whole (block and
/// marker included) to verification; one outside or far from every changed
/// hunk carries the reason as an anchor note in its block: a path outside
/// the diff, a generated file, a line past the end of the file, a range far
/// from every change (a broken caller, missing code), no range at all.
#[test]
fn anchor_gate_marks_unanchored_findings_and_keeps_them_whole() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let mut state = facts(&pr);
    let absolute = pr.repo.join("internal/plan.go");
    state["findings"] = json!([
        finding("past-eof", "🔴 CRITICAL", "internal/plan.go", "45-50"),
        finding("on-change", "🔴 CRITICAL", "internal/plan.go", "5"),
        finding("adjacent", "🟡 WARNING", "internal/plan.go", "L7-L8"),
        finding("appended", "🟡 WARNING", "internal/plan.go", "33-35"),
        finding(
            "repo-prefixed",
            "🟡 WARNING",
            "billing/internal/plan.go",
            "4-6"
        ),
        finding(
            "absolute",
            "🟢 SUGGESTION",
            &absolute.to_string_lossy(),
            "5"
        ),
        finding("not-in-diff", "🔴 CRITICAL", "internal/other.go", "1"),
        finding(
            "generated",
            "🔴 CRITICAL",
            "gen/go/admin/v1/service.pb.go",
            "1"
        ),
        finding("far", "🟡 WARNING", "internal/plan.go", "15-17"),
        finding("no-lines", "🟢 SUGGESTION", "internal/plan.go", "")
    ]);
    state["findings"][8]["marker"] = json!("correctness");
    state["findings"][8]["block"] = json!(
        "#### finding far\n- **Description**: the caller at line 16 still passes the old unit"
    );
    let out = run_script("code-reviewer/scripts/anchor_gate.py", &state);
    assert_eq!(out["anchor_checked"], true, "{out}");
    assert_eq!(out["anchor_error"], "", "{out}");
    let kept: Vec<(&str, &str)> = out["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["id"].as_str().unwrap(), f["file"].as_str().unwrap()))
        .collect();
    assert_eq!(
        kept,
        [
            ("past-eof", "internal/plan.go"),
            ("on-change", "internal/plan.go"),
            ("adjacent", "internal/plan.go"),
            ("appended", "internal/plan.go"),
            ("repo-prefixed", "internal/plan.go"),
            ("absolute", "internal/plan.go"),
            ("not-in-diff", "internal/other.go"),
            ("generated", "gen/go/admin/v1/service.pb.go"),
            ("far", "internal/plan.go"),
            ("no-lines", "internal/plan.go"),
        ],
        "no finding is removed by the anchor check: {out}"
    );
    let far = &out["findings"][8];
    assert_eq!(far["marker"], "correctness", "{out}");
    let block = far["block"].as_str().unwrap();
    assert!(
        block.contains("still passes the old unit")
            && block.contains("not within 3 lines of a change")
            && far["anchor_note"]
                .as_str()
                .unwrap()
                .contains("not within 3 lines"),
        "the full block survives and carries the anchor fact: {out}"
    );
    assert!(
        out["findings"][1].get("anchor_note").is_none(),
        "an anchored finding carries no note: {out}"
    );
    let reasons: Vec<(&str, &str)> = out["unanchored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["id"].as_str().unwrap(), u["reason"].as_str().unwrap()))
        .collect();
    let reason = |id: &str| {
        reasons
            .iter()
            .find(|(i, _)| *i == id)
            .unwrap_or_else(|| panic!("{id} must be dropped: {out}"))
            .1
    };
    assert!(reason("past-eof").contains("outside internal/plan.go (38 lines)"));
    assert!(reason("not-in-diff").contains("not a changed file of this diff"));
    assert!(reason("generated").contains("generated file, not reviewed"));
    assert!(reason("far").contains("not within 3 lines of a change"));
    assert!(reason("no-lines").contains("no line range"));
    assert_eq!(reasons.len(), 5, "{out}");

    // The unanchored correctness warning keeps the round NEEDS-HUMAN once
    // the verifier confirms it, exactly as an anchored one would.
    let mut state = state;
    for key in ["findings", "unanchored", "anchor_checked", "anchor_error"] {
        state[key] = out[key].clone();
    }
    state["domain_reports"] = json!(["clean report. DOMAIN_REVIEW_COMPLETE"]);
    state["findings"] = json!([out["findings"][8].clone()]);
    state["unanchored"] = json!([out["unanchored"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == "far")
        .unwrap()
        .clone()]);
    state["verifier_output"] =
        json!(r#"[{"id":"far","verdict":"VERIFIED","evidence":"line 16","note":""}]"#);
    let (verdict, report, _) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .contains("1 🟡 [correctness] finding(s)"),
        "{verdict}"
    );
    let detailed = report.split("## Detailed Findings").nth(1).unwrap();
    assert!(
        detailed.contains("still passes the old unit"),
        "the unanchored finding renders as a full finding: {report}"
    );
}

/// A completeness gate that crashes leaves a report verdict.py counts as a
/// faulted lane, so the slice never reads as reviewed.
#[test]
fn completeness_gate_crash_counts_as_pipeline_fault() {
    if !python_available() {
        return;
    }
    let crashed = run_script(
        "code-reviewer/scripts/completeness_gate.py",
        &json!(["not an object"]),
    );
    let report = crashed["domain_report"]
        .as_str()
        .unwrap_or_else(|| panic!("{crashed}"));
    assert!(
        report.starts_with("> ⚠️ PIPELINE-FAULT: completeness gate crashed: "),
        "{report}"
    );
    let state = json!({
        "changed_files": ["a.go"],
        "domain_reports": [report, "clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": "[]",
        "anchor_checked": true
    });
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict.to_string().contains("1 of 2 domain review lane(s)"),
        "{verdict}"
    );
}

/// A leader whose diff could not be fetched reports only the fault marker
/// and the tool's error line. The gate keeps that report as it is instead of
/// asking for the full sections, a retry that could drop the marker and let
/// the slice read as clean.
#[test]
fn completeness_gate_keeps_a_fault_only_report_verbatim() {
    if !python_available() {
        return;
    }
    let report = "> ⚠️ PIPELINE-FAULT: error: git diff failed: fatal: bad revision 'no-such-ref'";
    let gated = run_script(
        "code-reviewer/scripts/completeness_gate.py",
        &json!({
            "domain_report": format!("\n{report}"),
            "gate_attempts": 0,
            "domain_group": {"domain": "x"}
        }),
    );
    assert_eq!(
        gated,
        json!({}),
        "the gate must not retry or rewrite: {gated}"
    );
    let state = json!({
        "changed_files": ["a.go"],
        "domain_reports": [report, "clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": "[]",
        "anchor_checked": true
    });
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict.to_string().contains("1 of 2 domain review lane(s)"),
        "{verdict}"
    );
}

/// A report still missing a section after the retry is a pipeline fault the
/// verdict counts, so it can never read MERGE-READY.
#[test]
fn completeness_gate_missing_section_after_retry_counts_as_pipeline_fault() {
    if !python_available() {
        return;
    }
    let flagged = run_script(
        "code-reviewer/scripts/completeness_gate.py",
        &json!({
            "domain_report": "## Domain: x\n### Findings\nnone\nDOMAIN_REVIEW_COMPLETE",
            "gate_attempts": 1,
            "domain_group": {"domain": "x"}
        }),
    );
    let report = flagged["domain_report"]
        .as_str()
        .unwrap_or_else(|| panic!("{flagged}"));
    let state = json!({
        "changed_files": ["a.go"],
        "domain_reports": [report, "clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": "[]",
        "anchor_checked": true
    });
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_ne!(verdict["verdict"], "MERGE-READY", "{verdict}");
    assert!(
        verdict.to_string().contains("1 of 2 domain review lane(s)"),
        "{verdict}"
    );
}

/// A gate that never ran (state still at its seeded false) or crashed is a
/// pipeline fault, never an unchecked pass; an unanchored critical is listed
/// under "Not anchored in the diff" and still counts and blocks.
#[test]
fn anchor_gate_faults_and_unanchored_findings_reach_the_verdict() {
    if !python_available() {
        return;
    }
    let base = json!({
        "changed_files": ["a.go"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [finding("f1", "🟢 SUGGESTION", "a.go", "1")],
        "verifier_output": "[]"
    });
    let mut state = base.clone();
    state["anchor_checked"] = json!(false);
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .contains("pipeline fault(s) recorded"),
        "{verdict}"
    );
    let nowhere = json!({"project_dir": "/nonexistent/checkout", "findings": []});
    let empty = run_script("code-reviewer/scripts/anchor_gate.py", &nowhere);
    assert_eq!(
        empty,
        json!({"findings": [], "unanchored": [], "anchor_checked": true, "anchor_error": ""}),
        "no findings: an empty result without running git"
    );
    let crashed = run_script(
        "code-reviewer/scripts/anchor_gate.py",
        &json!({
            "project_dir": "/nonexistent/checkout",
            "findings": [finding("f1", "🟢 SUGGESTION", "a.go", "1")]
        }),
    );
    assert!(
        crashed["anchor_error"]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: anchor check failed"),
        "{crashed}"
    );
    let mut state = base.clone();
    state["anchor_checked"] = json!(true);
    state["anchor_error"] = crashed["anchor_error"].clone();
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");

    let mut state = base;
    state["anchor_checked"] = json!(true);
    let reason = "lines 45-50 are outside internal/plan.go (38 lines)";
    state["findings"] = json!([{
        "id": "f9", "severity": "🔴 CRITICAL", "marker": "", "title": "store.SetEndDate is unsafe",
        "file": "internal/plan.go", "lines": "45-50", "anchor_note": reason,
        "block": format!("#### store.SetEndDate is unsafe\n- *(not anchored in the diff: {reason})*")
    }]);
    state["unanchored"] = json!([{
        "id": "f9", "severity": "🔴 CRITICAL", "title": "store.SetEndDate is unsafe",
        "file": "internal/plan.go", "lines": "45-50", "reason": reason
    }]);
    state["verifier_output"] = json!("[]");
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert_eq!(verdict["counts"]["🔴"], 1, "{verdict}");
    let section = report
        .split("## Not anchored in the diff")
        .nth(1)
        .unwrap_or_else(|| panic!("{report}"));
    assert!(
        section.contains("store.SetEndDate is unsafe") && section.contains("38 lines"),
        "{report}"
    );
    assert!(report.contains("found 1 critical"), "{report}");
    assert_eq!(
        code_review_row(&gauntlet),
        "| code-review | BLOCKED | 1 🔴 finding(s) |",
        "{gauntlet}"
    );
}

/// The #1001 round end to end: a stale clone of the same repository sits in
/// the engine's cwd under the repository name, a reviewer reads a relative
/// path, the synthesis invents a range past the end of a file. The read is
/// redirected; the fabricated finding goes to verification with its anchor
/// note and is dropped only by the verifier's refutation. When the verifier
/// dies instead, nothing is dropped and every critical still blocks.
#[test]
fn regression_pr_1001_shape_drops_fabrications_only_by_refutation() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let shadow = pr.root.join("billing");
    git(
        &pr.root,
        &[
            "clone",
            "-q",
            pr.repo.to_str().unwrap(),
            shadow.to_str().unwrap(),
        ],
    );
    git(&shadow, &["checkout", "-q", &pr.base]);
    git(
        &pr.repo,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:docker/billing.git",
        ],
    );
    git(
        &shadow,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/docker/billing",
        ],
    );
    let run = review_run(&pr.repo);
    let cache = pr.root.join("cache");
    let out = run_tool(
        "fs_read.sh",
        &pr.root,
        &[("path", "billing/internal/plan.go")],
        &run,
        &cache,
    );
    assert!(
        !out.contains("1: line 1") && out.contains("did you mean"),
        "the relative path #1001 used must resolve in the checkout, never the stale clone: {out}"
    );
    let stale = shadow.join("internal/plan.go");
    let out = run_tool(
        "fs_read.sh",
        &pr.root,
        &[("path", &stale.to_string_lossy())],
        &run,
        &cache,
    );
    assert!(
        out.contains("Refused:") && out.contains("pr-review-billing-1001/internal/plan.go"),
        "a read in the stale clone must be redirected to the review checkout: {out}"
    );
    let out = run_tool(
        "fs_read.sh",
        &pr.root,
        &[("path", "internal/plan.go")],
        &run,
        &cache,
    );
    assert!(
        out.contains("changed 5") && out.contains("38: line 38"),
        "a relative read must see the PR head: {out}"
    );

    let mut state = facts(&pr);
    state["findings"] = json!([
        finding("fabricated", "🔴 CRITICAL", "internal/plan.go", "45-50"),
        finding(
            "generated",
            "🔴 CRITICAL",
            "gen/go/admin/v1/service.pb.go",
            "1"
        ),
        finding("real", "🔴 CRITICAL", "internal/plan.go", "5")
    ]);
    let anchored = run_script("code-reviewer/scripts/anchor_gate.py", &state);
    for key in ["findings", "unanchored", "anchor_checked", "anchor_error"] {
        state[key] = anchored[key].clone();
    }
    assert_eq!(state["findings"].as_array().unwrap().len(), 3, "{state}");
    assert_eq!(state["unanchored"].as_array().unwrap().len(), 2, "{state}");
    state["domain_reports"] = json!(["clean report. DOMAIN_REVIEW_COMPLETE"]);
    let mut refuted = state.clone();
    refuted["verifier_output"] = json!(
        r#"[{"id":"fabricated","verdict":"FALSE","evidence":"","note":"the file has 38 lines"},{"id":"generated","verdict":"FALSE","evidence":"","note":"generated output"},{"id":"real","verdict":"VERIFIED","evidence":"line 5","note":""}]"#
    );
    let (verdict, report, gauntlet) = review_round(refuted);
    assert_eq!(verdict["counts"]["🔴"], 1, "{verdict}");
    assert_eq!(verdict["dropped_count"], 2, "{verdict}");
    assert!(report.contains("## Not anchored in the diff"), "{report}");
    assert!(report.contains("## Generated, not reviewed"), "{report}");
    assert_eq!(
        code_review_row(&gauntlet),
        "| code-review | BLOCKED | 1 🔴 finding(s) |",
        "{gauntlet}"
    );
    state["verifier_output"] = json!("Agent node failed: verification could not be completed");
    let (verdict, _, gauntlet) = review_round(state);
    assert_eq!(verdict["counts"]["🔴"], 3, "{verdict}");
    assert_eq!(gauntlet["gauntlet_verdict"], "BLOCKED", "{gauntlet}");
    assert_eq!(
        gauntlet["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: code-review",
        "{gauntlet}"
    );
}

/// The synthesis keeps prior-art notes as context and anchors consumer
/// findings at the changed line; the reviewers anchor and read the checkout.
#[test]
fn synthesis_and_reviewer_wording_is_in_place() {
    let read = |rel: &str| fs::read_to_string(manifest().join("assets/agents").join(rel)).unwrap();
    let graph = read("code-reviewer/graph.yaml");
    for needle in [
        "**Prior-art and incident notes are context, not requirements.**",
        "An incident id that appears nowhere in the diff is context only.",
        "ANCHORED AT THE CHANGED LINE IN THIS",
        "naming\n          the consuming repo + file:line as evidence",
        "**Anchor every finding you can in the diff.**",
        "about code outside the diff (a caller or consumer the change breaks",
        "it never drops one.",
        "next: anchor_gate",
        "script: scripts/anchor_gate.py",
    ] {
        assert!(
            graph.contains(needle),
            "code-reviewer graph.yaml lacks {needle:?}"
        );
    }
    for rel in ["domain-reviewer/config.yaml", "file-reviewer/config.yaml"] {
        let text = read(rel).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "**Anchor every finding you can in the diff.**",
            "A caller, consumer or unchanged twin outside the diff, in this repository or another, is anchored at the changed line with the external location (repo + path:line) cited as evidence.",
            "or lines within 3 of it",
            "a script notes that it does not anchor, and never drops it.",
            "**Read the checkout under review.**",
        ] {
            assert!(text.contains(needle), "{rel} lacks {needle:?}");
        }
    }
    let security = read("security-reviewer/instructions.md");
    assert!(security.contains("**Read the checkout under review.**"));
    let gate =
        fs::read_to_string(manifest().join("assets/agents/code-reviewer/scripts/anchor_gate.py"))
            .unwrap();
    assert!(
        gate.contains("\nADJACENT = 3\n"),
        "the adjacency the wording names"
    );
    assert!(gate.contains("not within {ADJACENT} lines of a change"));
    assert!(graph.contains("within 3 lines of a changed hunk"));
    let readme = read("code-reviewer/README.md");
    assert!(readme.contains("The `probe` lane is not grounded"));
    let domain_readme = read("domain-reviewer/README.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(domain_readme.contains("notes that it does not anchor and never drops it"));
}

/// A repository whose head renames-and-edits a file, adds files whose names
/// git would quote or tab-terminate (a space, a quote, non-ASCII), and deletes
/// lines from another file.
fn awkward_repo() -> (TempDir, PathBuf, String) {
    let dir = temp_dir("awkward");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join("src/old_name.go"), &numbered(20, None));
    write(&repo.join("src/del.go"), &numbered(20, None));
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["mv", "src/old_name.go", "src/new_name.go"]);
    write(&repo.join("src/new_name.go"), &numbered(20, Some(10)));
    let kept: String = numbered(20, None)
        .lines()
        .enumerate()
        .filter(|(i, _)| !(11..15).contains(i))
        .map(|(_, l)| format!("{l}\n"))
        .collect();
    write(&repo.join("src/del.go"), &kept);
    write(&repo.join("src/with space.go"), &numbered(5, None));
    write(&repo.join("src/na\u{ef}ve.go"), &numbered(5, None));
    if cfg!(unix) {
        write(&repo.join("src/qu\"ote.go"), &numbered(5, None));
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "head"]);
    (dir, repo, base)
}

/// Renamed-and-edited, spaced, quoted and non-ASCII paths anchor on their
/// changed lines; deleted lines anchor by their old-side numbers; several
/// ranges anchor when one does; an absolute path outside the checkout is
/// dropped as such, even when its tail matches a changed file.
#[test]
fn anchor_gate_reads_renames_and_awkward_paths() {
    if !python_available() || !tools_available() {
        return;
    }
    let (_dir, repo, base) = awkward_repo();
    let mut state = run_script(
        "code-reviewer/scripts/facts.py",
        &json!({"project_dir_in": s(&repo), "diff_spec": base}),
    );
    let changed: Vec<&str> = state["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    for path in ["src/new_name.go", "src/with space.go", "src/na\u{ef}ve.go"] {
        assert!(
            changed.contains(&path),
            "{path} must be a verbatim changed path: {changed:?}"
        );
    }
    let mut findings = vec![
        finding("rename", "🔴 CRITICAL", "src/new_name.go", "10"),
        finding("space", "🔴 CRITICAL", "src/with space.go", "3"),
        finding("non-ascii", "🔴 CRITICAL", "src/na\u{ef}ve.go", "3"),
        finding("deleted-side", "🔴 CRITICAL", "src/del.go", "13-14"),
        finding("multi-range", "🟡 WARNING", "src/del.go", "1, 11"),
        finding(
            "outside",
            "🔴 CRITICAL",
            &s(&env::temp_dir().join("elsewhere/src/del.go")),
            "12",
        ),
    ];
    if cfg!(unix) {
        findings.push(finding("quote", "🔴 CRITICAL", "src/qu\"ote.go", "2"));
    }
    state["findings"] = json!(findings);
    state["diff_spec"] = json!(base);
    let out = run_script("code-reviewer/scripts/anchor_gate.py", &state);
    let kept: Vec<&str> = out["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    let mut expected = vec![
        "rename",
        "space",
        "non-ascii",
        "deleted-side",
        "multi-range",
        "outside",
    ];
    if cfg!(unix) {
        expected.push("quote");
    }
    assert_eq!(kept, expected, "{out}");
    assert!(
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f.get("anchor_note").is_some())
            .map(|f| f["id"].as_str().unwrap())
            .eq(["outside"]),
        "only the finding outside the checkout carries an anchor note: {out}"
    );
    let dropped = &out["unanchored"][0];
    assert_eq!(dropped["id"], "outside", "{out}");
    assert!(
        dropped["reason"]
            .as_str()
            .unwrap()
            .contains("cites a file outside the review checkout"),
        "{out}"
    );
}

/// A diff that edits .gitattributes cannot hide files behind linguist marks,
/// and a file that gains the generated header in this diff is still reviewed;
/// both say so. `gen/` alone is not a generated shape.
#[test]
fn generated_marks_cannot_launder_a_change() {
    if !python_available() || !tools_available() {
        return;
    }
    let dir = temp_dir("launder");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join("src/auth.go"), "package auth\n");
    write(&repo.join("README.md"), "x\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    write(
        &repo.join(".gitattributes"),
        "src/*.go linguist-generated\n",
    );
    write(
        &repo.join("src/auth.go"),
        "// Code generated by hand. DO NOT EDIT.\npackage auth // BYPASS\n",
    );
    write(&repo.join("tools/gen/main.go"), "package main\n");
    write(
        &repo.join("src/note.go"),
        "package note\n// see Code generated by x. DO NOT EDIT. in the docs\n",
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "head"]);
    let f = run_script(
        "code-reviewer/scripts/facts.py",
        &json!({"project_dir_in": s(&repo), "diff_spec": base}),
    );
    assert_eq!(f["generated_files"], json!([]), "{f}");
    for path in ["src/auth.go", "tools/gen/main.go", "src/note.go"] {
        assert!(
            f["changed_files"]
                .as_array()
                .unwrap()
                .contains(&json!(path)),
            "{path} must be reviewed: {f}"
        );
    }
    let notes = f["generated_notes"].to_string();
    assert!(notes.contains("changes .gitattributes"), "{f}");
    assert!(
        notes.contains("src/auth.go gained a generated-code header"),
        "{f}"
    );
    let mut state = f.clone();
    state["domain_reports"] = json!(["clean report. DOMAIN_REVIEW_COMPLETE"]);
    state["findings"] = json!([]);
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict["attention"]
            .to_string()
            .contains("gained a generated-code header"),
        "{verdict}"
    );
}

/// A diff of generated files only is NEEDS-HUMAN with the files listed, never
/// a clean verdict over nothing reviewed: the gauntlet blocks the lane as a
/// review of nothing, which is not a fault, so it is not re-run.
#[test]
fn a_generated_only_diff_is_never_a_silent_pass() {
    if !python_available() {
        return;
    }
    let state = json!({
        "changed_files": [],
        "generated_files": ["gen/go/v1/service.pb.go"],
        "domain_reports": [],
        "findings": []
    });
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .starts_with("nothing reviewed: 1 generated file(s) changed, none reviewed"),
        "{verdict}"
    );
    assert!(!report.contains("No changes to review."), "{report}");
    assert!(
        report.contains("## Generated, not reviewed") && report.contains("gen/go/v1/service.pb.go"),
        "{report}"
    );
    nothing_reviewed_blocks(&report, &gauntlet);
}

/// The gauntlet blocks a code-review lane that reviewed nothing with a plain
/// blocker, and retry_gate does not spend a re-run on it.
fn nothing_reviewed_blocks(report: &str, gauntlet: &Value) {
    assert!(
        code_review_row(gauntlet).starts_with("| code-review | BLOCKED | nothing reviewed: "),
        "{gauntlet}"
    );
    assert_eq!(gauntlet["gauntlet_verdict"], "BLOCKED", "{gauntlet}");
    assert!(
        !gauntlet["gauntlet_incomplete_line"]
            .as_str()
            .unwrap_or_default()
            .contains("code-review"),
        "{gauntlet}"
    );
    let retry = run_script(
        "review-gauntlet/scripts/retry_gate.py",
        &json!({
            "code_review_items": [{"lane": "code-review"}],
            "code_review_results": [report],
            "gauntlet_started_at": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }),
    );
    assert_eq!(retry["retry_lanes"], json!([]), "{retry}");
    assert_eq!(retry["review_incomplete"], json!([]), "{retry}");
}

/// A diff that resolves to no changed files is a pipeline fault naming the
/// diff: facts jumps straight to the verdict, the report is a full
/// NEEDS-HUMAN report and the gauntlet blocks the lane as degraded.
#[test]
fn an_empty_diff_is_a_pipeline_fault_never_a_silent_pass() {
    if !python_available() || !tools_available() {
        return;
    }
    let dir = temp_dir("empty-diff");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join("src/lib.rs"), "// base\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let mut state = json!({
        "project_dir_in": s(&repo),
        "diff_spec": "worktree",
        "changed_files": [],
        "generated_files": [],
        "domain_reports": [],
        "findings": []
    });
    let f = run_script("code-reviewer/scripts/facts.py", &state);
    let fault =
        "PIPELINE-FAULT: the diff worktree resolved to no changed files; the review did not run";
    assert_eq!(f["facts_fault"], fault, "{f}");
    assert_eq!(f["_next"], "verdict", "{f}");
    merge_into(&mut state, &f);
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .starts_with("pipeline fault(s) recorded"),
        "{verdict}"
    );
    assert_eq!(verdict["attention"][0], fault, "{verdict}");
    assert!(report.contains(&format!("- {fault}")), "{report}");
    assert!(!report.contains("No changes to review."), "{report}");
    assert!(
        code_review_row(&gauntlet)
            .starts_with("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane"),
        "{gauntlet}"
    );
    assert_eq!(gauntlet["gauntlet_verdict"], "BLOCKED", "{gauntlet}");
}

/// A diff git cannot resolve carries git's own error in the fault, since
/// facts_note never reaches the report on the fault path.
#[test]
fn a_diff_git_cannot_resolve_names_the_git_error_in_the_fault() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let mut state = json!({
        "project_dir_in": s(&pr.repo),
        "diff_spec": "nosuchrev",
        "domain_reports": [],
        "findings": []
    });
    let f = run_script("code-reviewer/scripts/facts.py", &state);
    let fault = f["facts_fault"].as_str().unwrap_or_default();
    assert!(
        fault.starts_with(
            "PIPELINE-FAULT: the diff nosuchrev resolved to no changed files \
             (diff resolution failed for spec 'nosuchrev': fatal:"
        ) && fault.ends_with("); the review did not run"),
        "{f}"
    );
    assert!(fault.len() < 320, "the git error is bounded: {fault}");
    merge_into(&mut state, &f);
    let (_, report, _) = review_round(state);
    assert!(report.contains(&format!("- {fault}")), "{report}");
}

fn lane_prompt(spec: &str, files: Value) -> String {
    format!("Review the changes.\n\nResolved diff: {spec}\nChanged files (first 200): {files}\n")
}

/// A caller file list is cross-checked only against the diff the caller
/// named: without a `Resolved diff:` line, or with a list that is not a
/// one-line JSON array, facts notes why and does not fault.
#[test]
fn a_caller_file_list_is_checked_only_with_its_resolved_diff() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let facts_for = |prompt: &str| {
        run_script(
            "code-reviewer/scripts/facts.py",
            &json!({"project_dir_in": s(&pr.repo), "diff_spec": pr.base, "initial_prompt": prompt}),
        )
    };
    for (prompt, note) in [
        (
            "Review.\n\nChanged files (first 200): [\"internal/gone.go\"]\n".to_string(),
            "caller file list not cross-checked: no Resolved diff line",
        ),
        (
            format!(
                "Review.\n\nResolved diff: {}\nChanged files (first 200): [\"internal/gone.go\",\n",
                pr.base
            ),
            "caller file list not cross-checked: its Changed files line is not a one-line JSON list",
        ),
    ] {
        let f = facts_for(&prompt);
        assert!(
            f.get("facts_fault").is_none() && f.get("_next").is_none(),
            "{f}"
        );
        assert_eq!(f["changed_files"], json!(["internal/plan.go"]), "{f}");
        assert!(
            f["facts_note"].as_str().unwrap_or_default().contains(note),
            "{prompt:?}: {f}"
        );
    }
}

/// The caller's resolved file list is checked against the review's own
/// resolution. A caller file the review does not cover, as a reviewed or a
/// generated file, is a pipeline fault naming both lists, also when the
/// review resolved nothing, and the gauntlet blocks the lane as degraded.
/// The caller's resolved diff wins over the spec the parse step extracted.
#[test]
fn a_caller_file_list_the_review_does_not_cover_is_a_pipeline_fault() {
    if !python_available() || !tools_available() {
        return;
    }
    let pr = pr_repo();
    let facts_for = |prompt: String| {
        run_script(
            "code-reviewer/scripts/facts.py",
            &json!({"project_dir_in": s(&pr.repo), "diff_spec": "worktree", "initial_prompt": prompt}),
        )
    };

    let covered = facts_for(lane_prompt(
        &pr.base,
        json!(["internal/plan.go", "api/client.ts"]),
    ));
    assert_eq!(
        covered["changed_files"],
        json!(["internal/plan.go"]),
        "{covered}"
    );
    assert!(
        covered.get("facts_fault").is_none() && covered.get("_next").is_none(),
        "{covered}"
    );

    let extra = facts_for(lane_prompt(
        &pr.base,
        json!(["internal/plan.go", "internal/gone.go"]),
    ));
    let fault = extra["facts_fault"].as_str().unwrap_or_default();
    assert!(
        fault.starts_with(&format!(
            "PIPELINE-FAULT: caller resolved {} to 2 changed file(s)",
            pr.base
        )) && fault.contains(&format!("; this review resolved {} to ", pr.base))
            && fault.contains("not covered here: internal/gone.go;")
            && fault.contains("internal/plan.go")
            && fault.ends_with("the review did not run"),
        "{extra}"
    );
    assert_eq!(extra["_next"], "verdict", "{extra}");
    assert_eq!(extra["changed_files"], json!([]), "{extra}");
    let mut state = json!({"domain_reports": [], "findings": []});
    merge_into(&mut state, &extra);
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(report.contains(&format!("- {fault}")), "{report}");
    assert!(
        code_review_row(&gauntlet)
            .starts_with("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane"),
        "{gauntlet}"
    );
    assert_eq!(gauntlet["gauntlet_verdict"], "BLOCKED", "{gauntlet}");

    let nothing = facts_for(lane_prompt("worktree", json!(["internal/plan.go"])));
    let fault = nothing["facts_fault"].as_str().unwrap_or_default();
    assert!(
        fault.starts_with(
            "PIPELINE-FAULT: caller resolved worktree to 1 changed file(s) (internal/plan.go); \
             this review resolved worktree to 0 (none);"
        ),
        "{nothing}"
    );
    assert_eq!(nothing["_next"], "verdict", "{nothing}");
}

/// A binary file in the caller's list is covered: the review skips it but it
/// is part of the diff. A diff of binary files only skips the review and is
/// NEEDS-HUMAN, neither a pass nor an empty-diff fault: the report lists the
/// binary files and the gauntlet blocks the lane as a review of nothing.
#[test]
fn binary_files_are_covered_and_a_binary_only_diff_needs_a_human() {
    if !python_available() || !tools_available() {
        return;
    }
    let dir = temp_dir("binary-diff");
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join("src/lib.rs"), "// base\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(
        repo.join("logo.png"),
        [0x89u8, b'P', b'N', b'G', 0, 0, 1, 2],
    )
    .unwrap();
    write(&repo.join("src/lib.rs"), "// changed\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "mixed"]);
    let mid = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(
        repo.join("logo.png"),
        [0x89u8, b'P', b'N', b'G', 0, 0, 3, 4],
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "binary"]);

    let mixed = run_script(
        "code-reviewer/scripts/facts.py",
        &json!({
            "project_dir_in": s(&repo),
            "initial_prompt": lane_prompt(&format!("{base}..{mid}"), json!(["logo.png", "src/lib.rs"]))
        }),
    );
    assert!(
        mixed.get("facts_fault").is_none() && mixed.get("_next").is_none(),
        "{mixed}"
    );
    assert_eq!(mixed["changed_files"], json!(["src/lib.rs"]), "{mixed}");

    let mut state = json!({
        "project_dir_in": s(&repo),
        "diff_spec": "worktree",
        "initial_prompt": lane_prompt(&mid, json!(["logo.png"])),
        "changed_files": [],
        "generated_files": [],
        "domain_reports": [],
        "findings": []
    });
    let f = run_script("code-reviewer/scripts/facts.py", &state);
    assert!(f.get("facts_fault").is_none(), "{f}");
    assert_eq!(f["binary_files"], json!(["logo.png"]), "{f}");
    assert_eq!(f["changed_files"], json!([]), "{f}");
    assert_eq!(f["_next"], "verdict", "{f}");
    merge_into(&mut state, &f);
    let (verdict, report, gauntlet) = review_round(state);
    assert_eq!(verdict["verdict"], "NEEDS-HUMAN", "{verdict}");
    assert!(
        verdict["reason"]
            .as_str()
            .unwrap()
            .starts_with("nothing reviewed: 1 binary file(s) changed, none reviewed"),
        "{verdict}"
    );
    assert!(!report.contains("PIPELINE-FAULT"), "{report}");
    assert!(
        report.contains("## Binary, not reviewed\n\n- `logo.png`"),
        "{report}"
    );
    nothing_reviewed_blocks(&report, &gauntlet);
}

/// The code-review lane prompt carries the gauntlet's resolved diff and file
/// list on fixed lines, and code-reviewer's facts stage reads them back as a
/// covered set, renamed paths and paths git quotes included.
#[test]
fn the_code_review_lane_hands_its_resolved_file_list_to_facts() {
    if !python_available() || !tools_available() {
        return;
    }
    let (_dir, repo, base) = awkward_repo();
    let signals = run_script(
        "review-gauntlet/scripts/signals.py",
        &json!({"project_dir": s(&repo), "diff_spec": base}),
    );
    assert!(
        signals["changed_files"].as_array().unwrap().len() >= 4,
        "{signals}"
    );
    let doc = agent_doc("review-gauntlet/graph.yaml");
    let template = doc["nodes"]["run_code_review"]["prompt"].as_str().unwrap();
    for line in [
        "Resolved diff: {{diff_spec_resolved}}",
        "Changed files (first 200): {{changed_files}}",
    ] {
        assert!(
            template.lines().any(|l| l.trim() == line),
            "the lane prompt lacks `{line}`: {template}"
        );
    }
    let prompt = template
        .replace(
            "{{diff_spec_resolved}}",
            signals["diff_spec_resolved"].as_str().unwrap(),
        )
        .replace("{{changed_files}}", &signals["changed_files"].to_string());
    let f = run_script(
        "code-reviewer/scripts/facts.py",
        &json!({"project_dir_in": s(&repo), "diff_spec": "worktree", "initial_prompt": prompt}),
    );
    assert!(f.get("facts_fault").is_none(), "{f}");
    assert!(
        f["changed_files"]
            .as_array()
            .unwrap()
            .contains(&json!("src/new_name.go")),
        "{f}"
    );
}

/// The scripts read their UTF-8 state and write their reports in UTF-8
/// whatever the platform's default encoding: on Windows it is cp1252, which
/// turned every "🔴 CRITICAL" into mojibake classed as a suggestion. A C
/// locale with UTF-8 mode off gives the same non-UTF-8 default here.
#[test]
fn review_scripts_are_utf8_under_a_non_utf8_platform_encoding() {
    if !python_available() {
        return;
    }
    let hostile = [("LC_ALL", "C"), ("LANG", "C"), ("PYTHONCOERCECLOCALE", "0")];
    let mut state = json!({
        "changed_files": ["src/na\u{ef}ve.go"],
        "domain_reports": ["clean report \u{201c}quoted\u{201d}. DOMAIN_REVIEW_COMPLETE"],
        "findings": [{
            "id": "f1", "severity": "🔴 CRITICAL", "marker": "", "file": "src/na\u{ef}ve.go",
            "lines": "5", "title": "guard removed \u{2014} na\u{ef}ve", "block": "#### guard removed 🔴"
        }],
        "verifier_output": "[{\"id\":\"f1\",\"verdict\":\"VERIFIED\",\"evidence\":\"line 5 \u{201c}x\u{201d}\",\"note\":\"\"}]",
        "walkthrough": "Removes a guard \u{2014} na\u{ef}vely."
    });
    let verdict =
        run_script_env("code-reviewer/scripts/verdict.py", &state, &hostile)["verdict_out"].clone();
    assert_eq!(verdict["counts"]["🔴"], 1, "{verdict}");
    assert_eq!(
        verdict["findings_final"][0]["severity"], "🔴 CRITICAL",
        "{verdict}"
    );
    state["verdict_out"] = verdict;
    let report =
        run_script_env("code-reviewer/scripts/render.py", &state, &hostile)["final_report"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(
        report.contains("found 1 critical") && report.contains("na\u{ef}vely"),
        "{report}"
    );
    let gauntlet = run_script_env(
        "review-gauntlet/scripts/verdict_gate.py",
        &json!({
            "code_review_results": [report],
            "adversary_results": [],
            "security_results": [],
            "probe_results": []
        }),
        &hostile,
    );
    assert!(
        gauntlet["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("code-review: 1 🔴 CRITICAL finding(s)"),
        "{gauntlet}"
    );
    let fv = run_script_env(
        "finding-verifier/scripts/verdict_gate.py",
        &json!({
            "finding": {"id": "f1", "severity": "🔴 CRITICAL", "path": "src/na\u{ef}ve.go"},
            "verdict": "{\"verdict\": \"VERIFIED\", \"evidence\": \"line 5 \u{201c}x\u{201d}\", \"note\": \"\"}"
        }),
        &hostile,
    );
    assert_eq!(fv["verdict"]["verdict"], "VERIFIED", "{fv}");
    assert_eq!(
        fv["verdict"]["evidence"], "line 5 \u{201c}x\u{201d}",
        "{fv}"
    );
}

/// A git that, like native git.exe under Git Bash, receives an absolute MSYS
/// path argument unconverted when it holds a quote, and so cannot use it.
/// The guard must still ground a checkout whose path holds a quote, which it
/// does by never passing a path to git as an argument.
#[cfg(unix)]
#[test]
fn the_guard_never_passes_a_checkout_path_to_git() {
    if !tools_available() {
        return;
    }
    let c = clones_in("root's quote");
    let shim_dir = temp_dir("git-shim");
    let real_git = which::which("git").unwrap();
    let shim = shim_dir.0.join("git");
    fs::write(
        &shim,
        format!(
            "#!/usr/bin/env bash\nfor a in \"$@\"; do\n  case \"$a\" in\n    /*\\'*) echo \"fatal: cannot change to '$a': No such file or directory\" >&2; exit 128 ;;\n  esac\ndone\nexec '{}' \"$@\"\n",
            real_git.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let mut run = review_run(&c.review);
    run.vars.push((
        "PATH",
        format!("{}:{}", s(&shim_dir.0), env::var("PATH").unwrap()),
    ));
    let cache = c.root.join("cache");
    let out = run_tool(
        "fs_cat.sh",
        &c.root,
        &[("path", "internal/plan.go")],
        &run,
        &cache,
    );
    assert!(
        out.contains("// HEAD"),
        "a quoted checkout path must still be grounded: {out}"
    );
    let stale = s(&c.shadow.join("internal/plan.go"));
    let out = run_tool("fs_cat.sh", &c.root, &[("path", &stale)], &run, &cache);
    assert_refused(
        &out,
        "review/internal/plan.go",
        "shadow clone under a quoted root",
    );
    let helper =
        fs::read_to_string(manifest().join("assets/functions/utils/review-paths.sh")).unwrap();
    assert!(
        !helper.contains("git -C"),
        "every git call goes through _review_git"
    );
}

/// A severity with no icon keeps the level its text states (the field, else
/// the block's Severity line); one that states no level at all is held at
/// the most severe level with a note, never silently read as a suggestion.
#[test]
fn a_severity_without_an_icon_keeps_its_stated_level() {
    if !python_available() {
        return;
    }
    let cases = [
        ("caps", "CRITICAL", "#### caps", "🔴"),
        ("lower", "high", "#### lower", "🔴"),
        ("warn", "Warning", "#### warn", "🟡"),
        ("nit", "nit", "#### nit", "💡"),
        ("minor", "minor", "#### minor", "🟢"),
        ("negated", "non-blocking suggestion", "#### negated", "🟢"),
        ("two-levels", "low/high", "#### two-levels", "🔴"),
        ("high-level", "high-level nit", "#### high-level", "💡"),
        (
            "from-block",
            "",
            "#### from-block\n- **Severity**: 🔴 CRITICAL",
            "🔴",
        ),
        ("unreadable", "???", "#### unreadable", "🔴"),
    ];
    let findings: Vec<Value> = cases
        .iter()
        .map(|(id, sev, block, _)| {
            json!({"id": id, "severity": sev, "marker": "", "file": "a.go",
                   "lines": "1", "title": id, "block": block})
        })
        .collect();
    let verified: Vec<Value> = cases
        .iter()
        .map(|(id, ..)| json!({"id": id, "verdict": "VERIFIED", "evidence": "line 1", "note": ""}))
        .collect();
    let state = json!({
        "changed_files": ["a.go"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": findings,
        "verifier_output": Value::Array(verified).to_string(),
    });
    let verdict = run_script("code-reviewer/scripts/verdict.py", &state)["verdict_out"].clone();
    let finals = verdict["findings_final"].as_array().unwrap();
    for (id, _, _, icon) in cases {
        let f = finals
            .iter()
            .find(|f| f["id"] == id)
            .unwrap_or_else(|| panic!("{id} must not be dropped: {verdict}"));
        assert_eq!(f["icon"], icon, "{id}: {verdict}");
    }
    let held = finals.iter().find(|f| f["id"] == "unreadable").unwrap();
    assert!(
        held["block"]
            .as_str()
            .unwrap()
            .contains("severity unreadable"),
        "{verdict}"
    );
}

fn adversary_blockers(report: &str) -> Vec<String> {
    let gauntlet = run_script(
        "review-gauntlet/scripts/verdict_gate.py",
        &json!({
            "code_review_results": [],
            "adversary_results": [report],
            "security_results": [],
            "probe_results": []
        }),
    );
    gauntlet["gauntlet_report"]
        .as_str()
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("- adversary: DIVERGES -- "))
        .map(words)
        .collect()
}

/// Words separated by single spaces; every character Python's
/// `str.splitlines()` treats as a line boundary counts as a separator.
fn words(text: &str) -> String {
    text.chars()
        .map(|c| {
            if "\n\r\u{b}\u{c}\u{1c}\u{1d}\u{1e}\u{85}\u{2028}\u{2029}".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The complaint lines adversary/scripts/verdict.py renders for `extra`.
fn render_adversary_complaints(extra: &Value) -> Vec<String> {
    let out = Command::new("python3")
        .args([
            "-c",
            "import contextlib, importlib.util, io, json, sys\n\
             spec = importlib.util.spec_from_file_location('adversary_verdict', sys.argv[1])\n\
             m = importlib.util.module_from_spec(spec)\n\
             with contextlib.redirect_stdout(io.StringIO()):\n\
             \x20   spec.loader.exec_module(m)\n\
             lines = []\n\
             m.append_criterion_complaints(lines, [], json.loads(sys.argv[2]), 0)\n\
             print(json.dumps(lines))\n",
        ])
        .arg(manifest().join("assets/agents/adversary/scripts/verdict.py"))
        .arg(extra.to_string())
        .env("GRAPH_STATE", "{}")
        .env_remove("GRAPH_STATE_FILE")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Complaint fields are model text: any line-boundary character, a blank
/// line, a wrapped paragraph or a heading-like line inside one never ends or
/// splits the list, and the section after it is never read as a complaint.
/// The report is the adversary renderer's own output; its first two items are
/// the property test's minimal failing input.
#[test]
fn adversary_complaints_round_trip_multiline_fields() {
    if !python_available() {
        return;
    }
    let extra = json!([
        {"kind": "", "location": "", "violation": "", "fix": "\u{1c}"},
        {"kind": "", "location": "", "violation": "", "fix": ""},
        {"kind": "Interface substitution", "location": "api/h.go:20",
         "violation": "the handler returns\na map\n\nwhere the plan says a struct", "fix": "use the struct"},
        {"kind": "kind", "location": "x.py", "violation": "a\u{2028}b\u{85}c", "fix": "f"},
        {"kind": "kind", "location": "y.py", "violation": "wrong shape\n\nExpected:\n  a struct",
         "fix": "see above"},
    ]);
    let lines = render_adversary_complaints(&extra);
    assert_eq!(lines.len(), 5, "{lines:?}");
    let report = format!(
        "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: 0/1 met, 0 partial, 1 unmet/diverged.\n\
         Complaints:\n{}\n\nVerification runs:\n- [PASS] `true` -- exit 0\n",
        lines.join("\n")
    );
    let want: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let body = l.split_once(". ").unwrap().1;
            format!("complaint {}: {}", i + 1, words(body))
        })
        .collect();
    assert_eq!(adversary_blockers(&report), want, "{report:?}");

    // Past the per-blocker cap, the overflow line keeps every complaint head.
    let mut many = String::from("ADVERSARIAL_REVIEW: DIVERGES\nCriteria: 0/1 met.\nComplaints:\n");
    for i in 1..=14 {
        many.push_str(&format!("{i}. head {i} {}\n", "x".repeat(130)));
    }
    let blockers = adversary_blockers(&many);
    assert_eq!(blockers.len(), 9, "{blockers:?}");
    let overflow = &blockers[8];
    for i in 9..=14 {
        assert!(
            overflow.contains(&format!("head {i} x")),
            "complaint {i} head lost: {overflow}"
        );
    }
}
