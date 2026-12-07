//! Pins the advised-design step of the architect's planning flow and the
//! skills that define and audit it: the explore lanes report the repo's
//! patterns, oracle drafts the PLAN's `## Advised design` section once, both
//! plan gates check it is grounded, Phase D slices it into every task's
//! index.md, and the Sisyphus spawn carries the task's block as guidance.
//!
//! It also pins how the advised design reaches the coder: Sisyphus uses a
//! brief's block as given or, for a change it judges not small, has oracle
//! draft one once, passes it in the coder template's `## ADVISED DESIGN`
//! section and carries deviation lines under `Design decisions:`. The coder
//! treats the block as tier-1 precedent, records each deviation under its
//! `Design:` heading, and its self-review carries those lines into
//! `design_notes`; the coder README documents the line.
//!
//! Finally it pins how the design retrospective reviews the finished change
//! against the advised design: the optional `Advised design` input, the
//! drift and design-flaw findings in place of a fresh design, the item field
//! that labels each finding, the README's account of both, and the line each
//! spawn template uses to pass the design in.
//!
//! The architect and Sisyphus prose applies in every mode, so it must sit
//! outside the `<!-- when:` blocks.

use std::fs;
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

/// Asserts each anchor is found in the flattened `rel` and lies outside every
/// `<!-- when:` ... `<!-- end -->` block.
fn assert_outside_conditional_blocks(rel: &str, anchors: &[&str]) {
    let prose = flat(&agent_file(rel));
    let mut blocks = Vec::new();
    let mut cursor = 0;
    while let Some(i) = prose[cursor..].find("<!-- when:") {
        let open = cursor + i;
        let close = prose[open..]
            .find("<!-- end -->")
            .map(|j| open + j)
            .unwrap_or_else(|| panic!("unclosed conditional block at byte {open} of {rel}"));
        blocks.push(open..close);
        cursor = close;
    }
    assert!(
        !blocks.is_empty(),
        "{rel} has no conditional blocks to check"
    );
    for anchor in anchors {
        let at = prose
            .find(anchor)
            .unwrap_or_else(|| panic!("{rel} lost anchor {anchor:?}"));
        assert!(
            !blocks.iter().any(|b| b.contains(&at)),
            "{anchor:?} in {rel} must sit outside every conditional block"
        );
    }
}

const ARCHITECT: &str = "architect/instructions.md";
const PHASE_B: &str = "### Phase B";
const PHASE_C: &str = "### Phase C";
const GATE_1: &str = "**Gate 1";
const GATE_2: &str = "**Gate 2";
const PHASE_D: &str = "### Phase D";
const PHASE_E: &str = "### Phase E";
const SPAWN_CONTEXT: &str = "## CONTEXT\n   Quality bar:";
const MICRO_BLOCK: &str = "<!-- when:task_granularity=micro -->";

const PHASE_B_ANCHORS: [&str; 8] = [
    "Each explore lane also reports the repo's existing patterns and structure in the areas the \
     plan touches, each with a file:line example.",
    "spawn `oracle` ONCE to draft the PLAN's `## Advised design` section",
    "the module and boundary shape, the patterns to follow (the repo's own patterns first, each \
     cited file:line), and any new pattern with its justification.",
    "the repo's existing patterns come first, no speculative abstractions",
    "a new pattern must be justified by this change itself.",
    "Draft the ## Advised design section for the plan at",
    "Write oracle's draft into the PLAN as its `## Advised design` section.",
    "One draft, not an open loop",
];

const GATE_1_ANCHORS: [&str; 2] = [
    "its ## Advised design is grounded in the code, not speculative: every cited pattern exists at",
    "every new pattern carries a justification tied to the change.",
];

const GATE_2_ANCHORS: [&str; 2] = [
    "Check that its ## Advised design is grounded in the code, not speculative, and",
    "prefers the repo's own patterns.",
];

const PHASE_D_ANCHORS: [&str; 2] = [
    "Every task's `index.md` also carries a short `## Advised design` block derived from the \
     PLAN's `## Advised design` section: only what applies to that task",
    "(the patterns and boundaries it touches, with their file:line citations).",
];

const SPAWN_CONTEXT_ANCHORS: [&str; 3] = [
    "Advised design (guidance for the coder, not a hard rule:",
    "record the deviation with its reason",
    "<paste the task's ## Advised design block here verbatim>",
];

#[test]
fn architect_drafts_the_advised_design_in_phase_b() {
    let text = agent_file(ARCHITECT);
    let phase_b = section(&text, PHASE_B, PHASE_C);
    assert_section_anchors("architect Phase B", phase_b, &PHASE_B_ANCHORS);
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
fn architect_materializes_an_advised_design_block_per_task() {
    let text = agent_file(ARCHITECT);
    let phase_d = section(&text, PHASE_D, PHASE_E);
    assert_section_anchors("architect Phase D", phase_d, &PHASE_D_ANCHORS);
}

#[test]
fn architect_spawn_context_carries_the_block_as_guidance() {
    let text = agent_file(ARCHITECT);
    let context = section(&text, SPAWN_CONTEXT, MICRO_BLOCK);
    assert_section_anchors(
        "architect Sisyphus spawn CONTEXT",
        context,
        &SPAWN_CONTEXT_ANCHORS,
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
        .copied()
        .collect();
    assert_outside_conditional_blocks(ARCHITECT, &anchors);
}

#[test]
fn design_session_plan_schema_defines_the_advised_design_section() {
    let text = skill_file("design-session");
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
            "the repo's own patterns first, each cited by file:line",
            "Every new pattern is justified by this change itself; no speculative abstractions",
            "as guidance rather than a hard rule.",
        ],
    );
}

#[test]
fn task_tracking_index_schema_carries_an_optional_advised_design() {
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
            "Optional: present when the plan has an `## Advised design` section.",
            "each with its file:line citation.",
            "guidance the implementer follows unless the code forces a deviation; a deviation is \
             recorded with its reason",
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
            "For category 12 specifically: an ungrounded or wrong citation, or an unjustified new \
             pattern, is BLOCKING;",
            "FRICTION for a small or docs-only plan, BLOCKING when the plan adds modules or \
             boundaries.",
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
            "Is the `## Advised design` section grounded?",
            "Does it prefer repo precedent?",
            "a new pattern without a justification tied to this change",
            "does each task's `## Advised design` block match the PLAN section",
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

const SISYPHUS_PLANNING_ANCHORS: [&str; 9] = [
    "When the brief already carries an `## Advised design` block (an architect-driven task), use \
     it as given and do not redraft it.",
    "skip this step only when the change is small by your own judgement of its size; there is no \
     threshold and no keyword list.",
    "The explore lanes also report the repo's existing patterns and structure in the areas the \
     change touches, each with a file:line example.",
    "Spawn `oracle` ONCE to draft an advised design from those findings: the module and boundary \
     shape, the patterns to follow (the repo's own patterns first, each cited file:line), and any \
     new pattern with its justification.",
    "Repo precedent comes first, no speculative abstractions, and a new pattern must be justified \
     by this change itself.",
    "One draft, not a loop",
    "Keep the draft in the task's todo item or run-state memory so it survives context compression",
    "the delegation template's `## ADVISED DESIGN` section.",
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
fn sisyphus_advised_design_prose_sits_outside_every_conditional_block() {
    let anchors: Vec<&str> = SISYPHUS_PLANNING_ANCHORS
        .iter()
        .chain(&SISYPHUS_TEMPLATE_ANCHORS)
        .chain(&SISYPHUS_DEBT_ANCHORS)
        .copied()
        .collect();
    assert_outside_conditional_blocks(SISYPHUS, &anchors);
}

#[test]
fn coder_plan_names_planned_advised_design_deviations() {
    let graph = agent_file("coder/graph.yaml");
    let analyze = coder_node(&graph, "analyze_request", "analyze_fault");
    assert_section_anchors(
        "coder analyze_request",
        analyze,
        &[
            "the `Design:` clause also names each planned deviation from the advised design and its \
           reason.",
        ],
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
            "Carry every `deviated from advised design -- ...` line from the implementer's \
             summaries into `design_notes` verbatim, one per line,",
            "add any deviation from the brief's advised design the diff shows that the \
             implementer did not declare, in the same form.",
        ],
    );
    assert!(
        review.contains("\n      {{initial_prompt}}\n"),
        "self_review must see the brief to find an undeclared advised-design deviation"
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
        "coder README Design: block",
        design_block,
        &[
            "the block also carries one `deviated from advised design -- <what> -- <reason>` line \
           per place the code departed from it, declared by the implementer or found in the diff.",
        ],
    );
}

const RETROSPECTIVE: &str = "design-retrospective/instructions.md";
const RETRO_SPAWN: &str = "agent__spawn --agent design-retrospective";
const RETRO_SPAWN_END: &str = "--variables";

#[test]
fn design_retrospective_takes_an_optional_advised_design_input() {
    let text = agent_file(RETROSPECTIVE);
    let input = section(&text, "## Input", "## Step 0");
    assert_section_anchors(
        "design-retrospective ## Input",
        input,
        &[
            "- **Advised design** (optional): the design the plan advised the implementers to \
             follow (module and boundary shape, patterns with file:line citations, new patterns \
             with justifications).",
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
            "`deviated from advised design -- ...` lines in its Design decisions or task log",
            "- **drift**: the code departs from the advised design without a recorded reason, or \
             a recorded deviation does not hold up against the code;",
            "- **design flaw**: the advised design itself was wrong for this code, shown by the \
             friction the code now has.",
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
        &["- **Against the advised design**: drift | design flaw | n/a (no advised design)"],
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
            "and the advised design the implementers were given.",
            "the change is reviewed against it for drift or a flaw in the design itself, rather \
             than redesigned from scratch.",
        ],
    );
    let contract = section(&text, "## Output contract", "## How it works");
    assert_section_anchors(
        "design-retrospective README output contract",
        contract,
        &["**Against the advised design** (drift / design flaw / n/a (no advised design))"],
    );
}

#[test]
fn sisyphus_passes_the_advised_design_to_the_retrospective() {
    let text = agent_file(SISYPHUS);
    let retro = section(
        &text,
        "### Design retrospective (after a large body of work)",
        "### Continuous improvement (whetstone)",
    );
    assert_section_anchors(
        "sisyphus design-retrospective spawn",
        section(retro, RETRO_SPAWN, RETRO_SPAWN_END),
        &["Advised design: <the advised design the coder was given, verbatim; omit when none>"],
    );
}

#[test]
fn architect_passes_the_advised_design_to_the_retrospective() {
    let text = agent_file(ARCHITECT);
    let retro = section(
        &text,
        "2. **Run-closing design retrospective.**",
        "3. **Run-closing hygiene pass.**",
    );
    assert_section_anchors(
        "architect design-retrospective spawn",
        section(retro, RETRO_SPAWN, RETRO_SPAWN_END),
        &[
            "Advised design: <the PLAN's ## Advised design section, verbatim; omit when the plan has none>",
        ],
    );
}
