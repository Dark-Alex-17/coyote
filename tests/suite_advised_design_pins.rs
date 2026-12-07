//! Pins the advised-design step of the architect's planning flow and the
//! skills that define and audit it: the explore lanes report the repo's
//! patterns, oracle drafts the PLAN's `## Advised design` section once, both
//! plan gates check it is grounded, Phase D slices it into every task's
//! index.md, and the Sisyphus spawn carries the task's block as guidance.
//! The architect prose applies in every mode, so it must sit outside the
//! `<!-- when:` blocks.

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
    let prose = flat(&agent_file(ARCHITECT));
    let mut blocks = Vec::new();
    let mut cursor = 0;
    while let Some(i) = prose[cursor..].find("<!-- when:") {
        let open = cursor + i;
        let close = prose[open..]
            .find("<!-- end -->")
            .map(|j| open + j)
            .unwrap_or_else(|| panic!("unclosed conditional block at byte {open}"));
        blocks.push(open..close);
        cursor = close;
    }
    assert!(
        !blocks.is_empty(),
        "the architect prompt has no conditional blocks to check"
    );
    for anchor in PHASE_B_ANCHORS
        .iter()
        .chain(&GATE_1_ANCHORS)
        .chain(&GATE_2_ANCHORS)
        .chain(&PHASE_D_ANCHORS)
        .chain(&SPAWN_CONTEXT_ANCHORS)
    {
        let at = prose
            .find(anchor)
            .unwrap_or_else(|| panic!("architect prompt lost anchor {anchor:?}"));
        assert!(
            !blocks.iter().any(|b| b.contains(&at)),
            "{anchor:?} must sit outside every conditional block"
        );
    }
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
