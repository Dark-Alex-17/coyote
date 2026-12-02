//! Pins the implementation-debris rules in the bundled agent prompts: the
//! coder's comment/debt/decision/naming rules and matching self-review
//! flags, Sisyphus's debt hand-back and debris-lane handling, the
//! architect's run-closing hygiene pass, and the probe's docs walkthrough.
//! Each test asserts a few distinctive anchor phrases so a rewrite that
//! drops a rule fails here rather than in a downstream review.

use std::fs;
use std::path::Path;
use std::process::Command;

fn asset_file(dir: &str, rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir).join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn agent_file(rel: &str) -> String {
    asset_file("assets/agents", rel)
}

fn skill_file(rel: &str) -> String {
    asset_file("assets/skills", rel)
}

fn assert_anchors(rel: &str, anchors: &[&str]) {
    let text = agent_file(rel);
    for anchor in anchors {
        assert!(text.contains(anchor), "{rel} lost anchor {anchor:?}");
    }
}

/// The fenced verdict template that opens with `sentinel`, up to its closing
/// fence.
fn verdict_block<'a>(text: &'a str, sentinel: &str) -> &'a str {
    text.split(sentinel)
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .unwrap_or_else(|| panic!("no fenced {sentinel} template"))
}

#[test]
fn coder_prompt_pins_debris_rules() {
    assert_anchors(
        "coder/graph.yaml",
        &[
            "7. Comments say what the code cannot",
            "8. Debt has an owner",
            "9. Decisions have a home",
            "10. Names a stranger can read",
            "holds even where the surrounding",
            "`debris-exempt` on a line exempts it",
            "are not style: flag them regardless",
        ],
    );
    assert_anchors(
        "coder/graph.yaml",
        &[
            "- Non-ASCII punctuation or planning-artefact vocabulary",
            "- Decisions or check-ledgers written into CONTRIBUTING or README",
            "- Unowned debt markers",
            "- Plan-coined identifiers that only make sense with the plan open",
        ],
    );
    assert!(
        !agent_file("coder/graph.yaml").contains("DEBT:"),
        "coder must not narrate a DEBT: section: end_success renders a fixed template"
    );
}

#[test]
fn sisyphus_prompt_pins_debris_rules() {
    assert_anchors(
        "sisyphus/instructions.md",
        &[
            "### Debt and decisions after a coder returns",
            "- Leave a same-line owning-task comment on every debt marker",
            "derive the list with the `debt_scan` tool",
            "`DEBT_SCAN_FAILED`, run the manual fallback it quotes",
            "with the `fs_grep` tool as it describes",
            "A `debris` lane blocker",
            "the lint's `debris-exempt` token",
            "under a `Debt left behind:` heading",
            "a `Debris exemptions:` heading",
            r#""build_lock": "{{build_lock}}", "debris_exclude": "[\"<plans dir>\"]""#,
            "`debris_exclude` is the repo-relative directory holding the run's own planning files",
            "the repo top itself, or it lies outside that repo",
            "A `debris_exclude` the lint cannot use (absolute, holding `..` or a glob, `.`, or malformed",
        ],
    );
    assert_eq!(
        agent_file("sisyphus/instructions.md")
            .matches(r#""build_lock": "{{build_lock}}", "debris_exclude": "[\"<plans dir>\"]""#)
            .count(),
        2,
        "both the review-gauntlet spawn and the adversary fallback spawn pass debris_exclude"
    );
    assert!(
        !agent_file("sisyphus/instructions.md").contains("DEBT:"),
        "sisyphus must not ask for a DEBT: summary channel the coder graph cannot deliver"
    );
}

#[test]
fn architect_prompt_pins_debris_rules() {
    assert_anchors(
        "architect/instructions.md",
        &[
            "3. **Run-closing hygiene pass.**",
            "`TASK-NNN-run-hygiene`",
            "`HYGIENE:` heading (file:line, what, justification)",
            "- a **`## Hygiene pass`** section",
            "task id on the SAME LINE as a debt marker",
            "`python3 <agents dir>/.shared/debris.py --exclude <plans rel> {{project_dir}} $base`",
            "to that spawn's `verification_commands` variable",
            "marked with the lint's `debris-exempt` token",
            "paste the Sisyphus `HYGIENE:` list VERBATIM",
            "if Sisyphus reported a `Debt left behind:` list",
            "report's `Debris exemptions:` list",
            r#""build_lock": "{{build_lock}}", "debris_exclude": "[\"<plans rel>\"]""#,
            "`debris_exclude` takes the same `<plans rel>` the run-closing hygiene pass computes",
            "A `debris_exclude` the lint cannot use (absolute, holding `..` or a glob, `.`, or",
        ],
    );
    assert_eq!(
        agent_file("architect/instructions.md")
            .matches(r#""build_lock": "{{build_lock}}", "debris_exclude": "[\"<plans rel>\"]""#)
            .count(),
        2,
        "both the review-gauntlet spawn and the adversary fallback spawn pass debris_exclude"
    );
    assert_anchors(
        "architect/README.md",
        &[
            "- **Run-closing hygiene pass**",
            "`## Hygiene pass` section",
            "carve-out: a task id on the same line as a debt marker",
        ],
    );
}

/// Round-tier review spawns declare the build command and the coder's targeted
/// and impacted commands; the full suite runs once, at the final tier.
#[test]
fn round_tier_review_spawns_declare_the_tier_line_commands() {
    for rel in ["architect/instructions.md", "sisyphus/instructions.md"] {
        let text = agent_file(rel);
        assert_eq!(
            text.matches("then declare the Tier-line commands, not the full suite")
                .count(),
            2,
            "{rel}: both round-tier review templates must declare the Tier-line commands"
        );
        assert!(
            !text.contains("cargo test --all"),
            "{rel} still declares the full suite in a round-tier example"
        );
    }
}

/// The final-tier review runs the full suite the coder was told to use, so it
/// gets the same `test_command` when one was given.
#[test]
fn final_tier_review_passes_the_coders_test_command() {
    let fold = |rel: &str| {
        agent_file(rel)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (rel, anchor) in [
        (
            "sisyphus/instructions.md",
            "plus `\"test_command\"` with the value you gave the coder when you gave one (omit it otherwise)",
        ),
        (
            "architect/instructions.md",
            "plus `\"test_command\"` with the value the coders were given when a Sisyphus report names one (omit it otherwise)",
        ),
    ] {
        assert!(fold(rel).contains(anchor), "{rel} lost anchor {anchor:?}");
    }
    let sisyphus = fold("sisyphus/instructions.md");
    assert!(
        sisyphus
            .contains("runs the full suite (that `test_command`, else the detected test command)")
            && !sisyphus.contains("the gauntlet runs the full suite, the formatter check"),
        "sisyphus must say the finalize check runs the given test_command as the full suite"
    );
}

/// The run-closing hygiene pass is only sound when every sweep and the lint
/// diff the same run base: the acceptance text has the architect resolve
/// `$base` ONCE from merge-base and STOP when it is empty (an empty base makes
/// the lint fall back to the worktree and print a vacuous clean). Pins that
/// contract, the `..` rule for the plans exclude, the environment-fault
/// reading of a `debris: error:` tail, and the two gauntlet-spawn sentences --
/// and checks that no command inside the pass re-derives the base inline,
/// which would bypass the STOP guard.
#[test]
fn usage_probe_architect_hygiene_pass_resolves_the_run_base_once_and_reads_lint_errors_as_faults() {
    let config = agent_file("architect/instructions.md");
    let start = config
        .find("3. **Run-closing hygiene pass.**")
        .expect("architect config has the Phase F hygiene step");
    let end = config[start..]
        .find("4. **Roll up follow-ups")
        .map(|i| start + i)
        .expect("the hygiene step is followed by the PR roll-up step");
    let pass = &config[start..end];
    let folded = pass.split_whitespace().collect::<Vec<_>>().join(" ");

    for anchor in [
        "`base=$(git -C {{project_dir}} merge-base {{base_branch}} HEAD)` -- and STOP if it is empty",
        "the flag is omitted when that result is `.` or starts with `..`",
        "whose tail starts `debris: error:` is an environment fault",
        "\"These two are the ONLY criteria:\"",
    ] {
        assert!(pass.contains(anchor), "hygiene pass lost anchor {anchor:?}");
    }
    assert!(
        folded.contains("under the heading \"HYGIENE list (context, not criteria):\""),
        "the gauntlet spawn must paste the HYGIENE list under the context heading"
    );
    assert!(
        folded.contains("over `$base`, the RUN base, not the hygiene BASE SHA"),
        "the run-wide lint in verification_commands must name the RUN base, not the hygiene BASE SHA"
    );
    assert!(
        folded.contains(
            "to that spawn's `verification_commands` variable, and declare nothing else there: the full suite, formatter and lint come from the gauntlet's finalize record, while every declared command still runs at this tier"
        ),
        "the final-tier hygiene gauntlet declares only the run-wide lint, which still runs there"
    );
    assert!(
        folded.contains("so declare only the run-wide lint command: write the lint command above")
            && !folded.contains("so add the lint command above"),
        "the hygiene gauntlet's verification_commands hold the run-wide lint alone, not an addition to the template's"
    );
    // os.path.relpath against the git toplevel is what makes `<plans rel>` a
    // plain repo-relative literal the CLI accepts, on every platform.
    assert!(
        pass.contains(
            "print(os.path.relpath(os.path.realpath(p), os.path.realpath(sys.argv[3])))' \"{{plans_dir}}\" \"{{project_dir}}\" \"$(git -C {{project_dir}} rev-parse --show-toplevel)\"`"
        ),
        "the plans exclude must be derived relative to the repository toplevel"
    );
    // Resolved ONCE: the only merge-base invocation in the pass is the `base=`
    // assignment that carries the STOP guard. A sweep that re-runs
    // `$(git merge-base ...)` inline has no guard -- an empty result turns
    // `git diff ..HEAD` into an empty diff that reads as zero hits.
    let merge_base_sites: Vec<&str> = pass
        .lines()
        .filter(|l| l.contains("merge-base"))
        .map(str::trim)
        .collect();
    assert_eq!(
        merge_base_sites.len(),
        1,
        "the run base is resolved once (the guarded `base=` assignment); every other \
         sweep command must diff over `$base`: {merge_base_sites:#?}"
    );
    assert!(
        !pass.contains("$(git merge-base"),
        "no sweep command inside the hygiene pass may re-derive the base inline"
    );
    // The brief, criteria and verification_commands run in fresh shells, so
    // the SHA must be spelled out: a literal `$base` token there expands empty.
    assert!(
        pass.contains("write the resolved SHA literally wherever `$base`"),
        "the architect must substitute the resolved SHA for the `$base` token before sending anything"
    );
    // The lint anchors its diff at the repo root with `:(top,literal,exclude)`;
    // the token sweep must use the same anchoring or the two commands cover
    // different trees when {{project_dir}} is a subdirectory.
    let anchored_sweeps = pass
        .matches("$base..HEAD -- :/ \":(top,literal,exclude)<plans rel>\"")
        .count();
    assert!(
        anchored_sweeps >= 2,
        "both the whole-diff sweep and the debris-exempt token sweep must share the lint's \
         repo-root anchoring and literal exclude (found {anchored_sweeps})"
    );
}

/// The comment rule is applied three times: the coder while writing, the
/// closing pass over the final diff (Sisyphus per task, the architect's
/// run-closing hygiene task per run), and the review's finding class. The
/// Sisyphus pass must run before its review gauntlet so the review gates the
/// removals, and the architect's must sit inside the hygiene brief.
#[test]
fn comment_hygiene_runs_while_writing_and_over_the_final_diff() {
    assert_anchors(
        "coder/graph.yaml",
        &[
            "behaviour that lives elsewhere in the codebase, or the reason for",
            "A comment that restates easily read code is not written",
            "A one-sentence why beside the code it explains is a",
        ],
    );
    assert_anchors(
        "file-reviewer/config.yaml",
        &[
            "`Comment hygiene` finding (an added comment that restates the code or narrates the plan) stays 🟡 WARNING, never a nitpick",
        ],
    );

    let sisyphus = agent_file("sisyphus/instructions.md");
    let pass = sisyphus
        .find("### Comment hygiene over the final diff")
        .expect("sisyphus has the comment hygiene pass");
    let gauntlet = sisyphus
        .find("### The review gauntlet (preferred)")
        .expect("sisyphus has the review gauntlet section");
    assert!(
        pass < gauntlet,
        "the comment hygiene pass must come before the review gauntlet that gates it"
    );
    let batch = sisyphus
        .find("<!-- when:review_cadence=batch -->")
        .expect("sisyphus has the batch cadence block");
    assert!(
        pass < batch,
        "the comment hygiene pass must sit outside both cadence blocks so every cadence renders it"
    );
    assert!(
        sisyphus[batch..gauntlet].contains("comment hygiene pass, the `Design:`"),
        "the batch cadence's still-do list must name the comment hygiene pass"
    );
    let section = &sisyphus[pass..batch];
    for anchor in [
        "`comment-discipline`'s `## Final-diff pass`",
        "`git add -N <new files>`",
        "git diff --no-color --no-ext-diff <base> -- :/ \":(top,literal,exclude)<plans dir>\"",
        "resume the SAME coder session",
        "before the first review of the finished work",
        "`Comment hygiene:` line",
    ] {
        assert!(
            section.contains(anchor),
            "sisyphus comment hygiene pass lost {anchor:?}"
        );
    }
    assert!(
        sisyphus.contains("- Finishing without the comment hygiene pass over the final diff"),
        "sisyphus anti-patterns must name the skipped pass"
    );

    let architect = agent_file("architect/instructions.md");
    let start = architect
        .find("3. **Run-closing hygiene pass.**")
        .expect("architect has the run-closing hygiene step");
    let end = architect[start..]
        .find("Verification: run the review gauntlet")
        .map(|i| start + i)
        .expect("the hygiene brief is followed by its verification");
    let brief = architect[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for anchor in [
        "comment hygiene over the run's final diff: per `comment-discipline`'s `## Final-diff pass`",
        "every comment the run diff adds",
        "a kept comment needs no `HYGIENE:` row",
    ] {
        assert!(
            brief.contains(anchor),
            "architect hygiene brief lost {anchor:?}"
        );
    }
    let criteria = architect[end..]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        criteria.contains("or a removed or shortened comment, is not a code path change"),
        "the hygiene gauntlet's behaviour criterion must cover the comment cuts"
    );
    assert_anchors("architect/README.md", &["comments that restate the code"]);
}

/// The probe's docs walkthrough is specified three times (prompt, README,
/// skill) and the acceptance criteria require the two load-bearing contracts
/// to read the same in all three: when a page counts as "unusable" (two or
/// more voice items failed AND a step could not be followed), and that a
/// docs finding without a backing test cites `<page:section>` where the
/// FAIL format asks for the test file. Rewording one copy must fail here.
#[test]
fn usage_probe_the_docs_walkthrough_contract_reads_the_same_in_all_three_probe_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = [
        ("assets/agents/probe/config.yaml", "USAGE_PROBE: FAIL"),
        ("assets/agents/probe/README.md", "`FAIL`"),
        (
            "assets/skills/usage-pattern-testing/SKILL.md",
            "USAGE_PROBE: FAIL",
        ),
    ];
    for (rel, fail_contract) in files {
        let raw = fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("read {rel}: {e}"))
            .replace("\r\n", "\n");
        // The prompt wraps at 100 columns and the skill capitalises AND; the
        // contract is the sentence, not its layout.
        let folded = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        assert!(
            folded.contains("two or more voice items failed and a step could not be followed"),
            "{rel} does not state the unusable-page rule in the shared wording"
        );
        assert!(
            raw.contains("<page:section>"),
            "{rel} does not name `<page:section>` as the slot for a docs finding"
        );
        // `<page:section>` is stated NEXT TO the FAIL contract, not only in a
        // docs paragraph a reader of the verdict format never reaches.
        let lines: Vec<&str> = raw.lines().collect();
        let near_fail = lines.iter().enumerate().any(|(i, l)| {
            l.contains("<page:section>")
                && lines[i.saturating_sub(8)..(i + 8).min(lines.len())]
                    .iter()
                    .any(|n| n.contains(fail_contract))
        });
        assert!(
            near_fail,
            "{rel}: `<page:section>` must appear within 8 lines of the FAIL contract ({fail_contract})"
        );
        for sentinel in [
            "USAGE_PROBE: PASS",
            "USAGE_PROBE: FAIL",
            "USAGE_PROBE: INCONCLUSIVE",
        ] {
            assert!(raw.contains(sentinel), "{rel} lost the sentinel {sentinel}");
        }
    }
    // The checklist the three files point at lives in exactly one place.
    let skill =
        fs::read_to_string(root.join("assets/skills/usage-pattern-testing/SKILL.md")).unwrap();
    assert!(skill.contains("### Phase 3b: consumer-facing docs"));
    for rel in [
        "assets/agents/probe/config.yaml",
        "assets/agents/probe/README.md",
    ] {
        let text = fs::read_to_string(root.join(rel)).unwrap();
        assert!(
            text.contains("`usage-pattern-testing`"),
            "{rel} must point at the skill for the checklist rather than restate it as a second source"
        );
    }
}

/// An instruction to call `fs_grep` is only executable where the tool is
/// granted. The step-runner sweep node's `tools:` allowlist is the exact
/// enabled set for that node, and a graph tool must also be in
/// `global_tools`, so both grants are pinned beside the prose that needs them.
#[test]
fn step_runner_sweep_node_is_granted_the_fs_grep_tool_its_instructions_name() {
    let graph = agent_file("step-runner/graph.yaml");
    let globals = graph
        .split("\nglobal_tools:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .expect("step-runner graph declares global_tools");
    assert!(
        globals.contains("  - fs_grep.sh\n"),
        "step-runner global_tools lost fs_grep.sh: {globals}"
    );

    let node_start = graph
        .find("5. Debt sweep.")
        .expect("step-runner graph keeps the debt sweep step");
    let tools_block = graph[node_start..]
        .split("\n    tools:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n    max_iterations:").next())
        .expect("the sweep node declares a tools block");
    assert!(
        tools_block.contains("      - fs_grep\n"),
        "the sweep node's tools allowlist lost fs_grep: {tools_block}"
    );
    assert!(
        graph[node_start..]
            .split("\n    tools:\n")
            .next()
            .is_some_and(|prose| prose.contains("with the `fs_grep` tool")),
        "the fs_grep grant must sit beside the prose that calls for it"
    );
}

/// The attributes that follow the `#[folder = ...]` line of an embed.
fn embed_attrs(source: &str, folder: &str) -> Vec<String> {
    let folder_line = format!("#[folder = \"{folder}\"]");
    let at = source
        .lines()
        .position(|l| l.trim() == folder_line)
        .unwrap_or_else(|| panic!("no embed names {folder}"));
    assert_eq!(
        source.matches(&folder_line).count(),
        1,
        "exactly one embed covers {folder}, so its exclude guards every script under it"
    );
    source
        .lines()
        .skip(at + 1)
        .take_while(|l| l.trim_start().starts_with("#["))
        .map(|l| l.trim().to_string())
        .collect()
}

/// The bundled agents and functions ship Python that the installer copies
/// verbatim, so a `__pycache__` left by a local run must neither be embedded
/// into the binary (both embeds exclude it) nor land in a commit.
#[test]
fn usage_probe_python_bytecode_is_excluded_from_both_asset_embeds_and_ignored_by_git() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (source, folder) in [
        ("src/config/agent.rs", "assets/agents/"),
        ("src/function/mod.rs", "assets/functions/"),
    ] {
        let text = fs::read_to_string(root.join(source)).unwrap();
        let attrs = embed_attrs(&text, folder);
        assert!(
            attrs
                .iter()
                .any(|a| a == "#[exclude = \"**/__pycache__/*\"]"),
            "the {folder} embed in {source} must exclude bytecode at every depth: {attrs:?}"
        );
    }

    let gitignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(
        gitignore.lines().any(|l| l.trim() == "__pycache__/"),
        ".gitignore must ignore __pycache__/ so a local lint run never stages bytecode"
    );
}

/// The human names in the shared lint's `UNICODE_NEEDLES` table, parsed from
/// the module source so the pin follows the table.
fn unicode_needle_names() -> Vec<String> {
    let shared = agent_file(".shared/debris.py");
    let table = shared
        .split("UNICODE_NEEDLES = {\n")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("debris.py defines UNICODE_NEEDLES");
    let names: Vec<String> = table
        .lines()
        .filter(|line| line.trim_start().starts_with("\"\\u"))
        .map(|line| {
            line.split("(\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("needle row without a name: {line}"))
                .to_string()
        })
        .collect();
    assert!(
        names.len() >= 20,
        "UNICODE_NEEDLES parse found only {} entries: {names:?}",
        names.len()
    );
    names
}

/// The family word every banned-glyph sentence must carry for a needle,
/// keyed by the needle's human name in `UNICODE_NEEDLES`.
fn glyph_family(name: &str) -> &'static str {
    match name {
        "em dash" | "en dash" => "dashes",
        "horizontal bar" => "horizontal bar",
        "non-breaking hyphen" => "non-breaking hyphen",
        "minus sign" => "minus",
        "horizontal ellipsis" => "ellipsis",
        n if n.ends_with("arrow") => "arrows",
        "section sign" => "section signs",
        "almost equal to" => "almost-equal",
        "multiplication sign"
        | "less-than or equal to"
        | "greater-than or equal to"
        | "not equal to" => "multiplication and comparison symbols",
        n if n.ends_with("quotation mark") => "curly quotes",
        other => panic!("UNICODE_NEEDLES gained {other:?}; map it to a glyph family here"),
    }
}

/// The banned-glyph sentences that must agree with the lint, whitespace
/// folded: the code-review skill's Human register bullet, the coder
/// prompt's rule 7, and the usage-pattern-testing docs probe row.
fn banned_glyph_sentences() -> Vec<(&'static str, String)> {
    let skill = skill_file("code-review/SKILL.md");
    let bullet_start = skill
        .find("- **Human register, ASCII punctuation**")
        .expect("code-review skill has the Human register bullet");
    let bullet = skill[bullet_start..]
        .split("\n- **")
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let skill_banned = bullet
        .split("Banned: ")
        .nth(1)
        .and_then(|rest| rest.split(". ").next())
        .expect("the Human register bullet carries a `Banned:` sentence")
        .to_string();

    let coder = agent_file("coder/graph.yaml")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let coder_banned = coder
        .split("ASCII punctuation only (banned: ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .expect("coder rule 7 carries a parenthesised banned-glyph list")
        .to_string();

    let docs = skill_file("usage-pattern-testing/SKILL.md");
    let docs_banned = docs
        .lines()
        .find(|l| l.starts_with("| ASCII punctuation |"))
        .expect("usage-pattern-testing has the ASCII punctuation probe row")
        .to_string();

    vec![
        ("code-review/SKILL.md", skill_banned),
        ("coder/graph.yaml rule 7", coder_banned),
        ("usage-pattern-testing/SKILL.md", docs_banned),
    ]
}

/// Every glyph family the lint's `UNICODE_NEEDLES` table reports is named
/// in each prose twin of the rule (the code-review skill's Human register
/// bullet, the coder prompt's rule 7, the usage-pattern-testing docs
/// probe row), so a reviewer or author without the lint in context bans
/// the same characters the lint does.
#[test]
fn every_banned_glyph_sentence_names_every_glyph_family_the_debris_lint_reports() {
    let families: std::collections::BTreeSet<&str> = unicode_needle_names()
        .iter()
        .map(|name| glyph_family(name))
        .collect();
    assert!(
        families.len() >= 10,
        "the family mapping collapsed to {families:?}"
    );
    for (twin, banned) in banned_glyph_sentences() {
        for family in &families {
            assert!(
                banned.contains(family),
                "{twin}: the banned-glyph sentence lacks {family:?}: {banned}"
            );
        }
    }
}

#[test]
/// The debt-marker table has ONE home: the shared `debt_markers.py`, imported
/// by both `debt_scan.py` and the debris lint. The manual pipeline the scanner
/// quotes on `DEBT_SCAN_FAILED` is generated from it, and its python3-less
/// copies (the Sisyphus tool's heredoc and the graphs' initial-state
/// defaults, what the sweep node sees when the scan node crashes and the
/// engine takes its `fallback:` edge) must carry it byte for byte after their
/// own escaping is undone; no prompt may keep another copy.
fn debt_grep_regex_has_one_home_in_debt_markers_and_its_fallbacks_match() {
    const GREP_TAIL: &str = r#"grep -nE '^\+(.*(#!?\[(allow|expect)\(|cfg_attr\(|(@|\[)Suppress|#\[ignore|@([A-Za-z_]+\.)*(skip|[sS][kK][iI][pP][iI][fF]|skipUnless|xfail|Skip|Ignore|Disabled)([^A-Za-z0-9_]|$)|importorskip\(|\[Ignore|Skip *= *"|(todo|unimplemented)!|NotImplemented(Error|Exception)|panic\("(TODO|not implemented|unimplemented)|(//|#|-- |;|/\*|\*|<!--|%|'\''|REM ) *(@?no(lint|qa|sec|check|inspection)|NOLINT(NEXTLINE|BEGIN|END)?([^A-Za-z0-9_]|$)|@?[A-Za-z_]+-(disable|ignore|nocheck|expect-error)($|[-=,:[]| +($|[a-z@#/*-]))|@?[A-Za-z_]+: ?(disable|ignore|nocheck)($|[-=,[]| +[#A-Z])|[A-Za-z_]+ disable=|pragma[: ]+(warning +disable|no ?cover)|pragma +(GCC|clang) +diagnostic +(ignored|push)|(TODO|FIXME|XXX|HACK)([^A-Za-z0-9_]|$)))|(.*[^A-Za-z0-9_.])?((t|b|it|test|describe|context|suite|self|[a-z]*test)\.(skip|Skip|Skipf|SkipNow|skipTest|xfail|todo)\(|x(it|describe|test|context)\(|TODO\())'"#;

    for (rel, import) in [
        (".shared/debt_scan.py", "from debt_markers import "),
        (
            ".shared/debris.py",
            "from debt_markers import MARKER_RE as DEBT_MARKER_RE",
        ),
    ] {
        assert!(
            agent_file(rel).contains(import),
            "{rel} must import the shared marker table"
        );
    }
    assert!(
        !agent_file(".shared/debris.py").contains("DEBT_MARKERS = ("),
        "the debris lint must not keep its own marker list"
    );

    // The python3-less fallback in the Sisyphus tool is a quoted heredoc, so
    // it carries the shell-quoted grep byte for byte.
    let tool = sisyphus_debt_scan_tool();
    assert_eq!(
        tool.matches(GREP_TAIL).count(),
        1,
        "the sisyphus debt_scan python3-less fallback must carry the grep exactly once: {tool}"
    );
    // The graph defaults are YAML single-quoted scalars: `''` in source is `'`.
    let graphs: Vec<(&str, String)> = ["step-runner/graph.yaml"]
        .into_iter()
        .map(|rel| (rel, agent_file(rel).replace("''", "'")))
        .collect();
    for (rel, graph) in &graphs {
        assert_eq!(
            graph.matches(GREP_TAIL).count(),
            1,
            "{rel} must carry the fallback grep exactly once (the initial-state default)"
        );
    }
    assert!(
        !agent_file("sisyphus/instructions.md").contains("grep -nE"),
        "sisyphus prose must not keep its own copy of the debt grep - the tool owns it"
    );

    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available, MANUAL_PIPELINE unchecked");
        return;
    }
    let out = Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg("import sys; sys.path.insert(0, sys.argv[1]); import debt_scan; print(debt_scan.MANUAL_PIPELINE)")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pipeline = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    assert!(
        pipeline.ends_with(GREP_TAIL),
        "MANUAL_PIPELINE must end on the pinned grep, generated from the table: {pipeline}"
    );
    assert!(
        pipeline.contains("ls-files --others --exclude-standard -z | xargs -0 -r git add -N -- ")
            && pipeline.contains(
                "git diff --no-color --no-ext-diff --no-textconv --no-relative <base> -- | "
            ),
        "the manual pipeline lost its add -N feed or diff flags: {pipeline}"
    );
    assert_eq!(
        tool.matches(pipeline.as_str()).count(),
        1,
        "the sisyphus debt_scan python3-less fallback must quote MANUAL_PIPELINE exactly once: {tool}"
    );
    for (rel, graph) in &graphs {
        assert_eq!(
            graph.matches(pipeline.as_str()).count(),
            1,
            "{rel}: the debt_hits default must quote MANUAL_PIPELINE exactly once"
        );
    }
}

/// The debris lint spares a task id beside a debt marker of any language
/// (the shared table), and still reports one beside a `.expect(` call or an
/// `allow(` in prose.
#[test]
fn debris_spares_a_task_id_beside_non_rust_debt_markers_only() {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let spared = [
        "//nolint:errcheck // TASK-12",
        "# noqa: E501  # TASK-12",
        "# type: ignore  # TASK-12",
        "// eslint-disable-next-line no-console -- TASK-12",
        "# TODO TASK-12 drop the retry",
    ];
    let reported = [
        "// TASK-12 beside .expect(\"msg\") is not spared",
        "# TASK-12 we allow( it in prose",
        "// TASK-12 with no marker",
    ];
    let lines: Vec<&str> = spared.iter().chain(reported.iter()).copied().collect();
    let out = Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            "import json, sys; sys.path.insert(0, sys.argv[1]); import debris; \
             print(json.dumps([debris.vocab_hits(t) for t in sys.argv[2:]]))",
        )
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared"))
        .args(&lines)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hits: Vec<Vec<String>> = serde_json::from_slice(&out.stdout).unwrap();
    for (line, found) in lines.iter().zip(&hits) {
        let is_spared = spared.contains(line);
        assert_eq!(
            found.is_empty(),
            is_spared,
            "{line:?}: spared={is_spared}, hits={found:?}"
        );
    }
}

/// The Sisyphus `debt_scan` tool from its `# @cmd` annotation through the
/// function's closing brace.
fn sisyphus_debt_scan_tool() -> String {
    let tools = agent_file("sisyphus/tools.sh");
    let start = tools
        .find("\ndebt_scan() {\n")
        .expect("sisyphus tools.sh defines debt_scan");
    let cmd = tools[..start]
        .rfind("# @cmd ")
        .expect("debt_scan carries an @cmd annotation");
    let end = start
        + tools[start..]
            .find("\n}\n")
            .expect("debt_scan has a closing brace");
    tools[cmd..end].to_string()
}

/// The tool demands the task's base, keeps an inherited graph state and
/// bytecode away from the scanner, and reports through `$LLM_OUTPUT` when
/// python3 is missing instead of dying with exit 127.
#[test]
fn sisyphus_debt_scan_tool_requires_a_base_strips_graph_state_and_guards_python3() {
    let tool = sisyphus_debt_scan_tool();
    for needle in [
        "# @option --base! ",
        "--base \"${argc_base}\"",
        "if ! command -v python3 ",
        "DEBT_SCAN_FAILED: python3 is not on PATH",
        "env -u GRAPH_STATE -u GRAPH_STATE_FILE python3 -B ",
    ] {
        assert!(tool.contains(needle), "debt_scan lost {needle:?}: {tool}");
    }
    assert!(
        !tool.contains("argc_base:-"),
        "a defaulted base would silently diff against HEAD: {tool}"
    );
    let guard = tool.find("command -v python3").unwrap();
    let run = tool.find("env -u GRAPH_STATE").unwrap();
    assert!(guard < run, "the python3 guard must run first: {tool}");
}

/// The scanner runs three git calls back to back (ls-files, add -N, diff),
/// each bounded by `GIT_TIMEOUT`; their sum must fit inside every graph
/// node that runs it, or the node times out before the scanner fails open.
#[test]
fn debt_scan_git_timeouts_fit_inside_the_graph_node_budgets() {
    let git_timeout: u64 = agent_file(".shared/debt_scan.py")
        .lines()
        .find_map(|l| l.strip_prefix("GIT_TIMEOUT = "))
        .expect("debt_scan.py defines GIT_TIMEOUT")
        .trim()
        .parse()
        .expect("GIT_TIMEOUT is an integer");
    let rel = "step-runner/graph.yaml";
    let doc: serde_yaml::Value = serde_yaml::from_str(&agent_file(rel)).unwrap();
    let timeout = doc["nodes"]["debt_scan"]["timeout"]
        .as_u64()
        .unwrap_or_else(|| panic!("{rel}: nodes.debt_scan.timeout is an integer"));
    assert!(
        3 * git_timeout < timeout,
        "{rel}: 3 * GIT_TIMEOUT ({git_timeout}) must stay under the debt_scan node timeout ({timeout})"
    );
}

/// The gauntlet blocker shape Sisyphus routes on comes from two scripts it
/// never reads: the hit prefix from the shared lint's `render`, and the
/// malformed-findings phrase from the gauntlet gate. Each literal is pinned
/// in its producer and in the Sisyphus prompt so neither can drift alone;
/// both graphs seed `last_script_error`, which the fault scripts read.
#[test]
fn sisyphus_routing_literals_match_their_producing_scripts() {
    let sisyphus = agent_file("sisyphus/instructions.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let render = agent_file(".shared/debris.py")
        .split("\ndef render(")
        .nth(1)
        .and_then(|rest| rest.split("\ndef ").next())
        .expect("debris.py defines render")
        .to_string();
    assert!(
        render.contains("f\"Implementation debris -- {"),
        "debris.py render lost the hit prefix"
    );
    assert!(
        sisyphus.contains("Implementation debris -- <path>:<line> -- "),
        "sisyphus must route on the render prefix"
    );
    let gate = agent_file("review-gauntlet/scripts/verdict_gate.py");
    for (label, text) in [
        ("verdict_gate.py", &gate),
        ("sisyphus/instructions.md", &sisyphus),
    ] {
        assert!(
            text.contains("malformed debris_findings"),
            "{label} lost the malformed-findings phrase"
        );
    }
    for graph in ["review-gauntlet/graph.yaml", "adversary/graph.yaml"] {
        let text = agent_file(graph);
        let seeds = text
            .split("\ninitial_state:\n")
            .nth(1)
            .and_then(|rest| rest.split("\n\n").next())
            .unwrap_or_else(|| panic!("{graph} has an initial_state block"));
        assert!(
            seeds.lines().any(|l| l == "  last_script_error: ''"),
            "{graph} initial_state lost `last_script_error: ''`"
        );
    }
}

/// The lint's report is read as UTF-8 and compared as exact LF text by the
/// Rust callers. Python on Windows would otherwise write the console codec
/// and CRLF; the locale half is proven by running under a forced cp1252
/// stdio, but CRLF cannot be reproduced on unix, so the `newline` literal
/// is pinned here, in the one stream setup the CLI has.
#[test]
fn debris_cli_forces_utf8_and_lf_on_its_streams() {
    let main = agent_file(".shared/debris.py")
        .split("\ndef main(")
        .nth(1)
        .and_then(|rest| rest.split("\ndef ").next())
        .expect("debris.py defines main")
        .to_string();
    assert!(
        main.contains("for stream in (sys.stdout, sys.stderr):"),
        "main() lost the stdout/stderr setup loop"
    );
    assert!(
        main.contains(
            "stream.reconfigure(encoding=\"utf-8\", errors=\"backslashreplace\", newline=\"\\n\")"
        ),
        "main() lost the UTF-8 + LF stream contract: {main}"
    );
}

#[test]
fn probe_prompt_pins_debris_rules() {
    assert_anchors(
        "probe/config.yaml",
        &[
            "3. **Docs walkthrough:**",
            "AND no consumer-facing docs for one (step 3)",
            "read the page as a first-time consumer",
            "cannot be followed is a behavioral finding",
            "when the caller's prompt names docs pages",
        ],
    );
    assert_anchors(
        "probe/README.md",
        &[
            "## Docs walkthrough",
            "cites `<page:section>`",
            "non-blocking observations",
        ],
    );
    for (label, text) in [
        ("probe/README.md", agent_file("probe/README.md")),
        (
            "usage-pattern-testing/SKILL.md",
            skill_file("usage-pattern-testing/SKILL.md"),
        ),
    ] {
        for sentinel in ["USAGE_PROBE: PASS", "USAGE_PROBE: FAIL"] {
            assert!(
                verdict_block(&text, sentinel).contains("Non-blocking observations:"),
                "{label} {sentinel} template must carry the labelled observations slot"
            );
        }
    }
}

/// The lint is wired into both review graphs as a script stage with a
/// fail-closed fallback, and the adversary's verdict carries the lint's
/// summary line. The behavioural tests live in the `request_context` tests
/// module; this pin keeps the routing visible from the integration suite.
#[test]
fn both_review_graphs_route_through_the_debris_lint_stage() {
    let adversary = agent_file("adversary/graph.yaml");
    let run_checks = adversary
        .split("\n  run_checks:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n  debris_lint:\n").next())
        .expect("adversary graph has run_checks followed by debris_lint");
    assert!(
        run_checks.contains("next: debris_lint"),
        "adversary run_checks must hand off to debris_lint"
    );
    let lint = adversary
        .split("\n  debris_lint:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n  map_criteria:\n").next())
        .expect("adversary graph has debris_lint followed by map_criteria");
    for anchor in [
        "script: scripts/debris_lint.py",
        "fallback: pipeline_fault",
        "next: map_criteria",
    ] {
        assert!(
            lint.contains(anchor),
            "adversary debris_lint node lost {anchor:?}"
        );
    }
    let verdict = agent_file("adversary/scripts/verdict.py");
    for anchor in [
        "def debris_summary_line(state):",
        "implementation-debris hit(s)",
    ] {
        assert!(
            verdict.contains(anchor),
            "adversary verdict.py lost {anchor:?}"
        );
    }
    let fault = agent_file("adversary/scripts/pipeline_fault.py");
    assert!(
        fault.contains("last_script_error"),
        "adversary pipeline_fault.py must read the engine's last_script_error"
    );

    let gauntlet = agent_file("review-gauntlet/graph.yaml");
    let lint = gauntlet
        .split("\n  debris_lint:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n  debris_fault:\n").next())
        .expect("gauntlet graph has debris_lint followed by debris_fault");
    for anchor in [
        "script: scripts/debris_lint.py",
        "fallback: debris_fault",
        "next: select_lanes",
    ] {
        assert!(
            lint.contains(anchor),
            "gauntlet debris_lint node lost {anchor:?}"
        );
    }
    let gate = agent_file("review-gauntlet/scripts/verdict_gate.py");
    for anchor in ["debris: PIPELINE-FAULT -- ", "GAUNTLET_REVIEW_INCOMPLETE"] {
        assert!(
            gate.contains(anchor),
            "gauntlet verdict_gate.py lost {anchor:?}"
        );
    }
}

/// Removes the scratch repo even when an assertion panics mid-run.
#[cfg(unix)]
struct ScratchDir(std::path::PathBuf);

#[cfg(unix)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The backtick-quoted command on the first architect line containing
/// `needle`, so the test runs what the prompt actually tells the architect to
/// run rather than a copy that could drift from it.
#[cfg(unix)]
fn architect_quoted_command(needle: &str) -> String {
    agent_quoted_command("architect/instructions.md", needle)
}

/// The backtick-quoted command on the first line of `rel` containing
/// `needle`.
#[cfg(unix)]
fn agent_quoted_command(rel: &str, needle: &str) -> String {
    let text = agent_file(rel);
    let line = text
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{rel} has no line containing {needle:?}"));
    let start = line
        .find('`')
        .expect("quoted command opens with a backtick");
    let rest = &line[start + 1..];
    // The FIRST closing backtick ends the command: the sentence may carry a
    // second code span after it, and none of the quoted commands contains an
    // inner backtick (their nesting is `$(...)`).
    let end = rest
        .find('`')
        .filter(|&e| e > 0)
        .expect("quoted command closes with a backtick");
    let command = rest[..end].to_string();
    assert!(
        !command.contains('`'),
        "extracted command carries a backtick: {command}"
    );
    command
}

#[cfg(unix)]
fn sh(cwd: &Path, command: &str) -> std::process::Output {
    Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

#[cfg(unix)]
fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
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
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The shared debt scanner run from `cwd` with git's global/system config
/// disabled, so only the scratch repo's own config shapes the diff. The
/// caller adds the arguments and decides what happens to an inherited
/// `GRAPH_STATE` / `GRAPH_STATE_FILE`.
#[cfg(unix)]
fn debt_scan_command(cwd: &Path) -> Command {
    let scanner =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared/debt_scan.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&scanner)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    cmd
}

#[cfg(unix)]
fn python3_missing() -> bool {
    if which::which("python3").is_err() {
        eprintln!("skipping: python3 not available");
        return true;
    }
    false
}

/// Runs the shared debt scanner the way both sweep twins do (`--dir <repo>
/// --base <base>`), from `cwd`, with any inherited `GRAPH_STATE` /
/// `GRAPH_STATE_FILE` dropped so the test does not depend on the graph node
/// it may run inside. Returns (exit code, stdout, stderr).
#[cfg(unix)]
fn debt_scan_full(
    cwd: &Path,
    repo: &Path,
    base: &str,
    envs: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    let out = debt_scan_command(cwd)
        .arg("--dir")
        .arg(repo)
        .arg("--base")
        .arg(base)
        .env_remove("GRAPH_STATE")
        .env_remove("GRAPH_STATE_FILE")
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[cfg(unix)]
fn debt_scan(cwd: &Path, repo: &Path, base: &str) -> (Option<i32>, String) {
    let (code, out, _) = debt_scan_full(cwd, repo, base, &[]);
    (code, out)
}

/// The scanner's git I/O and its report are bytes-in, UTF-8-out whatever the
/// host locale: a non-ASCII untracked path under a C locale with a cp1252
/// console codec (UTF-8 mode switched off) still reaches `git add -N` intact
/// and is printed literally rather than raising or being escaped.
#[cfg(unix)]
#[test]
fn usage_probe_debt_scan_round_trips_a_non_ascii_untracked_path_under_a_c_locale() {
    if python3_missing() {
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-debt-scan-locale-{unique}"));
    let _guard = ScratchDir(root.clone());
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let path = "src/caf\u{e9}_\u{3b1}.rs";
    fs::write(repo.join(path), "#[allow(dead_code)] fn x() {}\n").unwrap();

    let (code, text, err) = debt_scan_full(
        &root,
        &repo,
        &base,
        &[
            ("LC_ALL", "C"),
            ("LANG", "C"),
            ("PYTHONIOENCODING", "cp1252"),
            ("PYTHONUTF8", "0"),
        ],
    );
    assert_eq!(code, Some(0), "stdout: {text}\nstderr: {err}");
    assert!(text.contains("1 hit(s)"), "stdout: {text}\nstderr: {err}");
    let hit = format!("{path}:1 -- #[allow(dead_code)] fn x() {{}}");
    assert!(
        text.contains(&hit),
        "the hit names the literal path {path:?}\nstdout: {text}\nstderr: {err}"
    );
}

/// A scratch repo under a unique temp root (removed when the guard drops)
/// with `src/lib.rs` = `fn tracked() {}` committed. Returns (guard, repo,
/// base commit).
#[cfg(unix)]
fn debt_scan_scratch_repo(label: &str) -> (ScratchDir, std::path::PathBuf, String) {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-debt-scan-{label}-{unique}"));
    let guard = ScratchDir(root.clone());
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    (guard, repo, base)
}

/// A bare `cfg_attr(` is not debt on its own, but it must not hide a later
/// marker on the same line.
#[cfg(unix)]
#[test]
fn debt_scan_reports_a_marker_that_follows_a_bare_cfg_attr_on_the_same_line() {
    if python3_missing() {
        return;
    }
    let (guard, repo, base) = debt_scan_scratch_repo("cfg-attr-first");
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\n#[cfg_attr(test, derive(Debug))] fn x() { todo!() }\n",
    )
    .unwrap();
    let (code, text) = debt_scan(&guard.0, &repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("src/lib.rs:2 -- #[cfg_attr(test, derive(Debug))] fn x() { todo!() }"),
        "the todo! after a bare cfg_attr is debt: {text}"
    );
}

/// textconv output is not the file content: a filter that rewrites `todo!`
/// must not hide the added marker from the scan.
#[cfg(unix)]
#[test]
fn debt_scan_reads_the_real_lines_under_a_textconv_filter() {
    if python3_missing() {
        return;
    }
    let (guard, repo, _) = debt_scan_scratch_repo("textconv");
    fs::write(repo.join(".gitattributes"), "*.rs diff=upper\n").unwrap();
    git(
        &repo,
        &["config", "diff.upper.textconv", "sed 's/todo!/DONE/'"],
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "textconv"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\ntodo!()\n").unwrap();
    assert!(
        git(&repo, &["diff", &base]).contains("+DONE()"),
        "the fixture's textconv filter is not in effect"
    );

    let (code, text) = debt_scan(&guard.0, &repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.lines().any(|l| l == "src/lib.rs:2 -- todo!()"),
        "the scan must diff the real content, not the textconv output: {text}"
    );
}

/// Runs debt_scan.py's `parse_diff` on `diff` and prints its hits one per
/// line, or `RuntimeError: <message>` when it refuses the diff.
#[cfg(unix)]
fn debt_scan_parse_diff(diff: &str) -> String {
    let scanner = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared/debt_scan.py");
    let harness = "import runpy, sys\n\
                   m = runpy.run_path(sys.argv[1])\n\
                   try:\n    print('\\n'.join(m['parse_diff'](sys.argv[2])))\n\
                   except RuntimeError as exc:\n    print(f'RuntimeError: {exc}')\n";
    let out = Command::new("python3")
        .arg("-c")
        .arg(harness)
        .arg(&scanner)
        .arg(diff)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "harness: {out:?}");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// `git diff <rev>` compares against one tree even mid-merge, so only a bare
/// `git diff` prints a combined diff and the scanner always passes a base.
/// The refusal is therefore pinned on the parser directly, together with a
/// hunk that arrives before any `+++ ` header.
#[cfg(unix)]
#[test]
fn debt_scan_parse_diff_refuses_combined_diffs_and_headerless_hunks() {
    if python3_missing() {
        return;
    }
    let two_way = "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1 +1,2 @@\n a\n+todo!()\n";
    assert_eq!(debt_scan_parse_diff(two_way), "f.rs:2 -- todo!()\n");

    let cc = "diff --cc f.rs\nindex 3d9e428,2299c37..0000000\n--- a/f.rs\n+++ b/f.rs\n\
              @@@ -1,1 -1,1 +1,5 @@@\n++<<<<<<< HEAD\n +main todo!()\n++=======\n+ side\n\
              ++>>>>>>> side\n";
    let combined =
        "diff --combined f.rs\n--- a/f.rs\n+++ b/f.rs\n@@@ -1,1 -1,1 +1,2 @@@\n++todo!()\n";
    let headerless = "diff --git a/f.rs b/f.rs\n@@ -0,0 +1 @@\n+todo!()\n";
    // Opened by `diff --git`, so only the `@@@` hunk marker shows it is combined.
    let triple_at_only =
        "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@@ -1,1 -1,1 +1,2 @@@\n++todo!()\n";
    for (label, diff, needle) in [
        ("diff --cc", cc, "combined (merge) diff"),
        ("diff --combined", combined, "combined (merge) diff"),
        ("@@@ hunk only", triple_at_only, "combined (merge) diff"),
        (
            "headerless hunk",
            headerless,
            "arrived before any `+++ b/<path>` header",
        ),
    ] {
        let out = debt_scan_parse_diff(diff);
        assert!(
            out.starts_with("RuntimeError: ") && out.contains(needle),
            "{label} must raise rather than number lines: {out}"
        );
    }
}

/// git C-quotes control characters even under core.quotePath=false, so a
/// raw ESC or CR in a target path is pinned on the parser directly; quoted
/// or not, the reported path drops them as debris.py's `display_path` does.
#[cfg(unix)]
#[test]
fn debt_scan_parse_diff_strips_control_characters_from_target_paths() {
    if python3_missing() {
        return;
    }
    for (label, target) in [
        ("unquoted", "b/src/a\u{1b}[31mb\rc.rs"),
        ("quoted", "\"b/src/a\\033[31mb\\rc.rs\""),
    ] {
        let diff =
            format!("diff --git a/x b/x\n--- /dev/null\n+++ {target}\n@@ -0,0 +1 @@\n+todo!()\n");
        assert_eq!(
            debt_scan_parse_diff(&diff),
            "src/a[31mbc.rs:1 -- todo!()\n",
            "{label}"
        );
    }
}

/// Command-line arguments mean CLI mode even when a graph node's state is
/// inherited: the flags are honoured and the report is plain text.
#[cfg(unix)]
#[test]
fn debt_scan_cli_flags_win_over_an_inherited_graph_state() {
    if python3_missing() {
        return;
    }
    let (guard, repo, base) = debt_scan_scratch_repo("graph-state-cli");
    fs::write(repo.join("src/new.rs"), "todo!()\n").unwrap();
    let out = debt_scan_command(&guard.0)
        .arg("--dir")
        .arg(&repo)
        .arg("--base")
        .arg(&base)
        .env("GRAPH_STATE", r#"{"project_dir":"/nonexistent"}"#)
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        text.starts_with(&format!(
            "Debt scan (diff base: {base}): 1 hit(s) [scanned: "
        )) && text.contains("src/new.rs:1 -- todo!()"),
        "plain-text report for the flagged repo, not a JSON envelope: {text}"
    );
}

/// The step-runner shim run with no arguments, as its graph node runs it,
/// reads `project_dir` from `GRAPH_STATE` or from `GRAPH_STATE_FILE` and
/// answers with the `debt_hits` JSON envelope.
#[cfg(unix)]
#[test]
fn debt_scan_step_runner_shim_reads_graph_state_and_its_file() {
    if python3_missing() {
        return;
    }
    let (guard, repo, _) = debt_scan_scratch_repo("graph-mode-shim");
    fs::write(repo.join("src/x.rs"), "#[allow(dead_code)] fn x() {}\n").unwrap();
    let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/step-runner/scripts/debt_scan.py");
    let state = serde_json::json!({ "project_dir": repo }).to_string();
    let state_file = guard.0.join("state.json");
    fs::write(&state_file, &state).unwrap();

    for (var, value) in [
        ("GRAPH_STATE", state.as_str()),
        ("GRAPH_STATE_FILE", state_file.to_str().unwrap()),
    ] {
        let out = Command::new("python3")
            .arg(&shim)
            .current_dir(&guard.0)
            .env_remove("GRAPH_STATE")
            .env_remove("GRAPH_STATE_FILE")
            .env(var, value)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{var}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let envelope: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{var}: stdout is not JSON ({e}): {stdout}"));
        let hits = envelope["debt_hits"]
            .as_str()
            .unwrap_or_else(|| panic!("{var}: no debt_hits string: {stdout}"));
        assert!(
            hits.contains("src/x.rs:1 -- #[allow(dead_code)] fn x() {}"),
            "{var}: {hits}"
        );
    }
}

/// git C-quotes a name holding a tab or a double quote even with
/// core.quotePath=false; the hit names the file as it is on disk.
#[cfg(unix)]
#[test]
fn debt_scan_unquotes_c_quoted_untracked_names() {
    if python3_missing() {
        return;
    }
    let (guard, repo, base) = debt_scan_scratch_repo("c-quoted");
    let names = ["src/tab\there.rs", "src/quote\"here.rs"];
    for name in names {
        fs::write(repo.join(name), "todo!()\n").unwrap();
    }
    let (code, text) = debt_scan(&guard.0, &repo, &base);
    assert_eq!(code, Some(0), "{text}");
    for name in names {
        let hit = format!("{name}:1 -- todo!()");
        assert!(
            text.lines().any(|l| l == hit),
            "expected {hit:?} in: {text}"
        );
    }
}

/// debt_scan.py runs via runpy from shims and cannot import debris.py, so it
/// carries a copy of the diff-parsing helpers and git flags that must not
/// drift.
#[test]
fn debt_scan_unquote_c_is_a_verbatim_twin_of_the_debris_lint() {
    let scanner = agent_file(".shared/debt_scan.py");
    let debris = agent_file(".shared/debris.py");
    for name in ["unquote_c", "display_path"] {
        let function = |src: &str, file: &str| -> String {
            let start = src
                .find(&format!("def {name}("))
                .unwrap_or_else(|| panic!("{file} defines {name}"));
            let rest = &src[start..];
            let end = rest
                .find("\n\n\ndef ")
                .unwrap_or_else(|| panic!("{file}: {name} is followed by another def"));
            rest[..end].to_string()
        };
        assert_eq!(
            function(&scanner, "debt_scan.py"),
            function(&debris, "debris.py"),
            "{name} drifted"
        );
    }
    for prefix in [
        "C_ESCAPE_RE = ",
        "C_ESCAPES = ",
        "CONTROL_CHAR_RE = ",
        "HUNK_HEADER_RE = ",
    ] {
        let line = |src: &str, file: &str| -> String {
            src.lines()
                .find(|l| l.starts_with(prefix))
                .unwrap_or_else(|| panic!("{file} defines {prefix:?}"))
                .to_string()
        };
        assert_eq!(
            line(&scanner, "debt_scan.py"),
            line(&debris, "debris.py"),
            "{prefix:?} drifted"
        );
    }
    // debris.py spells DIFF_FLAGS as a tuple and debt_scan.py as a list, so
    // the quoted members are compared, not the brackets.
    let diff_flags = |src: &str, file: &str| -> Vec<String> {
        let body = src
            .split_once("\nDIFF_FLAGS = ")
            .and_then(|(_, rest)| {
                let close = match rest.as_bytes().first() {
                    Some(b'(') => "\n)",
                    Some(b'[') => "\n]",
                    _ => return None,
                };
                rest.find(close).map(|end| &rest[..end])
            })
            .unwrap_or_else(|| panic!("{file} defines a bracketed DIFF_FLAGS"));
        body.split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    };
    let flags = diff_flags(&scanner, "debt_scan.py");
    assert!(flags.iter().any(|f| f == "--no-textconv"), "{flags:?}");
    assert_eq!(
        flags,
        diff_flags(&debris, "debris.py"),
        "DIFF_FLAGS drifted"
    );
}

/// An option-shaped base never reaches git as an option, and a flag the
/// scanner does not know, or one missing its value, is a failure rather than
/// a silent scan of the current directory.
#[cfg(unix)]
#[test]
fn debt_scan_refuses_an_option_shaped_base_and_unknown_or_valueless_flags() {
    if python3_missing() {
        return;
    }
    let (guard, repo, _) = debt_scan_scratch_repo("arg-shape");
    fs::write(repo.join("src/new.rs"), "todo!()\n").unwrap();
    let written = guard.0.join("x");
    let (code, text) = debt_scan(&guard.0, &repo, &format!("--output={}", written.display()));
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.starts_with("DEBT_SCAN_FAILED:") && text.contains("option-shaped"),
        "{text}"
    );
    assert!(!written.exists(), "git must not have written {written:?}");

    for args in [&["--bogus"][..], &["--base"], &["--", "extra"]] {
        let out = debt_scan_command(&repo)
            .args(args)
            .env_remove("GRAPH_STATE")
            .env_remove("GRAPH_STATE_FILE")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        assert!(
            text.starts_with("DEBT_SCAN_FAILED:"),
            "{args:?} must fail open, not scan the cwd: {text}"
        );
    }
}

/// diff.mnemonicPrefix and diff.noprefix in the repo's own config do not
/// change the reported paths: a `b/` directory stays `b/` and `src/` is never
/// prefixed.
#[cfg(unix)]
#[test]
fn debt_scan_paths_hold_under_mnemonic_prefix_and_noprefix() {
    if python3_missing() {
        return;
    }
    for (key, value) in [("diff.mnemonicPrefix", "true"), ("diff.noprefix", "true")] {
        let (guard, repo, base) = debt_scan_scratch_repo("prefix");
        git(&repo, &["config", key, value]);
        fs::write(repo.join("src/lib.rs"), "fn tracked() {}\ntodo!()\n").unwrap();
        fs::create_dir_all(repo.join("b")).unwrap();
        fs::write(repo.join("b/lib.rs"), "todo!()\n").unwrap();
        let (code, text) = debt_scan(&guard.0, &repo, &base);
        assert_eq!(code, Some(0), "{key}: {text}");
        for hit in ["src/lib.rs:2 -- todo!()", "b/lib.rs:1 -- todo!()"] {
            assert!(
                text.lines().any(|l| l == hit),
                "{key}: expected {hit:?} in: {text}"
            );
        }
    }
}

/// The architect's Phase F recipes are pinned as text above; this runs them.
/// The `<plans rel>` one-liner must answer relative to the repo top (not the
/// project dir), through symlinked prefixes, and yield `.`/`..` exactly when
/// the prompt says to omit the exclude; every sweep anchored with `:/` plus
/// `:(top,literal,exclude)<plans rel>` (or the lint's `--exclude`) must give
/// the same answer from a subdirectory project dir and never surface a
/// committed plan file while still surfacing the same debris in `src/`.
#[cfg(unix)]
#[test]
fn usage_probe_architect_plans_rel_recipe_and_anchored_sweeps_hold_on_a_scratch_repo() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-architect-{unique}"));
    let _guard = ScratchDir(root.clone());
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/lib.rs"), "fn main() {}\n").unwrap();
    fs::write(repo.join("sub/keep.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-qb", "feat/run"]);
    fs::create_dir_all(repo.join("plans")).unwrap();
    fs::create_dir_all(repo.join("plans2")).unwrap();
    fs::write(
        repo.join("plans/TASK-001.md"),
        "# TASK-001\nahead of TASK-002 \u{2014} by design\n",
    )
    .unwrap();
    fs::write(repo.join("plans2/notes.md"), "ahead of TASK-002\n").unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "fn main() {}\n// placeholder until TASK-002 lands \u{2014} debris\n// ok \u{2014} debris-exempt: the glyph is the point\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "run"]);
    let base = git(&repo, &["merge-base", "main", "HEAD"]);
    assert_eq!(base.len(), 40, "scratch repo has a run base");
    let sub = repo.join("sub");

    // --- `<plans rel>` recipe, verbatim from the prompt ---
    let recipe = architect_quoted_command("python3 -c 'import os, sys;");
    for token in [
        "{{plans_dir}}",
        "{{project_dir}}",
        "rev-parse --show-toplevel",
    ] {
        assert!(recipe.contains(token), "recipe lost {token:?}: {recipe}");
    }
    assert!(
        !recipe.contains("merge-base"),
        "the recipe is not a second merge-base site: {recipe}"
    );
    let plans_rel = |plans_dir: &str, project_dir: &Path| -> String {
        let cmd = recipe
            .replace("{{plans_dir}}", plans_dir)
            .replace("{{project_dir}}", &project_dir.display().to_string());
        let out = sh(project_dir, &cmd);
        assert!(
            out.status.success(),
            "recipe failed for {plans_dir:?}: {out:?}"
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let outside = root.join("outside/plans");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(repo.join("docs/plans")).unwrap();
    std::os::unix::fs::symlink("docs/plans", repo.join("linkplans")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("fakeplans")).unwrap();
    std::os::unix::fs::symlink(&repo, root.join("viarepo")).unwrap();
    assert_eq!(plans_rel("plans", &repo), "plans");
    assert_eq!(
        plans_rel("../plans", &sub),
        "plans",
        "a relative plans dir resolves against the project dir, the answer is relative to the top"
    );
    assert_eq!(
        plans_rel(&repo.join("plans").display().to_string(), &sub),
        "plans"
    );
    assert_eq!(
        plans_rel(".", &repo),
        ".",
        "plans at the top -> `.` -> the flag is omitted"
    );
    assert!(
        plans_rel(&outside.display().to_string(), &repo).starts_with(".."),
        "an outside plans dir -> `..` -> the flag is omitted"
    );
    assert_eq!(
        plans_rel("linkplans", &repo),
        "docs/plans",
        "a symlinked plans dir is realpath'd to its in-repo home"
    );
    assert!(
        plans_rel("fakeplans", &repo).starts_with(".."),
        "an in-repo link to an outside dir cannot fake an inside answer"
    );
    assert_eq!(
        plans_rel("plans", &root.join("viarepo")),
        "plans",
        "a symlinked repo prefix (as macOS /tmp is) never yields ../.. noise"
    );
    fs::remove_file(repo.join("linkplans")).unwrap();
    fs::remove_file(repo.join("fakeplans")).unwrap();
    fs::remove_dir_all(repo.join("docs")).unwrap();

    // --- whole-diff sweep and the debris-exempt token grep, verbatim ---
    let sweep = architect_quoted_command("Sweep the RUN's whole diff");
    let token_grep = architect_quoted_command("| grep -n 'debris-exempt'");
    let lint = architect_quoted_command("debris.py --exclude <plans rel>");
    for (name, cmd) in [("sweep", &sweep), ("token grep", &token_grep)] {
        assert!(
            cmd.contains("-- :/ \":(top,literal,exclude)<plans rel>\""),
            "{name} lost the top-anchored exclude: {cmd}"
        );
    }
    assert!(
        lint.contains("--exclude <plans rel> {{project_dir}} $base"),
        "{lint}"
    );
    let substitute = |cmd: &str, project_dir: &Path| -> String {
        cmd.replace("{{project_dir}}", &project_dir.display().to_string())
            .replace("$base", &base)
            .replace("<plans rel>", "plans")
            .replace(
                "<agents dir>",
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("assets/agents")
                    .display()
                    .to_string(),
            )
    };
    let run = |cmd: &str, project_dir: &Path| -> (Option<i32>, String) {
        let out = sh(project_dir, &substitute(cmd, project_dir));
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).to_string(),
        )
    };

    let (code, from_root) = run(&sweep, &repo);
    assert_eq!(code, Some(0), "{from_root}");
    assert!(
        !from_root.contains("+++ b/plans/"),
        "committed plan files never reach the sweep: {from_root}"
    );
    assert!(
        from_root.contains("+++ b/plans2/"),
        "a sibling dir is not swallowed: {from_root}"
    );
    assert!(
        from_root.contains("+// placeholder until TASK-002"),
        "{from_root}"
    );
    let (_, from_sub) = run(&sweep, &sub);
    assert_eq!(
        from_sub, from_root,
        "`:/` makes the sweep project-dir independent"
    );

    let (_, tokens) = run(&token_grep, &sub);
    assert_eq!(
        tokens.lines().count(),
        1,
        "exactly the one src token (none from plans/): {tokens}"
    );
    assert!(tokens.contains("the glyph is the point"), "{tokens}");

    let (code, lint_root) = run(&lint, &repo);
    assert_eq!(code, Some(1), "{lint_root}");
    assert!(lint_root.contains("src/lib.rs:2"), "{lint_root}");
    assert!(lint_root.contains("plans2/notes.md:1"), "{lint_root}");
    assert!(!lint_root.contains("plans/TASK-001.md"), "{lint_root}");
    assert!(lint_root.contains("1 debris-exempt line(s)"), "{lint_root}");
    let (code, lint_sub) = run(&lint, &sub);
    assert_eq!(code, Some(1), "{lint_sub}");
    assert_eq!(
        lint_sub, lint_root,
        "`--exclude` is repo-top relative, so a subdirectory project dir reads the same"
    );
    let (code, unexcluded) = run(&lint.replace("--exclude <plans rel> ", ""), &repo);
    assert_eq!(code, Some(1));
    assert!(
        unexcluded.contains("plans/TASK-001.md:2"),
        "without the exclude the plan file hits, so the exclude is load-bearing: {unexcluded}"
    );

    // --- the STOP guard protects a real hazard: an empty base is an empty sweep ---
    let empty = sh(&repo, "git diff ..HEAD -- :/");
    assert!(empty.status.success(), "{empty:?}");
    assert!(
        empty.stdout.is_empty(),
        "`git diff ..HEAD` is an empty diff, which is why the base must be resolved first"
    );
    let (code, degraded) = run(
        &sweep.replace(" \":(top,literal,exclude)<plans rel>\"", ""),
        &sub,
    );
    assert_eq!(
        code,
        Some(0),
        "the exclude-omitted sweep form is still valid: {degraded}"
    );
    assert!(degraded.contains("+++ b/plans/TASK-001.md"), "{degraded}");
}

/// The debt grep is pinned as text above; this runs the step-runner's recipe
/// verbatim on a scratch repo. The `ls-files --others --exclude-standard`
/// feed into `git add -N` must make every untracked file the coder created
/// part of `git diff <base>` whether or not the coder listed it (without it
/// the sweep reads nothing new), a `.gitignore`d artefact must stay unseen,
/// the regex must match every Rust attribute and macro marker and no clean
/// line, `-n` must number the diff stream, a clean step must print
/// nothing and exit 1 (grep's no-match exit is the no-debt result), and the
/// Sisyphus twin must read the same hits from the same tree.
#[cfg(unix)]
#[test]
fn usage_probe_step_runner_debt_scan_reads_the_coders_new_files_on_a_scratch_repo() {
    if python3_missing() {
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-debt-scan-{unique}"));
    let _guard = ScratchDir(root.clone());
    fs::create_dir_all(&root).unwrap();

    let markers: Vec<String> = [
        "#[allow(",
        "#![allow(",
        "#[expect(",
        "#![expect(",
        "cfg_attr(",
        "todo!",
        "unimplemented!",
        "#[ignore",
    ]
    .map(String::from)
    .to_vec();

    // Both sweep twins call the same shared scanner: the step-runner graph
    // through its script node (a shim over the shared module), Sisyphus
    // through its `debt_scan` tool. Pin the wiring, then run the module.
    let shim = agent_file("step-runner/scripts/debt_scan.py");
    assert!(
        shim.contains(".shared") && shim.contains("debt_scan"),
        "the step-runner shim must load the shared scanner: {shim}"
    );
    let tools = agent_file("sisyphus/tools.sh");
    assert!(
        tools.contains("agents/.shared/debt_scan.py"),
        "sisyphus tools.sh must invoke the shared scanner: {tools}"
    );

    let make_repo = |name: &str| -> (std::path::PathBuf, String) {
        let repo = root.join(name);
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        fs::write(
            repo.join("src/lib.rs"),
            "fn tracked() {}\n#[allow(dead_code)] // owned by nobody, removed by the step\nfn old() {}\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        (repo, base)
    };

    // --- a step that created three files and edited a tracked one ---
    let (repo, base) = make_repo("hits");
    fs::write(repo.join("src/new.rs"), "#[allow(dead_code)]\nfn a() {}\n").unwrap();
    // One line per marker. `cfg_attr(` is debt only when it carries
    // allow/expect, so its planted line is the predicate form; a BARE one goes
    // in as the final line and must NOT be a hit.
    let planted: Vec<String> = markers
        .iter()
        .map(|m| match m.as_str() {
            "cfg_attr(" => "#[cfg_attr(not(test), allow(x".to_string(),
            other => format!("{other}x"),
        })
        .collect();
    fs::write(
        repo.join("src/more.rs"),
        format!(
            "{}\nfn clean() {{}}\n#[cfg_attr(test, derive(Debug))] // bare, not debt\n",
            planted.join("\n")
        ),
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\nfn edited() {}\n").unwrap();
    fs::write(
        repo.join("src/stray.rs"),
        "todo!() // in a file the coder never mentioned\n",
    )
    .unwrap();
    fs::write(repo.join("scratch.log"), "todo!() left by a tool\n").unwrap();

    let (code, text) = debt_scan(&root, &repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.starts_with(&format!("Debt scan (diff base: {base}): ")),
        "{text}"
    );
    let hits: Vec<&str> = text.lines().skip(1).collect();
    assert!(
        hits.iter()
            .any(|h| h.starts_with("src/new.rs:1 -- #[allow(dead_code)]")),
        "a created file is swept with its REAL position: {text}"
    );
    for (i, line) in planted.iter().enumerate() {
        assert!(
            hits.iter()
                .any(|h| *h == format!("src/more.rs:{} -- {line}", i + 1)),
            "marker line {line:?} is not matched by the scanner at its real line: {text}"
        );
    }
    assert!(
        !text.contains("fn clean"),
        "a clean added line is not a hit: {text}"
    );
    assert!(
        !text.contains("bare, not debt"),
        "a bare cfg_attr( without allow|expect is not debt: {text}"
    );
    assert!(!text.contains("fn edited"), "{text}");
    assert!(
        !text.contains("removed by the step"),
        "only ADDED lines are debt; a marker the step removed is not a hit: {text}"
    );
    assert!(
        text.contains("src/stray.rs:1 -- todo!() // in a file the coder never mentioned"),
        "a created file the coder did not list is still swept (the add -N feed is load-bearing): {text}"
    );
    assert_eq!(
        hits.len(),
        2 + planted.len(),
        "one hit per marker line, nothing else: {text}"
    );
    assert!(
        hits.iter().all(|h| {
            let (loc, _) = h.split_once(" -- ").unwrap_or(("", ""));
            loc.rsplit_once(':')
                .is_some_and(|(_, n)| n.parse::<u32>().is_ok())
        }),
        "every hit is `<file>:<line> -- <text>` with a numeric line: {text}"
    );
    // The .gitignore'd artefact stays ignored and its marker unseen.
    assert!(!text.contains("left by a tool"), "{text}");
    let status = git(&repo, &["status", "--porcelain", "--ignored"]);
    let rows: Vec<&str> = status.lines().map(str::trim_start).collect();
    assert!(rows.contains(&"!! scratch.log"), "{status}");
    assert!(
        rows.contains(&"M src/lib.rs"),
        "a tracked edit is untouched by add -N: {status}"
    );
    assert!(
        rows.contains(&"A src/new.rs")
            && rows.contains(&"A src/more.rs")
            && rows.contains(&"A src/stray.rs"),
        "every created file carries an intent-to-add entry: {status}"
    );

    // Sisyphus runs the same scanner from inside the repo (`--dir .`): same
    // hits, same order, and a second run is idempotent.
    let (twin_code, twin_text) = debt_scan(&repo, Path::new("."), &base);
    assert_eq!(twin_code, Some(0), "{twin_text}");
    assert_eq!(twin_text, text, "in-repo invocation diverges");

    // A repo whose local config forces colour: `--no-color` keeps the escape
    // sequences out of the stream the scanner parses, so the hits are found.
    git(&repo, &["config", "color.diff", "always"]);
    let (code, coloured_repo_text) = debt_scan(&root, &repo, &base);
    assert_eq!(code, Some(0), "{coloured_repo_text}");
    assert!(
        !coloured_repo_text.contains("\x1b["),
        "colour escapes reached the scanner: {coloured_repo_text:?}"
    );
    assert_eq!(
        coloured_repo_text, text,
        "`color.diff always` must not change the hits"
    );

    // --- a clean step: no created files, one clean edit -> the clean sentinel ---
    let (clean_repo, clean_base) = make_repo("clean");
    fs::write(
        clean_repo.join("src/lib.rs"),
        "fn tracked() {}\nfn also_fine() {}\n",
    )
    .unwrap();
    fs::write(
        clean_repo.join("src/fresh.rs"),
        "// a new file with nothing to own\nfn fresh() {}\n",
    )
    .unwrap();
    let (code, text) = debt_scan(&root, &clean_repo, &clean_base);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(
        text.trim(),
        format!(
            "Debt scan (diff base: {clean_base}): no hits (clean) [scanned: lint/type suppression, \
             test skip/ignore, unimplemented/todo stubs, TODO/FIXME comments]"
        ),
        "the clean sentinel is the whole report: {text}"
    );
}

/// The debt grep's `ls-files --others --exclude-standard -z | xargs -0 -r
/// git add -N --` feed is what makes "every file the coder created, listed
/// or not" true, so its edges are the recipe's edges: a file inside a brand
/// new directory, names with spaces and non-ASCII bytes (the `-z`/`-0`
/// pair), a step that created nothing (`-r` keeps `git add -N --` from
/// running with no pathspec while the tracked edit is still swept), an
/// artefact ignored through `.git/info/exclude` or an ignored directory
/// (`--exclude-standard`), and a new file the coder already staged (tracked
/// in the index, so in `git diff <base>` without `add -N`).
#[cfg(unix)]
#[test]
fn usage_probe_step_runner_debt_scan_edges_new_dirs_odd_names_no_new_files_and_ignore_sources() {
    if python3_missing() {
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-debt-scan-edges-{unique}"));
    let _guard = ScratchDir(root.clone());
    fs::create_dir_all(&root).unwrap();

    let make_repo = |name: &str| -> (std::path::PathBuf, String) {
        let repo = root.join(name);
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        (repo, base)
    };
    let sweep = |repo: &Path, base: &str| -> (Option<i32>, String, String) {
        debt_scan_full(&root, repo, base, &[])
    };

    // A new file two directories deep, one with a space in its name and one
    // with non-ASCII bytes: all three are swept, each exactly once, and the
    // hit names the LITERAL path (no octal-escaped quoting).
    let (repo, base) = make_repo("names");
    fs::create_dir_all(repo.join("src/deep/er")).unwrap();
    fs::write(
        repo.join("src/deep/er/x.rs"),
        "#[allow(dead_code)] // deep\nfn a() {}\n",
    )
    .unwrap();
    fs::write(repo.join("src/my file.rs"), "todo!() // spaced\n").unwrap();
    fs::write(
        repo.join("src/\u{fc}n\u{ef}code.rs"),
        "unimplemented!() // unicode name\n",
    )
    .unwrap();
    let (code, text, _) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    for (path, hit) in [
        ("src/deep/er/x.rs:1", "// deep"),
        ("src/my file.rs:1", "// spaced"),
        ("src/\u{fc}n\u{ef}code.rs:1", "// unicode name"),
    ] {
        assert_eq!(
            text.matches(hit).count(),
            1,
            "a created file is swept once whatever its path looks like ({hit}): {text}"
        );
        assert!(
            text.contains(&format!("{path} -- ")),
            "the hit names the literal path {path:?}: {text}"
        );
    }
    let status = git(&repo, &["status", "--porcelain"]);
    assert_eq!(
        status
            .lines()
            .filter(|l| l.trim_start().starts_with("A "))
            .count(),
        3,
        "every created file carries exactly one intent-to-add entry: {status}"
    );

    // A step that created no file but edited a tracked one: no `add -N` runs
    // (nothing untracked, no noise on stderr) and the tracked edit's marker is
    // still swept.
    let (repo, base) = make_repo("no-new-files");
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\n#![allow(unused)] // tracked edit\n",
    )
    .unwrap();
    let (code, text, err) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("src/lib.rs:2 -- #![allow(unused)] // tracked edit"),
        "{text}"
    );
    assert!(
        err.is_empty(),
        "with nothing untracked the scanner must stay silent on stderr: {err}"
    );

    // Artefacts ignored through `.git/info/exclude` and through an ignored
    // directory are neither added nor swept; the step reads clean.
    let (repo, base) = make_repo("ignore-sources");
    fs::write(repo.join(".git/info/exclude"), "scratch.rs\n").unwrap();
    fs::write(repo.join("scratch.rs"), "todo!() // info/exclude\n").unwrap();
    fs::create_dir_all(repo.join("target")).unwrap();
    fs::write(repo.join("target/gen.rs"), "todo!() // ignored dir\n").unwrap();
    fs::write(repo.join("src/fresh.rs"), "fn fresh() {}\n").unwrap();
    let (code, text, _) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("no hits (clean) [scanned: "),
        "ignored artefacts are not debt: {text}"
    );
    let status = git(&repo, &["status", "--porcelain", "--ignored"]);
    let rows: Vec<&str> = status.lines().map(str::trim_start).collect();
    assert!(rows.contains(&"!! scratch.rs"), "{status}");
    assert!(rows.contains(&"!! target/"), "{status}");
    assert!(rows.contains(&"A src/fresh.rs"), "{status}");

    // A created file the coder already staged is tracked in the index and
    // therefore in `git diff <base>` on its own; the sweep still reads it.
    let (repo, base) = make_repo("staged");
    fs::write(
        repo.join("src/staged.rs"),
        "#[ignore] // staged\nfn t() {}\n",
    )
    .unwrap();
    git(&repo, &["add", "src/staged.rs"]);
    let (code, text, _) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("src/staged.rs:1 -- #[ignore] // staged"),
        "{text}"
    );

    // A bare `cfg_attr(` with neither allow nor expect is not debt; the
    // predicate form carrying allow is.
    let (repo, base) = make_repo("cfg-attr");
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\n#[cfg_attr(test, derive(Debug))] // bare\n#[cfg_attr(not(test), allow(dead_code))] // predicate allow\n",
    )
    .unwrap();
    let (code, text, _) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        !text.contains("// bare"),
        "a bare cfg_attr is not debt: {text}"
    );
    assert!(text.contains("// predicate allow"), "{text}");

    // An added line `++ x` renders as `+++ x` inside a hunk, which only the
    // in-hunk gate keeps from being read as a new target path: the marker on
    // line 6 is still reported at src/lib.rs:6.
    let (repo, _) = make_repo("hunk-headers");
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n--y\n++x\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "seed the --y line"]);
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\n++x\n++ x\n/* a */\n/* b */\n#[allow(dead_code)] // after headers\n",
    )
    .unwrap();
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let (code, text, _) = sweep(&repo, &base);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("src/lib.rs:6 -- #[allow(dead_code)] // after headers"),
        "a `++`/`--` line inside a hunk is content, not a header: {text}"
    );

    // A repo that is not a git checkout fails OPEN: the report starts with the
    // sentinel and quotes the manual pipeline for the model to run itself. The
    // ceiling stops git from finding a checkout that encloses the temp dir.
    let plain = root.join("not-a-repo");
    fs::create_dir_all(&plain).unwrap();
    let (code, text, _) = debt_scan_full(
        &root,
        &plain,
        "HEAD",
        &[("GIT_CEILING_DIRECTORIES", root.to_str().unwrap())],
    );
    assert_eq!(
        code,
        Some(0),
        "fail-open means exit 0 with a sentinel report: {text}"
    );
    assert!(text.starts_with("DEBT_SCAN_FAILED:"), "{text}");
    assert!(
        text.contains("git ls-files --others --exclude-standard -z | xargs -0 -r git add -N --")
            && text.contains("with the fs_grep tool")
            && text.contains("never paste diff text into a shell string"),
        "the sentinel report must quote the manual pipeline and the fs_grep rule: {text}"
    );
}

/// The review-gauntlet README's debris bullet is the operator-facing twin
/// of the banned-glyph sentence: it must name every glyph family the lint's
/// `UNICODE_NEEDLES` table reports, like the three prompt twins above.
#[test]
fn review_gauntlet_readme_debris_bullet_names_every_glyph_family_the_lint_reports() {
    let readme = agent_file("review-gauntlet/README.md");
    let start = readme
        .find("- **Implementation debris is linted, not judged**")
        .expect("review-gauntlet README has the debris bullet");
    let bullet = readme[start..]
        .split("\n- **")
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let families: std::collections::BTreeSet<&str> = unicode_needle_names()
        .iter()
        .map(|name| glyph_family(name))
        .collect();
    assert!(families.len() >= 10, "{families:?}");
    for family in &families {
        assert!(
            bullet.contains(family),
            "review-gauntlet README debris bullet lacks {family:?}: {bullet}"
        );
    }
}

/// The gate's three `debris` fault arms (lint crashed, lint module
/// unavailable, malformed findings) render one blocker shape, byte for
/// byte, so a consumer matching `-- never a pass` on the debris row sees it
/// on every arm and no arm can regress to a pass-shaped line.
#[test]
fn verdict_gate_debris_fault_arms_share_one_never_a_pass_blocker_shape() {
    let gate = agent_file("review-gauntlet/scripts/verdict_gate.py");
    const ARM: &str =
        "blockers.append(f\"debris: PIPELINE-FAULT -- {debris_incomplete} -- never a pass\")";
    assert_eq!(
        gate.matches(ARM).count(),
        3,
        "the three debris fault arms must append the same blocker line"
    );
    let other_debris_faults = gate
        .lines()
        .filter(|l| l.contains("debris: PIPELINE-FAULT") && !l.contains(ARM))
        .collect::<Vec<_>>();
    assert!(
        other_debris_faults.is_empty(),
        "a debris fault line outside the shared arm shape: {other_debris_faults:?}"
    );
    for cause in [
        "debris_incomplete = debris_error.strip()",
        "debris_incomplete = f\"lint module unavailable: {e}\"",
        "debris_incomplete = f\"malformed debris_findings ({shape})\"",
    ] {
        assert!(
            gate.contains(cause),
            "verdict_gate.py lost the arm {cause:?}"
        );
    }
}

/// The debt sweep anchors a grep on `^+` lines of a `git diff` the operator's
/// git produces, so the recipe (both twins) carries `--no-color --no-ext-diff`:
/// a repo whose config forces colour would wrap every `+` in an escape, and a
/// `diff.external` driver would replace the diff body with whatever that tool
/// prints (which can both hide every real marker and forge one). Under both
/// settings at once the step-runner recipe and the sisyphus twin must read
/// the same hits as a plain repo, with no escape byte and no driver output.
/// The architect's `debris-exempt` token grep is a third anchored grep over
/// the same kind of stream and must hold under the same config.
#[cfg(unix)]
#[test]
fn usage_probe_debt_scan_and_architect_token_grep_hold_under_colour_and_an_external_differ() {
    if python3_missing() {
        return;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-debt-scan-hostile-{unique}"));
    let _guard = ScratchDir(root.clone());
    fs::create_dir_all(&root).unwrap();

    let token_grep = architect_quoted_command("| grep -n 'debris-exempt'");

    // An external differ whose output is itself a forged `+todo!()` line: with
    // `--no-ext-diff` dropped the scanner would report this line and none of
    // the real markers, so the probe is RED-capable in both directions.
    let differ = root.join("ext-diff.sh");
    fs::write(
        &differ,
        "#!/bin/sh\necho '+todo!() // EXTERNAL DIFFER RAN'\necho '+// debris-exempt EXTERNAL DIFFER RAN'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&differ, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let make_repo = |name: &str| -> (std::path::PathBuf, String) {
        let repo = root.join(name);
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        (repo, base)
    };
    let hostile = |repo: &Path| {
        git(repo, &["config", "color.diff", "always"]);
        git(repo, &["config", "color.ui", "always"]);
        git(
            repo,
            &["config", "diff.external", &differ.display().to_string()],
        );
    };
    let text_of = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).to_string();

    // --- the debt scan: a tracked edit and a created file, both with markers ---
    let (repo, base) = make_repo("debt");
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\n#[allow(dead_code)] // tracked edit\nfn y() {}\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/new.rs"),
        "unimplemented!() // created file\n",
    )
    .unwrap();
    let (_, plain) = debt_scan(&root, &repo, &base);
    assert!(
        plain.contains("src/lib.rs:2 -- #[allow(dead_code)] // tracked edit")
            && plain.contains("src/new.rs:1 -- unimplemented!() // created file"),
        "control: a plain repo yields both hits: {plain}"
    );

    hostile(&repo);
    // Without the flags git would hand the scanner a coloured, driver-written
    // stream: pin that this repo's config really does both, so the asserts
    // below are load-bearing.
    let raw = sh(&repo, &format!("git diff {base}"));
    let raw_text = text_of(&raw);
    assert!(
        raw_text.contains("EXTERNAL DIFFER RAN") && !raw_text.contains("// tracked edit"),
        "fixture: diff.external must replace the diff body: {raw_text:?}"
    );
    let coloured = sh(&repo, &format!("git diff --no-ext-diff {base}"));
    assert!(
        text_of(&coloured).contains("\x1b["),
        "fixture: color.diff=always must colour the stream: {:?}",
        text_of(&coloured)
    );

    for (name, (code, text)) in [
        ("from outside the repo", debt_scan(&root, &repo, &base)),
        (
            "from inside the repo",
            debt_scan(&repo, Path::new("."), &base),
        ),
    ] {
        assert_eq!(code, Some(0), "{name}: {text}");
        assert!(
            !text.contains("\x1b["),
            "{name}: colour escapes reached the scanner: {text:?}"
        );
        assert!(
            !text.contains("EXTERNAL DIFFER RAN"),
            "{name}: the external differ's output reached the scanner: {text}"
        );
        assert_eq!(
            text, plain,
            "{name}: colour and an external differ must not change the hits"
        );
    }

    // --- the architect's debris-exempt token grep over a committed run ---
    let (repo, base) = make_repo("tokens");
    fs::create_dir_all(repo.join("plans")).unwrap();
    fs::write(
        repo.join("plans/TASK-001.md"),
        "// debris-exempt in the plans dir\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\nconst DASH: &str = \"\\u{2014}\"; // debris-exempt the glyph is the point\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "run"]);
    let token_cmd = token_grep
        .replace("{{project_dir}}", &repo.display().to_string())
        .replace("$base", &base)
        .replace("<plans rel>", "plans");
    let plain = text_of(&sh(&repo, &token_cmd));
    assert_eq!(plain.lines().count(), 1, "control: one src token: {plain}");
    hostile(&repo);
    let out = sh(&repo, &token_cmd);
    let text = text_of(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!text.contains("\x1b["), "{text:?}");
    assert!(!text.contains("EXTERNAL DIFFER RAN"), "{text}");
    assert_eq!(
        text, plain,
        "the token grep must read the same line under hostile config"
    );
    assert!(text.contains("the glyph is the point"), "{text}");
}

/// Resolving a debt hit to its `<file:line>` goes through the `fs_grep` tool
/// with the hit text as the pattern argument: diff text is never pasted into
/// a shell string. Both sweep twins say so, and no prompt in the chain keeps
/// a `git grep`/`grep -F` recipe that would take the pasted text instead.
#[test]
fn debt_sweep_twins_resolve_fallback_hits_with_the_fs_grep_tool_and_no_prompt_keeps_a_shell_grep_recipe()
 {
    // The common path needs no resolution: the scanner reports real
    // `<file>:<line>` positions. The MANUAL fallback (quoted by the scanner on
    // DEBT_SCAN_FAILED and seeded as the step-runner's initial-state default)
    // numbers the DIFF, so there the rule still holds: resolve through the
    // `fs_grep` tool with the hit text as the pattern, never a shell string.
    let scanner_fallback = agent_file(".shared/debt_scan.py");
    let graph = agent_file("step-runner/graph.yaml");
    let graph_default = graph
        .split("debt_hits: 'DEBT_SCAN_FAILED")
        .nth(1)
        .and_then(|rest| rest.split("\n  needs_independent_review").next())
        .expect("step-runner graph seeds the DEBT_SCAN_FAILED default");
    for (what, text) in [
        ("debt_scan.py fallback", scanner_fallback.as_str()),
        ("step-runner initial-state default", graph_default),
    ] {
        for needle in [
            "with the fs_grep tool",
            "is its pattern",
            "never paste diff text into a shell string",
            "keep only matches in files the diff touched",
        ] {
            assert!(text.contains(needle), "{what} lost {needle:?}: {text}");
        }
    }
    // Both sweep twins point the model at that tool for the fallback.
    for (rel, span_start) in [
        ("step-runner/graph.yaml", "5. Debt sweep."),
        (
            "sisyphus/instructions.md",
            "### Debt and decisions after a coder returns",
        ),
    ] {
        let text = agent_file(rel);
        let start = text
            .find(span_start)
            .unwrap_or_else(|| panic!("{rel} lost its debt sweep span {span_start:?}"));
        let span = &text[start..];
        let span = &span[..span.find("env-gated or opt-in test").unwrap_or(span.len())];
        assert!(
            span.contains("with the `fs_grep` tool"),
            "{rel} debt sweep lost its fs_grep pointer: {span}"
        );
        assert!(
            span.contains("DEBT_SCAN_FAILED"),
            "{rel} debt sweep must name the fail-open sentinel: {span}"
        );
        assert!(
            !span.contains("git grep") && !span.contains("grep -nF") && !span.contains("grep -F"),
            "{rel} debt sweep still carries a shell grep over pasted hit text: {span}"
        );
    }
    for rel in [
        "step-runner/graph.yaml",
        "step-runner/README.md",
        "sisyphus/instructions.md",
        "architect/instructions.md",
        "coder/graph.yaml",
        ".shared/debt_scan.py",
    ] {
        let text = agent_file(rel);
        assert!(
            !text.contains("git grep -nF") && !text.contains("grep -nF '"),
            "{rel} keeps a fixed-string shell grep that interpolates hit text"
        );
    }
}

/// The architect's run-closing hygiene pass reads the RUN's whole diff with
/// its own eyes (not through a grep), so that `git diff` needs the same
/// `--no-color --no-ext-diff` the token grep beside it carries: under
/// `color.diff=always` the model would read escape bytes, and under a
/// `diff.external` driver it would read the driver's output in place of the
/// diff. Under both at once the scraped sweep must print the plain repo's
/// diff byte for byte -- the `src/` change present, the committed plan file
/// excluded, no escape, no driver text -- and exit 0.
#[cfg(unix)]
#[test]
fn usage_probe_architect_whole_diff_sweep_holds_under_colour_and_an_external_differ() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("coyote-debris-whole-diff-hostile-{unique}"));
    let _guard = ScratchDir(root.clone());
    fs::create_dir_all(&root).unwrap();

    // Anchored on the prose, not on the flags, so a dropped flag reaches the
    // scenario below as a behavioural failure rather than a scrape panic.
    let sweep = architect_quoted_command("Sweep the RUN's whole diff");
    assert!(
        sweep.contains("$base..HEAD") && sweep.contains("<plans rel>"),
        "the whole-diff sweep spans the run and excludes the plans dir: {sweep}"
    );

    let differ = root.join("ext-diff.sh");
    fs::write(
        &differ,
        "#!/bin/sh\necho '+todo!() // EXTERNAL DIFFER RAN'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&differ, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let repo = root.join("run");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("plans")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/lib.rs"), "fn tracked() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(
        repo.join("src/lib.rs"),
        "fn tracked() {}\nfn added_in_the_run() {} // RUN CHANGE\n",
    )
    .unwrap();
    fs::write(
        repo.join("plans/TASK-001.md"),
        "# plan text // PLAN CHANGE\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "run"]);

    let sweep_cmd = sweep
        .replace("{{project_dir}}", &repo.display().to_string())
        .replace("$base", &base)
        .replace("<plans rel>", "plans");
    let text_of = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).to_string();
    let control = sh(&repo, &sweep_cmd);
    let plain = text_of(&control);
    assert_eq!(control.status.code(), Some(0), "{control:?}");
    assert!(
        plain.contains("+fn added_in_the_run() {} // RUN CHANGE"),
        "control: the run's src change is in the sweep: {plain}"
    );
    assert!(
        !plain.contains("PLAN CHANGE") && !plain.contains("plans/TASK-001.md"),
        "control: the committed plan file is excluded: {plain}"
    );

    git(&repo, &["config", "color.diff", "always"]);
    git(&repo, &["config", "color.ui", "always"]);
    git(
        &repo,
        &["config", "diff.external", &differ.display().to_string()],
    );
    // Pin that this config really does both, so the asserts are load-bearing.
    let raw = text_of(&sh(&repo, &format!("git diff {base}..HEAD")));
    assert!(
        raw.contains("EXTERNAL DIFFER RAN") && !raw.contains("RUN CHANGE"),
        "fixture: diff.external must replace the diff body: {raw:?}"
    );
    let coloured = text_of(&sh(&repo, &format!("git diff --no-ext-diff {base}..HEAD")));
    assert!(
        coloured.contains("\x1b["),
        "fixture: colour forced: {coloured:?}"
    );

    let out = sh(&repo, &sweep_cmd);
    let text = text_of(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        !text.contains("\x1b["),
        "colour escapes reached the architect: {text:?}"
    );
    assert!(
        !text.contains("EXTERNAL DIFFER RAN"),
        "the external differ's output reached the architect: {text}"
    );
    assert_eq!(
        text, plain,
        "the whole-diff sweep must read the same diff under hostile config"
    );
}
