//! Pins the design-retrospective agent and its wiring into the closing steps
//! of sisyphus and architect: the agent stays read-only with its output
//! contract, both orchestrators can spawn it, and the architect's Phase F
//! numbering survives the inserted step. Both spawn templates pass the
//! advised design and the deviations recorded against it. Its read-only git
//! scan also covers the review lanes' tools, which share the `_git` helper.

use std::fs;
use std::path::Path;

const READ_ONLY_GLOBAL_TOOLS: [&str; 6] = [
    "ast_grep.sh",
    "fs_read.sh",
    "fs_cat.sh",
    "fs_grep.sh",
    "fs_glob.sh",
    "fs_ls.sh",
];

const MUTATING_GIT_VERBS: [&str; 11] = [
    "commit", "checkout", "reset", "push", "add", "rm", "stash", "apply", "merge", "rebase",
    "clean",
];

fn agent_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents")
        .join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn agent_config(name: &str) -> serde_yaml::Value {
    let rel = format!("{name}/config.yaml");
    serde_yaml::from_str(&agent_file(&rel)).unwrap_or_else(|e| panic!("parse {rel}: {e}"))
}

fn string_list(config: &serde_yaml::Value, key: &str) -> Vec<String> {
    config[key]
        .as_sequence()
        .unwrap_or_else(|| panic!("config has no {key} list"))
        .iter()
        .map(|v| v.as_str().expect("list entries are strings").to_string())
        .collect()
}

fn section<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("no {start:?} in the text"));
    let to = text[from..]
        .find(end)
        .map(|i| from + i)
        .unwrap_or_else(|| panic!("no {end:?} after {start:?}"));
    &text[from..to]
}

const SISYPHUS_RETRO: &str = "### Design retrospective (after a large body of work)";
const SISYPHUS_RETRO_END: &str = "### Continuous improvement (whetstone)";
const ARCHITECT_RETRO: &str = "2. **Run-closing design retrospective.**";
const ARCHITECT_HYGIENE: &str = "3. **Run-closing hygiene pass.**";
const ARCHITECT_ROLLUP: &str = "4. **Roll up follow-ups";
const RETRO_SPAWN: &str = "agent__spawn --agent design-retrospective";
const RETRO_SPAWN_END: &str = "--variables";

fn assert_anchors(rel: &str, anchors: &[&str]) {
    let text = agent_file(rel);
    for anchor in anchors {
        assert!(text.contains(anchor), "{rel} lost anchor {anchor:?}");
    }
}

#[test]
fn design_retrospective_agent_ships_read_only_with_explore_as_its_only_child() {
    for file in ["config.yaml", "instructions.md", "README.md", "tools.sh"] {
        assert!(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets/agents/design-retrospective")
                .join(file)
                .is_file(),
            "design-retrospective must ship {file}"
        );
    }
    let config = agent_config("design-retrospective");
    let variables: Vec<&str> = config["variables"]
        .as_sequence()
        .expect("config has a variables list")
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(
        variables.contains(&"project_dir"),
        "design-retrospective must declare project_dir, got {variables:?}"
    );
    let grounding = config["variables"]
        .as_sequence()
        .expect("config has a variables list")
        .iter()
        .find(|v| v["name"].as_str() == Some("review_grounding"))
        .expect("design-retrospective must declare review_grounding, like every review lane");
    assert_eq!(
        grounding["default"].as_str(),
        Some("1"),
        "review_grounding defaults to on"
    );
    assert!(
        !variables.contains(&"auto_confirm"),
        "design-retrospective runs no confirmable commands and must not declare auto_confirm"
    );
    let tools = string_list(&config, "global_tools");
    for tool in &tools {
        assert!(
            READ_ONLY_GLOBAL_TOOLS.contains(&tool.as_str()),
            "design-retrospective is read-only; global tool {tool} is not in the read-only \
             allowlist {READ_ONLY_GLOBAL_TOOLS:?}"
        );
    }
    assert_eq!(
        string_list(&config, "spawnable_agents"),
        ["explore"],
        "design-retrospective spawns explore and nothing else"
    );
    assert!(
        string_list(&config, "enabled_skills")
            .iter()
            .any(|s| s == "codebase-design"),
        "design-retrospective must enable codebase-design for its vocabulary"
    );
}

#[test]
fn design_retrospective_prompt_carries_the_contract_and_the_core_question() {
    let text = agent_file("design-retrospective/instructions.md");
    for anchor in [
        "DESIGN_RETROSPECTIVE: REFACTORS <n>",
        "DESIGN_RETROSPECTIVE: CLEAN",
        "## Refactor items",
        "## Choices I would make again",
        "If I built this again, would I make the same choices",
        "These are examples to prompt judgement, not a checklist",
        "Never modify repository files.",
        "Never ask the user",
        "Read every changed file IN FULL",
        "follow-ups by default; it adopts only the ones it judges small and safe",
        "base SHA is diffed against the working tree, so committed and uncommitted work both show",
        "`worktree` is the uncommitted changes alone",
        "- **Tree state** (optional): `committed` or `uncommitted`",
    ] {
        assert!(
            text.contains(anchor),
            "design-retrospective/instructions.md lost anchor {anchor:?}"
        );
    }
    assert!(
        !text.contains("under its own review gates"),
        "design-retrospective/instructions.md still says the caller implements adopted items under its own review gates"
    );
    for file in ["instructions.md", "README.md", "config.yaml", "tools.sh"] {
        assert!(
            agent_file(&format!("design-retrospective/{file}")).is_ascii(),
            "design-retrospective/{file} must stay ASCII"
        );
    }
}

/// The subcommand of every `git` or `_git <dir>` invocation in `script`, bare
/// or opening a `$(` or `(` substitution: the first word after `git`, or after
/// `_git`'s directory argument, that is not an option, skipping the argument
/// `-C` or `-c` takes.
fn git_subcommands(script: &str) -> Vec<String> {
    let mut subcommands = Vec::new();
    for line in script.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let words: Vec<&str> = line.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            let skip = if *word == "git" || word.ends_with("(git") {
                0
            } else if *word == "_git" || word.ends_with("(_git") {
                1
            } else {
                continue;
            };
            let mut rest = words[i + 1..].iter().skip(skip);
            while let Some(word) = rest.next() {
                if *word == "-C" || *word == "-c" {
                    rest.next();
                } else if !word.starts_with('-') {
                    subcommands.push(word.trim_matches(['"', '\'', ')']).to_string());
                    break;
                }
            }
        }
    }
    subcommands
}

fn mutating_subcommands(script: &str) -> Vec<String> {
    git_subcommands(script)
        .into_iter()
        .filter(|s| MUTATING_GIT_VERBS.contains(&s.as_str()))
        .collect()
}

#[test]
fn design_retrospective_git_tools_run_only_read_only_subcommands() {
    let tools = agent_file("design-retrospective/tools.sh");
    for function in [
        "get_changed_files()",
        "get_diff()",
        "get_log()",
        "_instructions()",
    ] {
        assert!(
            tools.contains(function),
            "design-retrospective/tools.sh must define {function}"
        );
    }
    assert!(
        tools.contains("resolve_diff_base "),
        "design-retrospective/tools.sh must resolve --base through the shared resolve_diff_base"
    );
    let utils = agent_file(".shared/utils.sh");
    assert!(
        utils.contains("\n_git() {") && !tools.contains("\n_git() {"),
        "_git must live in .shared/utils.sh, not in design-retrospective/tools.sh"
    );
    let tool_subcommands = git_subcommands(&tools);
    for expected in ["diff", "log", "merge-base"] {
        assert!(
            tool_subcommands.iter().any(|s| s == expected),
            "the scan of design-retrospective/tools.sh must see `{expected}`, got {tool_subcommands:?}"
        );
    }
    for (path, script) in [
        ("design-retrospective/tools.sh", tools.as_str()),
        (".shared/utils.sh", utils.as_str()),
    ] {
        assert!(
            !git_subcommands(script).is_empty(),
            "{path} should run git; found no git invocations"
        );
        let mutating = mutating_subcommands(script);
        assert!(
            mutating.is_empty(),
            "{path} must run only read-only git subcommands, got {mutating:?}"
        );
    }
}

/// The review lanes' diff tools share `_git` with design-retrospective, so
/// the same scan keeps them read-only.
#[test]
fn review_lane_git_tools_run_only_read_only_subcommands() {
    for lane in [
        "code-reviewer",
        "security-reviewer",
        "probe",
        "domain-reviewer",
    ] {
        let path = format!("{lane}/tools.sh");
        let tools = agent_file(&path);
        assert!(
            !tools.contains("\n_git() {"),
            "{path} must use the shared _git from .shared/utils.sh"
        );
        let subcommands = git_subcommands(&tools);
        assert!(
            subcommands.iter().any(|s| s == "diff"),
            "the scan of {path} must see `diff`, got {subcommands:?}"
        );
        let mutating = mutating_subcommands(&tools);
        assert!(
            mutating.is_empty(),
            "{path} must run only read-only git subcommands, got {mutating:?}"
        );
    }
}

#[test]
fn git_subcommands_reads_substitutions_and_skips_config_arguments() {
    let script = "out=$(git commit -m x)\n(git push)\ngit -c core.pager=cat stash\n\
                  git -C dir reset\nout=$(_git \"${d}\" diff --stat x --)\n_git \"$d\" push\n";
    assert_eq!(
        git_subcommands(script),
        ["commit", "push", "stash", "reset", "diff", "push"]
    );
    assert_eq!(
        mutating_subcommands("if ! out=$(_git \"$d\" diff x --); then\n  _git \"$d\" push\nfi\n"),
        ["push"],
        "a mutating `_git <dir> <subcommand>` call must be caught"
    );
}

#[test]
fn both_orchestrators_can_spawn_the_design_retrospective() {
    for orchestrator in ["sisyphus", "architect"] {
        let spawnable = string_list(&agent_config(orchestrator), "spawnable_agents");
        assert!(
            spawnable.iter().any(|s| s == "design-retrospective"),
            "{orchestrator} spawnable_agents must include design-retrospective, got {spawnable:?}"
        );
    }
}

#[test]
fn sisyphus_runs_the_retrospective_in_both_cadences_before_whetstone() {
    let text = agent_file("sisyphus/instructions.md");
    let retro = section(&text, SISYPHUS_RETRO, SISYPHUS_RETRO_END);
    assert!(
        !retro.contains("<!-- when:") && !retro.contains("<!-- end -->"),
        "the design retrospective section must sit outside every conditional block"
    );
    for anchor in [
        "\"Large\" is your judgement, not a threshold",
        "`Design retrospective:`",
        "`retro-declined: <item> -- <reason>`",
        "agent__spawn --agent design-retrospective",
        "`Design question:`",
        "Run it ONCE per run",
        "Tree state: <committed | uncommitted; get_log sees only committed work>",
    ] {
        assert!(
            retro.contains(anchor),
            "sisyphus design retrospective section lost anchor {anchor:?}"
        );
    }
    let batch = section(
        &text,
        "### Review cadence: batch (set by the parent orchestrator)",
        "<!-- end -->",
    );
    assert!(
        batch.contains("design retrospective"),
        "the batch cadence must hand the design retrospective to the parent"
    );
}

#[test]
fn architect_runs_the_retrospective_before_the_hygiene_pass() {
    let text = agent_file("architect/instructions.md");
    let retro = section(&text, ARCHITECT_RETRO, ARCHITECT_HYGIENE);
    for anchor in [
        "`TASK-NNN-run-refactor`",
        "agent__spawn --agent design-retrospective",
        "`retro-declined: <item> -- <reason>`",
        "Run it ONCE per run (per group under multi)",
        "a `retro-ran:` line already there",
    ] {
        assert!(
            retro.contains(anchor),
            "architect design retrospective step lost anchor {anchor:?}"
        );
    }
    assert!(
        text.contains(
            "`blocked_by` every other implementation task in the group; the hygiene task is"
        ) && text.contains("`blocked_by` every other task in the group, the refactor task")
            && text.contains("included unless step 2 turned it into a follow-up.")
            && !text.contains("each `blocked_by` every other task in the group"),
        "under multi the refactor task waits on the implementation tasks and the hygiene task on \
         the refactor task unless it became a follow-up, never the two on each other"
    );
    assert!(
        text.contains("`retro-declined: (g<N>) <item> -- <reason>`")
            && !text.contains("`retro-declined (g<N>):"),
        "a group's decline keeps the retro-declined: label first, the group tag after it"
    );
    let hygiene = section(&text, ARCHITECT_HYGIENE, ARCHITECT_ROLLUP);
    assert!(
        hygiene.contains("`TASK-NNN-run-refactor`"),
        "the hygiene task must also be blocked by the refactor task"
    );
    let brief = section(&text, "   ## MUST NOT DO", "   ## CONTEXT");
    assert!(
        brief.contains("Do NOT run the design retrospective"),
        "the Phase E Sisyphus brief must hand the design retrospective to the orchestrator"
    );
}

/// Each spawn template passes the advised design and the deviations recorded
/// against it, so the retrospective can tell drift from an unpassed record.
#[test]
fn both_retrospective_spawns_pass_the_advised_design_and_recorded_deviations() {
    let sisyphus = agent_file("sisyphus/instructions.md");
    let sisyphus_spawn = section(
        section(&sisyphus, SISYPHUS_RETRO, SISYPHUS_RETRO_END),
        RETRO_SPAWN,
        RETRO_SPAWN_END,
    );
    for anchor in [
        "\nAdvised design: <the advised design the coder was given, verbatim; omit when none>\n",
        "\nRecorded deviations: <the deviated from advised design -- ... lines you carried from \
         the coder's Design: block under Design decisions:, verbatim; none when there are none>\"\n",
    ] {
        assert!(
            sisyphus_spawn.contains(anchor),
            "sisyphus design-retrospective spawn lost anchor {anchor:?}"
        );
    }
    let architect = agent_file("architect/instructions.md");
    let architect_spawn = section(
        section(&architect, ARCHITECT_RETRO, ARCHITECT_HYGIENE),
        RETRO_SPAWN,
        RETRO_SPAWN_END,
    );
    for anchor in [
        "\n   Advised design: <the PLAN's ## Advised design section, verbatim; omit when the plan \
         has none\n   or its body is nothing to advise -- <reason>>\n",
        "\n   Recorded deviations: <the deviated from advised design -- ... lines from the tasks' \
         design-decision log entries, verbatim; none when they have none>\"\n",
    ] {
        assert!(
            architect_spawn.contains(anchor),
            "architect design-retrospective spawn lost anchor {anchor:?}"
        );
    }
}

/// A run that already passed review finishes with that change: refactor items
/// default to follow-ups and a blocked re-review reverts instead of looping.
#[test]
fn sisyphus_never_loops_a_passing_run_on_retrospective_items() {
    let text = agent_file("sisyphus/instructions.md");
    let retro = section(&text, SISYPHUS_RETRO, SISYPHUS_RETRO_END);
    for anchor in [
        "FOLLOW-UPS by default",
        "you judge small and safe",
        "`git add -A && git write-tree && git reset -q`",
        "ONE bounded re-review",
        "no fix rounds",
        "--no-edit` any commits it made",
        "`git add -A && git read-tree -u --reset <passing tree> && git reset -q`",
        "record the adopted items as FOLLOW-UPS",
        "`GAUNTLET_REVIEW_INCOMPLETE` line on that gauntlet counts as a block",
        "blocked and reverted, with the blockers verbatim",
    ] {
        assert!(
            retro.contains(anchor),
            "sisyphus design retrospective section lost anchor {anchor:?}"
        );
    }
    for stale in [
        "is IMPLEMENTED in this run",
        "**Size**",
        "`git rev-parse HEAD`",
    ] {
        assert!(
            !retro.contains(stale),
            "sisyphus design retrospective section still says {stale:?}"
        );
    }
}

/// The run-closing retrospective defaults items to follow-ups and gives an
/// adopted refactor task one gauntlet pass, reverted to its BASE SHA on a block.
#[test]
fn architect_never_loops_a_passing_run_on_retrospective_items() {
    let text = agent_file("architect/instructions.md");
    let retro = section(&text, ARCHITECT_RETRO, ARCHITECT_HYGIENE);
    for anchor in [
        "follow-ups by default",
        "you judge small and safe",
        "ONCE, with no fix round",
        "`git revert`",
        "recorded BASE SHA",
        "`type: followup`",
        "`TASK-NNN-run-hygiene`",
        "git write-tree",
        "git rm -r -q --cached --ignore-unmatch -- <plans rel>",
        "`GAUNTLET_REVIEW_INCOMPLETE` line on that gauntlet counts as a block",
    ] {
        assert!(
            retro.contains(anchor),
            "architect design retrospective step lost anchor {anchor:?}"
        );
    }
    let hygiene = section(&text, ARCHITECT_HYGIENE, ARCHITECT_ROLLUP);
    assert!(
        hygiene.contains("step 2 turned it into a follow-up"),
        "a refactor task reverted to a follow-up must not keep the hygiene task blocked"
    );
    assert!(
        hygiene.contains("`Design retrospective:` follow-up lines written into its `log.md`"),
        "the hygiene task's log must carry the retrospective follow-ups to the rollup"
    );
    for stale in [
        "Implement it exactly like",
        "route findings per the Phase E rules",
        "**Size**",
        "in the PLAN file next to the",
        "git diff --quiet",
    ] {
        assert!(
            !retro.contains(stale),
            "architect design retrospective step still says {stale:?}"
        );
    }
}

/// The PR body's retrospective section carries every follow-up line the step
/// wrote and a reverted refactor task, not only the items too large to adopt.
#[test]
fn architect_pr_section_lists_every_retrospective_outcome() {
    let text = agent_file("architect/instructions.md");
    let pr_section = section(
        &text,
        "a **`## Design retrospective`** section",
        "a **`## Follow-up / manual actions`** section",
    );
    for anchor in [
        "every `Design retrospective:` follow-up line",
        "a reverted refactor task's id with its gauntlet blockers",
    ] {
        assert!(
            pr_section.contains(anchor),
            "architect Design retrospective PR section lost anchor {anchor:?}"
        );
    }
    assert!(
        !pr_section.contains("deferred as"),
        "architect Design retrospective PR section still lists only deferred items"
    );
}

/// The agent README describes the same follow-ups-first rule its callers apply.
#[test]
fn design_retrospective_readme_describes_follow_ups_first() {
    let text = agent_file("design-retrospective/README.md");
    let callers = section(&text, "## When callers spawn it", "## Output contract");
    for anchor in [
        "follow-ups by default",
        "small and safe",
        "one bounded re-review",
        "reverted to the passing tree",
        "never loops a passing run",
        "spawning orchestrator's brief says the parent runs the retrospective",
    ] {
        assert!(
            callers.contains(anchor),
            "design-retrospective README lost anchor {anchor:?}"
        );
    }
    assert!(
        !callers.contains("implemented like any other task"),
        "design-retrospective README still says adopted items are implemented like any other task"
    );
    assert!(
        text.contains("items default to follow-ups; the caller adopts only small and safe ones"),
        "design-retrospective README lost anchor on the follow-up default"
    );
    assert!(
        !text.contains("implements the adopted ones itself"),
        "design-retrospective README still says the caller implements the adopted items itself"
    );
}

/// The orchestrators' READMEs and the agent's own description state the same
/// follow-ups-first rule as the prompts.
#[test]
fn retrospective_docs_describe_follow_ups_first() {
    assert_anchors(
        "architect/README.md",
        &[
            "design retrospective (items default<br/>to follow-ups; small safe ones become one<br/>refactor task)",
            "default to follow-ups, small and safe ones become one refactor task with a single review",
            "gauntlet (reverted to a follow-up if it blocks), each decline is logged with a reason",
            "Refactor items default to follow-ups; small and safe ones become one refactor task reviewed once and reverted if it blocks",
            "The PR's `## Design retrospective` section is written by hand: `collect_ledger_lines` does not",
        ],
    );
    assert!(
        !agent_file("architect/README.md").contains("task when items are adopted"),
        "the architect README flowchart still frames adoption as the retrospective's outcome"
    );
    assert_anchors(
        "sisyphus/README.md",
        &[
            "they become follow-ups by default",
            "one fresh review gauntlet with no fix rounds (reverting the refactor if that blocks)",
        ],
    );
    assert_anchors(
        "design-retrospective/config.yaml",
        &[
            "the caller records them as follow-ups by default and adopts only small and safe ones in the run",
        ],
    );
}

#[test]
fn architect_phase_f_steps_are_numbered_one_to_nine() {
    let text = agent_file("architect/instructions.md");
    let phase_f = section(&text, "### Phase F", "\n## Durable state");
    let numbers: Vec<u32> = phase_f
        .lines()
        .filter_map(|l| l.split_once(". ").and_then(|(n, _)| n.parse().ok()))
        .collect();
    assert_eq!(
        numbers,
        (1..=9).collect::<Vec<_>>(),
        "Phase F top-level steps must run 1..9 without gaps"
    );
    for anchor in [
        "Steps 1-5 run at EVERY group's close-out",
        "steps 6-9 run ONCE",
        "- Steps 6-9 run once, at the end",
        "for steps 6-9, after the last group's",
    ] {
        assert!(
            phase_f.contains(anchor),
            "multi-strategy Phase F text lost renumbered anchor {anchor:?}"
        );
    }
    for stale in ["Steps 1-4", "steps 5-8", "Steps 5-8"] {
        assert!(
            !phase_f.contains(stale),
            "Phase F still carries the pre-renumber range {stale:?}"
        );
    }
}

/// Runs the design-retrospective git tools against a scratch repository.
#[cfg(unix)]
mod git_tools {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    /// Runs git in `dir`, returning its trimmed stdout.
    fn git(dir: &Path, args: &[&str]) -> String {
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
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Runs one tool with the argc variables in `envs`, returning
    /// (exit code, stdout, stderr).
    fn run_tool(project: &Path, function: &str, envs: &[(&str, &str)]) -> (i32, String, String) {
        run_tool_with("bash", project, function, envs)
    }

    fn run_tool_with(
        bash: &str,
        project: &Path,
        function: &str,
        envs: &[(&str, &str)],
    ) -> (i32, String, String) {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let agent = assets.join("agents/design-retrospective");
        let output = isolated_git_env(&mut Command::new(bash))
            .arg("-c")
            .arg(format!(
                "source '{}'; {function}",
                agent.join("tools.sh").display()
            ))
            .current_dir(project)
            .env("LLM_ROOT_DIR", &assets)
            .env("LLM_AGENT_ROOT_DIR", &agent)
            .env("LLM_OUTPUT", "/dev/stdout")
            .env("LLM_AGENT_VAR_PROJECT_DIR", project)
            .envs(envs.iter().copied())
            .output()
            .expect("spawn bash");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// A scratch repository with a `seed the base` commit tagged `start` and
    /// an `add the feature` commit on top, or None when bash or git is missing.
    fn feature_repo() -> Option<(ScratchDir, PathBuf)> {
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
            ScratchDir(std::env::temp_dir().join(format!("coyote-design-retro-{unique}")));
        let _ = fs::remove_dir_all(&scratch.0);
        let repo = scratch.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "base.txt"]);
        git(&repo, &["commit", "-q", "-m", "seed the base"]);
        git(&repo, &["tag", "start"]);
        fs::write(repo.join("feature.txt"), "feature body\n").unwrap();
        git(&repo, &["add", "feature.txt"]);
        git(&repo, &["commit", "-q", "-m", "add the feature"]);
        Some((scratch, repo))
    }

    /// With one base commit and one change commit, the tools report exactly
    /// the change, and an option-shaped `--base` that git would read as
    /// `--output=<file>` is refused by every tool without writing.
    #[test]
    fn design_retrospective_git_tools_read_the_range_and_refuse_option_bases() {
        let Some((scratch, repo)) = feature_repo() else {
            return;
        };

        let (code, out, err) = run_tool(&repo, "get_changed_files", &[("argc_base", "start")]);
        assert_eq!(code, 0, "get_changed_files failed: {err}");
        assert!(
            out.contains("feature.txt") && !out.contains("base.txt"),
            "get_changed_files --base start must list only the change: {out}"
        );

        let (code, out, err) = run_tool(&repo, "get_log", &[("argc_base", "start")]);
        assert_eq!(code, 0, "get_log failed: {err}");
        assert!(
            out.contains("add the feature") && !out.contains("seed the base"),
            "get_log --base start must list only the change's commits: {out}"
        );

        let (code, out, err) = run_tool(
            &repo,
            "get_diff",
            &[("argc_base", "start"), ("argc_path", "feature.txt")],
        );
        assert_eq!(code, 0, "get_diff failed: {err}");
        assert!(
            out.contains("+feature body"),
            "get_diff --path feature.txt must show that file's change: {out}"
        );

        // macOS ships bash 3.2 as /bin/bash, where an empty array under `set -u` aborts.
        for bash in ["bash", "/bin/bash"] {
            if bash.starts_with('/') && !Path::new(bash).exists() {
                continue;
            }
            let (code, out, err) =
                run_tool_with(bash, &repo, "get_diff", &[("argc_base", "start")]);
            assert_eq!(code, 0, "{bash}: get_diff failed: {err}");
            assert!(
                out.contains("+feature body"),
                "{bash}: get_diff without --path must show the whole change: out={out} err={err}"
            );
        }

        let target = scratch.0.join("written-by-git");
        let option_base = format!("--output={}", target.display());
        for function in ["get_changed_files", "get_diff", "get_log"] {
            let (code, out, _) = run_tool(&repo, function, &[("argc_base", &option_base)]);
            assert_ne!(
                code, 0,
                "{function} must refuse the option-shaped base {option_base:?}: {out}"
            );
            assert!(
                !target.exists(),
                "{function} let git write {} through an option-shaped base",
                target.display()
            );
        }
    }

    /// A base git cannot resolve fails the tool with git's own error rather
    /// than printing that error as if it were the change.
    #[test]
    fn design_retrospective_git_tools_fail_on_a_bad_revision() {
        let Some((_scratch, repo)) = feature_repo() else {
            return;
        };
        for (function, subcommand) in [
            ("get_changed_files", "diff"),
            ("get_diff", "diff"),
            ("get_log", "log"),
        ] {
            let (code, out, err) = run_tool(&repo, function, &[("argc_base", "no-such-ref")]);
            assert_eq!(
                code, 1,
                "{function} must fail on a bad revision: out={out} err={err}"
            );
            assert!(
                out.contains(&format!("error: git {subcommand} failed: "))
                    && out.contains("no-such-ref"),
                "{function} must report git's failure: {out}"
            );
        }
    }

    /// get_log reads the commits of the change for every kind of base: a
    /// checkpoint commit on top of HEAD that no ref holds lists the commits
    /// it is ahead by, a base sharing no history with HEAD lists all of
    /// HEAD's, and an explicit range is read as given.
    #[test]
    fn design_retrospective_get_log_reads_checkpoint_orphan_and_range_bases() {
        let Some((_scratch, repo)) = feature_repo() else {
            return;
        };
        let checkpoint = git(
            &repo,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "checkpoint",
            ],
        );
        let orphan = git(&repo, &["commit-tree", "HEAD^{tree}", "-m", "orphan root"]);

        let (code, out, err) = run_tool(&repo, "get_log", &[("argc_base", &checkpoint)]);
        assert_eq!(code, 0, "get_log failed: {err}");
        assert!(
            out.contains("is ahead of HEAD") && out.contains("checkpoint"),
            "get_log on a checkpoint base must list the checkpoint's commits: {out}"
        );
        assert!(
            !out.contains("add the feature"),
            "get_log on a checkpoint base must not list HEAD's history: {out}"
        );

        let (code, out, err) = run_tool(&repo, "get_log", &[("argc_base", &orphan)]);
        assert_eq!(code, 0, "get_log failed: {err}");
        assert!(
            out.contains("No merge-base")
                && out.contains("add the feature")
                && out.contains("seed the base")
                && !out.contains("orphan root"),
            "get_log on a base with no merge-base must list HEAD's history: {out}"
        );

        let range = format!("start..{checkpoint}");
        let (code, out, err) = run_tool(&repo, "get_log", &[("argc_base", &range)]);
        assert_eq!(code, 0, "get_log failed: {err}");
        assert!(
            out.contains("checkpoint")
                && out.contains("add the feature")
                && !out.contains("seed the base"),
            "get_log must read an explicit range as given: {out}"
        );
    }
}
