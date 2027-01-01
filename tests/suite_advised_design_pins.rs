//! Pins the advised-design step of the architect's planning flow and the
//! skills that define and audit it: the explore lanes report the repo's
//! patterns, oracle drafts the PLAN's `## Advised design` section once for
//! every plan (`nothing to advise -- <reason>` for a small one), both plan
//! gates check it is grounded, Phase D slices it into every task's index.md
//! and checks the slices, the Sisyphus spawn passes the task's block on as
//! guidance, and Phase E logs a deviation line as a `design-decision`.
//!
//! It also pins how the advised design reaches the coder: Sisyphus asks its
//! explore lanes for the repo's patterns, uses a brief's block as given or,
//! for a change it judges not small, has oracle draft one once, passes it in
//! the coder template's `## ADVISED DESIGN` section and carries deviation
//! lines under `Design decisions:`. The coder discloses every new pattern
//! regardless of the advised design, treats the block as tier-1 precedent,
//! records every deviation under its `Design:` heading, and both its
//! self-review and the self-review's fault path carry those lines into
//! `design_notes`; the coder README documents the line.
//!
//! Finally it pins how the design retrospective reviews the finished change
//! against the advised design: the optional `Advised design` and `Recorded
//! deviations` inputs, the drift, design-flaw and unverified findings in
//! place of a fresh design, the item field that labels each finding, and the
//! README's account of them. The spawn templates that pass both inputs are
//! pinned in design_retrospective_lane.rs.
//!
//! The architect and Sisyphus prose applies in every mode, so it must sit
//! outside the `<!-- when:` blocks.

use std::fs;
use std::ops::Range;
use std::path::Path;

fn asset_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn agent_file(rel: &str) -> String {
    asset_file(&format!("agents/{rel}"))
}

fn skill_file(name: &str) -> String {
    asset_file(&format!("skills/{name}/SKILL.md"))
}

/// `text` with every whitespace run collapsed to one space, so a sentence a
/// prompt hard-wraps is matched as prose.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn assert_section_anchors(what: &str, text: &str, anchors: &[&str]) {
    let prose = flat(text);
    for anchor in anchors {
        assert!(prose.contains(anchor), "{what} lost anchor {anchor:?}");
    }
}

const WHEN_OPEN: &str = "<!-- when:";
const WHEN_CLOSE: &str = "<!-- end -->";

/// Up to 60 bytes of `text` starting at `at` (or ending there, when
/// `before`), widened to char boundaries, for naming a spot in a panic.
fn excerpt(text: &str, at: usize, before: bool) -> &str {
    let (mut from, mut to) = if before {
        (at.saturating_sub(60), at)
    } else {
        (at, (at + 60).min(text.len()))
    };
    while !text.is_char_boundary(from) {
        from -= 1;
    }
    while !text.is_char_boundary(to) {
        to += 1;
    }
    &text[from..to]
}

/// The outermost `<!-- when:` ... `<!-- end -->` blocks of `text`, nested
/// blocks folded into the one that holds them.
fn conditional_blocks(text: &str, rel: &str) -> Vec<Range<usize>> {
    let mut markers: Vec<(usize, bool)> = text
        .match_indices(WHEN_OPEN)
        .map(|(i, _)| (i, true))
        .chain(text.match_indices(WHEN_CLOSE).map(|(i, _)| (i, false)))
        .collect();
    markers.sort_unstable();
    let mut blocks = Vec::new();
    let mut depth = 0usize;
    let mut open = 0;
    for (at, opens) in markers {
        if opens {
            if depth == 0 {
                open = at;
            }
            depth += 1;
        } else {
            depth = depth.checked_sub(1).unwrap_or_else(|| {
                panic!(
                    "{rel}: the {WHEN_CLOSE} after {:?} closes no block",
                    excerpt(text, at, true)
                )
            });
            if depth == 0 {
                blocks.push(open..at);
            }
        }
    }
    assert_eq!(
        depth,
        0,
        "{rel}: unclosed conditional block {:?}",
        excerpt(text, open, false)
    );
    blocks
}

/// Asserts each anchor is found in the flattened `rel` and that every
/// occurrence lies outside every `<!-- when:` ... `<!-- end -->` block.
fn assert_outside_conditional_blocks(rel: &str, anchors: &[&str]) {
    let prose = flat(&agent_file(rel));
    let blocks = conditional_blocks(&prose, rel);
    assert!(
        !blocks.is_empty(),
        "{rel} has no conditional blocks to check"
    );
    for anchor in anchors {
        let hits: Vec<usize> = prose.match_indices(anchor).map(|(i, _)| i).collect();
        assert!(!hits.is_empty(), "{rel} lost anchor {anchor:?}");
        for (n, at) in hits.into_iter().enumerate() {
            if let Some(block) = blocks.iter().find(|b| b.contains(&at)) {
                panic!(
                    "occurrence {} of {anchor:?} in {rel} sits inside the conditional block {:?}; \
                     it must sit outside every conditional block",
                    n + 1,
                    excerpt(&prose, block.start, false)
                );
            }
        }
    }
}

#[test]
fn conditional_blocks_fold_nesting_into_the_outer_block() {
    let text = "<!-- when:x --> o <!-- when:y --> i <!-- end --> tail <!-- end --> after";
    let blocks = conditional_blocks(text, "fixture");
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    let block = &text[blocks[0].clone()];
    assert!(
        block.contains(" tail "),
        "the text after a nested block's end stays inside the outer block: {block:?}"
    );
    assert!(!block.contains("after"), "{block:?}");
}

#[test]
#[should_panic(expected = "closes no block")]
fn conditional_blocks_reject_an_end_without_an_open() {
    conditional_blocks("a <!-- end --> b", "fixture");
}

#[test]
#[should_panic(expected = "unclosed conditional block")]
fn conditional_blocks_reject_an_open_without_an_end() {
    conditional_blocks("a <!-- when:x --> b", "fixture");
}

const ARCHITECT: &str = "architect/instructions.md";
const PHASE_B: &str = "### Phase B";
const PHASE_C: &str = "### Phase C";
const GATE_1: &str = "**Gate 1";
const GATE_2: &str = "**Gate 2";
const PHASE_D: &str = "### Phase D";
const PHASE_E: &str = "### Phase E";
const SPAWN_CONTEXT: &str = "## CONTEXT\n   Quality bar:";
const SPAWN_CONTEXT_END: &str = "\n   \"\n   ```\n";

const PHASE_B_ANCHORS: [&str; 15] = [
    "with Problem, Scope, Approach, Advised design, Alternatives,",
    "Each explore lane also reports the repo's existing patterns and structure in the areas the \
     plan touches, each with a file:line example.",
    "Spawn `oracle` ONCE to draft the PLAN's `## Advised design` section",
    "the module and boundary shape, the patterns to follow (the repo's own patterns first, each \
     cited file:line), and any new pattern with its justification.",
    "Draft the ## Advised design section for the plan at",
    "No speculative abstractions",
    "(an abstraction with one user, a layer for a hypothetical future). Then load the",
    "codebase-design skill and do a high-level design pattern analysis of the whole planned \
     change,",
    "line each with the reason. Return the section as markdown.",
    "The draft includes a **high-level design pattern analysis** done up front, so the \
     run-closing design retrospective (Phase F) has nothing left to find.",
    "The analysis covers the whole plan, not task by task: duplication and leaky seams usually \
     span tasks.",
    "Write oracle's draft into the PLAN as its `## Advised design` section, replacing any text \
     the design-session pass wrote there.",
    "One draft, not an open loop",
    "Every plan carries the section: for a small or docs-only plan its body may be `nothing to \
     advise -- <reason>`, one line, and each task block then says the same.",
    "When a research burst's lanes are likely to feed each other, run it in **team mode**",
];

const GATE_1_ANCHORS: [&str; 2] = [
    "its ## Advised design is grounded in the code, not speculative: every cited pattern exists at",
    "every new pattern carries a justification tied to the change.",
];

const GATE_2_ANCHORS: [&str; 3] = [
    "Check that its ## Advised design is grounded in the code, not speculative, and",
    "prefers the repo's own patterns, and that it records a high-level design pattern analysis of",
    "planned and neither addressed nor rejected with a reason.",
];

const PHASE_D_ANCHORS: [&str; 4] = [
    "Every task's `index.md` also carries a short `## Advised design` block derived from the \
     PLAN's `## Advised design` section: only what applies to that task",
    "(the patterns and boundaries it touches, with their file:line citations).",
    "Before the first Phase E spawn, check every task block against the PLAN section: its \
     citations are copied verbatim, it adds nothing the section does not say, and it carries \
     only what that task touches.",
    "The Phase C gates ran before materialization, so this is the check on the slices.",
];

const SPAWN_CONTEXT_ANCHORS: [&str; 3] = [
    "The index.md body's ## Advised design section is guidance for the coder, not a hard rule: \
     pass it verbatim in your coder template's ## ADVISED DESIGN section;",
    "the coder follows it unless the code forces a deviation and records the deviation with its \
     reason.",
    "Omit this sentence when the task has no such section.",
];

const PHASE_E_DECISIONS_ANCHORS: [&str; 1] = [
    "A `deviated from advised design -- <what> -- <reason>` line under that heading is a decision \
     like the rest: copy it verbatim as a `design-decision` line.",
];

#[test]
fn architect_drafts_the_advised_design_in_phase_b() {
    let text = agent_file(ARCHITECT);
    let phase_b = section(&text, PHASE_B, PHASE_C);
    assert_section_anchors("architect Phase B", phase_b, &PHASE_B_ANCHORS);
    let team_mode = phase_b
        .find("**team mode**")
        .expect("Phase B describes team mode");
    let oracle = phase_b
        .find("Spawn `oracle` ONCE")
        .expect("Phase B spawns oracle");
    assert!(
        team_mode < oracle,
        "the team-mode paragraph stays with the explore fan-out, before the oracle draft"
    );
}

#[test]
fn architect_gates_check_the_advised_design_is_grounded() {
    let text = agent_file(ARCHITECT);
    let gate_1 = section(&text, GATE_1, GATE_2);
    assert_section_anchors("architect Gate 1 prompt", gate_1, &GATE_1_ANCHORS);
    let gate_2 = section(&text, GATE_2, PHASE_D);
    assert_section_anchors("architect Gate 2 prompt", gate_2, &GATE_2_ANCHORS);
}

#[test]
fn architect_materializes_and_checks_an_advised_design_block_per_task() {
    let text = agent_file(ARCHITECT);
    let phase_d = section(&text, PHASE_D, PHASE_E);
    assert_section_anchors("architect Phase D", phase_d, &PHASE_D_ANCHORS);
}

#[test]
fn architect_logs_a_deviation_line_as_a_design_decision() {
    let text = agent_file(ARCHITECT);
    let phase_e = section(&text, PHASE_E, "**Execution mode");
    assert_section_anchors(
        "architect Phase E task completion",
        phase_e,
        &PHASE_E_DECISIONS_ANCHORS,
    );
}

#[test]
fn architect_spawn_context_carries_the_block_once_as_guidance() {
    let text = agent_file(ARCHITECT);
    let context = section(&text, SPAWN_CONTEXT, SPAWN_CONTEXT_END);
    assert_section_anchors(
        "architect Sisyphus spawn CONTEXT",
        context,
        &SPAWN_CONTEXT_ANCHORS,
    );
    assert!(
        !context.contains("<paste the task's ## Advised design block"),
        "the index.md body paste already carries the block; it must not be pasted twice"
    );
}

#[test]
fn architect_advised_design_prose_sits_outside_every_conditional_block() {
    let anchors: Vec<&str> = PHASE_B_ANCHORS
        .iter()
        .chain(&GATE_1_ANCHORS)
        .chain(&GATE_2_ANCHORS)
        .chain(&PHASE_D_ANCHORS)
        .chain(&SPAWN_CONTEXT_ANCHORS)
        .chain(&PHASE_E_DECISIONS_ANCHORS)
        .copied()
        .collect();
    assert_outside_conditional_blocks(ARCHITECT, &anchors);
}

#[test]
fn design_session_grounds_proposes_and_defines_the_advised_design() {
    let text = skill_file("design-session");
    let step_1 = section(&text, "## Step 1", "## Step 2");
    assert_section_anchors(
        "design-session Step 1",
        step_1,
        &["neighboring examples of the patterns to follow (note each with its file:line)"],
    );
    let step_2 = section(&text, "## Step 2", "## Quality bar round");
    assert_section_anchors(
        "design-session Step 2",
        step_2,
        &[
            "- **Advised design**: the module and boundary shape and the patterns the \
             implementers should follow, from the pattern examples Step 1 collected",
            "The section is always present; a small or docs-only plan says `nothing to advise -- \
             <reason>`.",
        ],
    );
    let step_3 = section(&text, "## Step 3", "## Anti-patterns");
    assert!(
        step_3.contains("## Approach\n## Advised design\n## Alternatives considered"),
        "the PLAN template must list ## Advised design after ## Approach"
    );
    assert_section_anchors(
        "design-session Step 3",
        step_3,
        &[
            "`## Advised design` is the design the implementers are advised to follow",
            "the repo's own patterns first, each cited by file:line; a pattern the repo does \
             not yet have is marked new and carries its justification instead",
            "Every new pattern is justified by this change itself; no speculative abstractions",
            "as guidance rather than a hard rule.",
            "The section is always present: for a small or docs-only plan its body may be \
             `nothing to advise -- <reason>`, one line, and each task block then says the same.",
        ],
    );
    assert!(
        !step_3.contains("where it can be seen"),
        "every cited pattern carries a file:line, with no carve-out"
    );
}

#[test]
fn task_tracking_index_schema_always_carries_the_advised_design() {
    let text = skill_file("task-tracking");
    let schema = section(&text, "## index.md schema", "## log.md conventions");
    assert!(
        schema.contains("\n## Advised design\n"),
        "the index.md schema must carry an ## Advised design section"
    );
    assert_section_anchors(
        "task-tracking index.md schema",
        schema,
        &[
            "Always present in a task materialized from a plan that has an `## Advised design` \
             section.",
            "each with its file:line citation;",
            "`nothing to advise -- <reason>` is a valid body.",
            "guidance the implementer follows unless the code forces a deviation; a deviation is \
             recorded with its reason",
            "as a `deviated from advised design -- <what> -- <reason>` line under the \
             implementer's `Design:` heading, which the orchestrator logs as a `design-decision` \
             entry.",
        ],
    );
    let log = section(&text, "## log.md conventions", "## Numbering");
    assert_section_anchors(
        "task-tracking log.md conventions",
        log,
        &[
            "`diverged` means the task diverged from its plan steps; a deviation from the advised \
           design is a `design-decision` entry instead.",
            "and `advised-design` (Sisyphus's record of whether its advised-design step ran, was \
             skipped as small, or used the brief's block).",
        ],
    );
}

#[test]
fn plan_gatekeeping_audits_the_advised_design_as_category_12() {
    let text = skill_file("plan-gatekeeping");
    let manifest = section(&text, "## The manifest", "## Pointer verification");
    assert_section_anchors(
        "plan-gatekeeping manifest",
        manifest,
        &[
            "| 12 | **Advised design** |",
            "Does every cited pattern's file:line exist and actually show that pattern (verify \
             with the read-only tools)?",
            "Does every new pattern carry a justification tied to the change?",
            "Is anything speculative (an abstraction with one user, a layer for a hypothetical \
             future)?",
            "For category 12 specifically: the section belongs to design-session \
             `PLAN-<slug>.md` files; a step plan authored to `plan-authoring` has no such section \
             and gets no finding for it.",
            "In a `PLAN-<slug>.md`, an ungrounded or wrong citation, or an unjustified new \
             pattern, is BLOCKING;",
            "a missing Advised design section is BLOCKING; a section whose body is `nothing to \
             advise -- <reason>` is fine.",
        ],
    );
    let intro = section(
        &text,
        "You are NOT reviewing the approach",
        "## The answer-or-pointer",
    );
    assert_section_anchors(
        "plan-gatekeeping scope",
        intro,
        &[
            "The one exception is the `## Advised design` section (category 12): it is the one \
             place where the design is the subject, judged only on grounding, repo precedent and \
             speculation.",
        ],
    );
    let anti_patterns = section(&text, "- Sealing a plan because", "## Micro-grain addendum");
    assert_section_anchors(
        "plan-gatekeeping anti-patterns",
        anti_patterns,
        &[
            "Re-reviewing executability/approach: that is `plan-review`'s lane, except category \
             12's grounding and speculation checks, which both plan gates run by design.",
        ],
    );
}

#[test]
fn plan_review_checks_the_advised_design() {
    let text = skill_file("plan-review");
    let checklist = section(&text, "## Review checklist", "## Verdict format");
    assert_section_anchors(
        "plan-review checklist",
        checklist,
        &[
            "### 8. Advised design",
            "The section holds the module and boundary shape plus the patterns to follow, the \
             repo's own first and each cited by file:line; a new pattern is marked new and \
             carries its justification.",
            "Every `PLAN-<slug>.md` (the design-session schema) carries it, so an absent section \
             there is a complaint; a body of `nothing to advise -- <reason>` is fine for a small \
             or docs-only plan.",
            "A step plan authored to `plan-authoring` has no such section and gets no complaint \
             for it.",
            "Is the `## Advised design` section grounded?",
            "Does it prefer repo precedent?",
            "a new pattern without a justification tied to this change",
            "When task files exist (a review run after materialization), does each task's \
             `## Advised design` block match the PLAN section",
        ],
    );
    let scope = section(&text, "## Scope discipline", "## Micro-grain addendum");
    assert_section_anchors(
        "plan-review Scope discipline",
        scope,
        &[
            "- The `## Advised design` section is the one place where the design is the subject, \
             judged only on grounding, repo precedent and speculation (section 8).",
        ],
    );
    let anti_patterns = &text[text
        .find("## Anti-patterns")
        .expect("plan-review anti-patterns")..];
    assert_section_anchors(
        "plan-review anti-patterns",
        anti_patterns,
        &[
            "- Redesigning the author's approach in your complaints (the `## Advised design` \
             section is the one place where the design is the subject, judged only on grounding, \
             repo precedent and speculation)",
        ],
    );
}

const SISYPHUS: &str = "sisyphus/instructions.md";
const SISYPHUS_PLANNING: &str = "### Advised design (planning, before the first coder spawn)";
const SISYPHUS_ORACLE_PENDING: &str = "### Never deliver an answer with Oracle pending";
const SISYPHUS_TEMPLATE: &str = "### Coder delegation format (MANDATORY)";
const SISYPHUS_CONTINUITY: &str = "### Session continuity";
const SISYPHUS_DEBT: &str = "### Debt and decisions after a coder returns";
const SISYPHUS_COMMENT_HYGIENE: &str = "### Comment hygiene over the final diff";

const SISYPHUS_FAN_OUT_ANCHORS: [&str; 1] = [
    "When you fan out explore lanes for an implementation task that is not small (your own \
     judgement of its size), ask them to also report the repo's existing patterns and structure \
     in the areas the change touches, each with a file:line example.",
];

const SISYPHUS_PLANNING_ANCHORS: [&str; 11] = [
    "Before the first coder spawn or your own first edit of an implementation task, settle the \
     design the coder is advised to follow.",
    "When the brief already carries an `## Advised design` block (an architect-driven task), use \
     it as given and do not redraft it: pass it in the delegation template's `## ADVISED DESIGN` \
     section.",
    "skip this step only when the change is small by your own judgement of its size; there is no \
     threshold and no keyword list.",
    "Use the patterns and structure the Phase 4 explore lanes reported for the touched areas (you \
     asked for them when you fanned the lanes out)",
    "or, when you did not fan lanes out, the patterns you read yourself, each with its file:line \
     example.",
    "Spawn `oracle` ONCE to draft an advised design from those findings: the module and boundary \
     shape, the patterns to follow (the repo's own patterns first, each cited file:line), and any \
     new pattern with its justification.",
    "Repo precedent comes first, no speculative abstractions, and a new pattern must be justified \
     by this change itself.",
    "One draft, not a loop",
    "Keep the draft in the task's todo item or run-state memory so it survives context compression",
    "Record under an `Advised design:` heading in your final report, and in the task log as an \
     `advised-design` entry when you may edit task files,",
    "whether the step ran, was skipped as small, or used the brief's block.",
];

const SISYPHUS_TEMPLATE_ANCHORS: [&str; 4] = [
    "[Omit this section when there is no advised design.]",
    "Guidance for you, not a hard rule: follow it unless the code forces a deviation",
    "record each deviation with its reason as a `deviated from advised design -- <what> -- \
     <reason>` line under your summary's `Design:` heading.",
    "<the advised design block verbatim>",
];

const SISYPHUS_DEBT_ANCHORS: [&str; 1] = [
    "A `deviated from advised design -- <what> -- <reason>` line in the block is a decision like \
     the rest: it is carried verbatim under `Design decisions:`.",
];

/// The coder graph node `name`, from its `  name:` heading to the heading of
/// the node declared after it.
fn coder_node<'a>(graph: &'a str, name: &str, next: &str) -> &'a str {
    section(graph, &format!("\n  {name}:\n"), &format!("\n  {next}:\n"))
}

#[test]
fn sisyphus_asks_its_explore_lanes_for_the_repo_patterns() {
    let text = agent_file(SISYPHUS);
    let research = section(&text, "## Phase 4", "### The wait protocol");
    assert_section_anchors(
        "sisyphus Phase 4 fan-out",
        research,
        &SISYPHUS_FAN_OUT_ANCHORS,
    );
}

#[test]
fn sisyphus_plans_an_advised_design_before_the_first_coder_spawn() {
    let text = agent_file(SISYPHUS);
    let implementation_gate = section(&text, "## Phase 5", "## Phase 6");
    let planning = section(
        implementation_gate,
        SISYPHUS_PLANNING,
        SISYPHUS_ORACLE_PENDING,
    );
    assert_section_anchors(
        "sisyphus advised design planning",
        planning,
        &SISYPHUS_PLANNING_ANCHORS,
    );
}

#[test]
fn sisyphus_coder_template_carries_the_advised_design_as_guidance() {
    let text = agent_file(SISYPHUS);
    let template = section(&text, SISYPHUS_TEMPLATE, SISYPHUS_CONTINUITY);
    let advised = section(template, "\n## ADVISED DESIGN\n", "\n## CONTEXT\n");
    assert!(
        section(template, "\n## MUST NOT DO\n", "\n## CONTEXT\n").contains("\n## ADVISED DESIGN\n"),
        "the coder template's ## ADVISED DESIGN section sits between MUST NOT DO and CONTEXT"
    );
    assert_section_anchors(
        "sisyphus coder template ## ADVISED DESIGN",
        advised,
        &SISYPHUS_TEMPLATE_ANCHORS,
    );
}

#[test]
fn sisyphus_carries_advised_design_deviations_under_design_decisions() {
    let text = agent_file(SISYPHUS);
    let debt = section(&text, SISYPHUS_DEBT, SISYPHUS_COMMENT_HYGIENE);
    assert_section_anchors("sisyphus debt and decisions", debt, &SISYPHUS_DEBT_ANCHORS);
}

#[test]
fn sisyphus_batch_task_reports_its_advised_design() {
    let text = agent_file(SISYPHUS);
    let batch = section(
        &text,
        "<!-- when:review_cadence=batch -->",
        "<!-- when:review_cadence!=batch -->",
    );
    assert_section_anchors(
        "sisyphus batch-cadence final-report contract",
        batch,
        &[
            "(FOLLOW-UPS, Debt left behind, Debris exemptions, Design decisions, Advised design, \
           Comment hygiene)",
        ],
    );
}

#[test]
fn sisyphus_advised_design_prose_sits_outside_every_conditional_block() {
    let anchors: Vec<&str> = SISYPHUS_FAN_OUT_ANCHORS
        .iter()
        .chain(&SISYPHUS_PLANNING_ANCHORS)
        .chain(&SISYPHUS_TEMPLATE_ANCHORS)
        .chain(&SISYPHUS_DEBT_ANCHORS)
        .copied()
        .collect();
    assert_outside_conditional_blocks(SISYPHUS, &anchors);
}

#[test]
fn coder_plan_discloses_new_patterns_and_names_planned_deviations() {
    let graph = agent_file("coder/graph.yaml");
    let analyze = coder_node(&graph, "analyze_request", "analyze_fault");
    assert_section_anchors(
        "coder analyze_request",
        analyze,
        &[
            "A pattern new to this repo is named there even when the advised design proposes it: \
             the advised design excuses nothing from disclosure.",
            "the `Design:` clause also names each planned deviation inline, in the form \
             `deviated from advised design -- <what> -- <reason>`, with `; ` between entries, so \
             `plan_summary` stays one line.",
            "The implementer still re-states each deviation on its own line under its summary's \
             `Design:` heading.",
            "Omit the clause only when the approach introduces no pattern new to this repo and \
             departs from no advised design.",
            "ending with a `Design:` clause when the approach introduces a pattern new to this \
             repo or departs from an advised design",
        ],
    );
    assert!(
        !flat(analyze).contains("only follows precedent and the advised design"),
        "following the advised design must not excuse a new pattern from the Design: clause"
    );
}

#[test]
fn coder_structure_rule_treats_the_advised_design_as_precedent() {
    let graph = agent_file("coder/graph.yaml");
    let implement = coder_node(&graph, "implement", "implement_fault");
    let rule_11 = section(
        implement,
        "11. Structure follows the repo:",
        "12. Tests listed",
    );
    assert_section_anchors(
        "coder implement rule 11",
        rule_11,
        &[
            "An `## ADVISED DESIGN` or `## Advised design` block in the brief is guidance: follow \
             it, and the repo patterns it cites count as tier-1 precedent.",
            "When the code forces a deviation (a cited pattern does not fit, a boundary is wrong), \
             deviate and record one line under your summary's `Design:` heading: `deviated from \
             advised design -- <what> -- <reason>`.",
            "Write that line for EVERY deviation, planned or forced, so one the plan summary \
             already named is re-stated under your `Design:` heading too.",
            "An advised pattern does not widen the scope: one whose adoption would restructure \
             code outside the task still goes through tier 3.",
        ],
    );
}

#[test]
fn coder_self_review_carries_advised_design_deviations() {
    let graph = agent_file("coder/graph.yaml");
    let review = coder_node(&graph, "self_review", "self_review_fault");
    assert_section_anchors(
        "coder self_review",
        review,
        &[
            "When the brief carries an `## ADVISED DESIGN` or `## Advised design` block, carry \
             every `deviated from advised design -- <what> -- <reason>` text (what follows \
             `Design: `) from the implementer's summaries into `design_notes` verbatim, one line \
             each, so the rendered line is exactly `Design: deviated from advised design -- \
             <what> -- <reason>`,",
            "add any deviation from that block the diff shows that the implementer did not \
             declare, in the same form; when it carries none, there are no deviation lines.",
            "the `ASK -- <question>` line, and each `deviated from advised design -- <what> -- \
             <reason>` line, reconciled against the implementer's `Design:` heading.",
        ],
    );
    assert!(
        review.contains("\n      ## The orchestrator's request\n      {{initial_prompt}}\n"),
        "self_review must see the brief to find an undeclared advised-design deviation"
    );
}

#[test]
fn coder_self_review_fault_carries_the_deviation_lines() {
    let graph = agent_file("coder/graph.yaml");
    let fault = coder_node(&graph, "self_review_fault", "route_review_result");
    assert_section_anchors(
        "coder self_review_fault",
        fault,
        &[
            "Carries the implementer's `Design: ASK -- <question>` and `deviated from advised \
             design -- <what> -- <reason>` lines from design_trail into design_notes",
        ],
    );
    let script = agent_file("coder/scripts/self_review_fault.sh");
    assert_section_anchors(
        "self_review_fault.sh",
        &script,
        &[
            "startswith(\"ASK -- \")",
            "startswith(\"deviated from advised design -- \")",
        ],
    );
    let readme = agent_file("coder/README.md");
    let design_block = section(
        &readme,
        "The `Design:` block always comes last.",
        "Pre-existing failures",
    );
    assert_section_anchors(
        "coder README Design: block, fault path",
        design_block,
        &[
            "The implementer's declared deviation lines survive a dead self-review the same way: \
             `self_review_fault` copies them from the implement passes too.",
        ],
    );
}

#[test]
fn coder_readme_documents_the_deviation_line() {
    let text = agent_file("coder/README.md");
    let design_block = section(
        &text,
        "The `Design:` block always comes last.",
        "Pre-existing failures",
    );
    assert_section_anchors(
        "coder README Design: block, deviation line",
        design_block,
        &[
            "the block also carries one `deviated from advised design -- <what> -- <reason>` line \
             per place the code departed from it, declared by the implementer or found in the diff.",
            "A brief carries an advised design when it has an `## ADVISED DESIGN` or `## Advised \
             design` block.",
        ],
    );
}

const RETROSPECTIVE: &str = "design-retrospective/instructions.md";

#[test]
fn design_retrospective_takes_the_advised_design_and_recorded_deviations() {
    let text = agent_file(RETROSPECTIVE);
    let input = section(&text, "## Input", "## Step 0");
    assert_section_anchors(
        "design-retrospective ## Input",
        input,
        &[
            "- **Advised design** (optional): the design the plan advised the implementers to \
             follow (module and boundary shape, patterns with file:line citations, new patterns \
             with justifications).",
            "A body of `nothing to advise -- <reason>` counts as no advised design.",
            "- **Recorded deviations** (optional): the `deviated from advised design -- <what> -- \
             <reason>` lines the change recorded, verbatim.",
            "Absent when the caller did not pass them; `none` when the change recorded none.",
        ],
    );
}

#[test]
fn design_retrospective_reviews_against_the_advised_design() {
    let text = agent_file(RETROSPECTIVE);
    let core_questions = section(&text, "## Step 2", "## Step 3");
    assert_section_anchors(
        "design-retrospective Step 2",
        core_questions,
        &[
            "When the caller gives an **Advised design**, review the change AGAINST it instead of \
             designing from scratch.",
            "`deviated from advised design -- ...` lines in its Design decisions or task log) \
             from the **Recorded deviations** input.",
            "That input is the single source for them: do not reconstruct deviations from the \
             plans dir.",
            "Each finding that touches the advised design carries one of the labels below:",
            "- **drift**: the code departs from the advised design without a recorded reason, or \
             a recorded deviation does not hold up against the code;",
            "- **design flaw**: the advised design itself was wrong for this code, shown by the \
             friction the code now has.",
            "When the caller passed no **Recorded deviations** input at all (a caller that does \
             not pass the input, such as an ad-hoc run), a departure is **unverified**, not \
             drift: the record may exist but was not passed.",
            "When the input was passed, a departure it does not list is drift.",
            "A finding the advised design does not speak to, including an aspect of code it \
             covers but says nothing about, is **outside the advised design**, and the core \
             questions above still apply to it.",
            "A choice that followed the advised design and reads well is a choice you would make \
             again.",
            "Do not invent a new design where the advised one holds",
            "When no advised design is given, the core questions above apply unchanged.",
            "Apply design-it-twice to every suspect before you file it",
        ],
    );
}

#[test]
fn design_retrospective_items_label_their_relation_to_the_advised_design() {
    let text = agent_file(RETROSPECTIVE);
    let contract = section(&text, "## Output contract", "## Rules");
    let item = section(
        contract,
        "## Refactor items",
        "## Choices I would make again",
    );
    assert_section_anchors(
        "design-retrospective refactor item",
        item,
        &[
            "- **Against the advised design**: drift | design flaw | unverified | outside the \
             advised design | n/a (no advised design)",
        ],
    );
}

#[test]
fn design_retrospective_readme_documents_the_advised_design() {
    let text = agent_file("design-retrospective/README.md");
    let callers = section(&text, "## When callers spawn it", "## Output contract");
    assert_section_anchors(
        "design-retrospective README callers",
        callers,
        &[
            "the advised design the implementers were given and the `deviated from advised \
             design -- ...` lines the change recorded.",
            "the change is reviewed against it for drift or a flaw in the design itself, rather \
             than redesigned from scratch.",
            "A departure counts as drift when the recorded deviations were passed and do not \
             list it (without them it is reported as unverified), or when a listed deviation \
             does not hold up against the code.",
        ],
    );
    let contract = section(&text, "## Output contract", "## How it works");
    assert_section_anchors(
        "design-retrospective README output contract",
        contract,
        &[
            "**Size** (small / medium / large), **Confidence** (Strong / Worth doing / \
             Speculative) and **Against the advised design**",
            "**Against the advised design** (drift / design flaw / unverified / outside the \
             advised design / n/a (no advised design))",
        ],
    );
}
