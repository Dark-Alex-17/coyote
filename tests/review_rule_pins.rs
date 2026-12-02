//! Pins three review rules in the bundled gauntlet prompts and skills:
//! deployment premises in a brief are claims to verify, comments that
//! restate a callee or a loud failure are cut, and a removed pattern still
//! taught elsewhere is a finding. Each test asserts the opening and closing
//! phrase of the rule's passage and that the passage between them is ASCII,
//! so a rewrite that drops a rule or adds a fancy glyph fails here.

use std::fs;
use std::path::Path;

fn asset_file(dir: &str, rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir).join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// The node's prompt with whitespace runs collapsed, so anchors survive a
/// reflow of the YAML block.
fn lane_prompt(node: &str) -> String {
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&asset_file("assets/agents", "review-gauntlet/graph.yaml")).unwrap();
    doc["nodes"][node]["prompt"]
        .as_str()
        .unwrap_or_else(|| panic!("review-gauntlet node {node} has no prompt"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Asserts `text` holds a passage running from `start` to the end of `end`,
/// and that the passage is ASCII-only.
fn assert_passage(label: &str, text: &str, start: &str, end: &str) {
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("{label} lost anchor {start:?}"));
    let len = text[from..]
        .find(end)
        .unwrap_or_else(|| panic!("{label} lost anchor {end:?} after {start:?}"));
    let passage = &text[from..from + len + end.len()];
    assert!(
        passage.is_ascii(),
        "{label} passage starting {start:?} has a non-ASCII char: {passage:?}"
    );
}

fn assert_anchors(label: &str, text: &str, anchors: &[&str]) {
    for anchor in anchors {
        assert!(text.contains(anchor), "{label} lost anchor {anchor:?}");
    }
}

#[test]
fn code_review_and_security_lanes_treat_deployment_premises_as_claims() {
    for node in ["run_code_review", "run_security"] {
        let prompt = lane_prompt(node);
        assert_passage(
            node,
            &prompt,
            "A factual premise in the",
            "config file and line.",
        );
        assert_anchors(
            node,
            &prompt,
            &[
                "is a claim to verify against the repo's deployment configuration, not a settled decision",
                "contradicts is a critical finding that cites the config file and line",
            ],
        );
    }
}

#[test]
fn adversary_lane_rejects_premises_the_deployment_config_contradicts() {
    let prompt = lane_prompt("run_adversary");
    assert_passage(
        "run_adversary",
        &prompt,
        "A criterion or premise that states a fact",
        "citing the config file and line.",
    );
    assert_anchors(
        "run_adversary",
        &prompt,
        &[
            "deployment configuration, not a settled decision",
            "does not hold: that is a complaint",
        ],
    );
}

#[test]
fn code_review_skill_verifies_premises_in_the_brief() {
    let text = asset_file("assets/skills", "code-review/SKILL.md");
    assert_passage(
        "code-review/SKILL.md",
        &text,
        "- **Premises in the brief** --",
        "citing the config file and line.",
    );
    assert_anchors(
        "code-review/SKILL.md",
        &text,
        &[
            "this bullet checks whether the claim is TRUE.\n- **Premises in the brief**",
            "environment overlays,\n  service and job definitions, schedules, infrastructure files",
            "is reported as unverified, never assumed",
            "contradicts is critical",
        ],
    );
}

#[test]
fn security_reviewer_verifies_deployment_context_claims() {
    let text = asset_file("assets/agents", "security-reviewer/instructions.md");
    assert_passage(
        "security-reviewer/instructions.md",
        &text,
        "Factual claims in it",
        "before calibrating on them.",
    );
    assert_anchors(
        "security-reviewer/instructions.md",
        &text,
        &["never to skip the review.\n   Factual claims in it"],
    );
}

#[test]
fn comment_cut_rules_cover_callee_restatement_and_loud_failures() {
    let discipline = asset_file("assets/skills", "comment-discipline/SKILL.md");
    assert_passage(
        "comment-discipline/SKILL.md",
        &discipline,
        "- **cut**: it restates easily read code",
        "a fault the caller is shown);",
    );
    let review = asset_file("assets/skills", "code-review/SKILL.md");
    assert_passage(
        "code-review/SKILL.md",
        &review,
        "It fails when it\n  restates what easily read code",
        "a fault the caller is shown).",
    );
    for (label, text) in [
        ("comment-discipline/SKILL.md", &discipline),
        ("code-review/SKILL.md", &review),
    ] {
        assert_anchors(
            label,
            text,
            &[
                "what a called module or function already does or",
                "already reports loudly (an error it raises, a",
            ],
        );
    }
}

#[test]
fn code_review_skill_flags_removed_patterns_still_taught() {
    let text = asset_file("assets/skills", "code-review/SKILL.md");
    assert_passage(
        "code-review/SKILL.md",
        &text,
        "- **Removed patterns still taught** --",
        "brings the pattern back.",
    );
    assert_anchors(
        "code-review/SKILL.md",
        &text,
        &[
            "#### Removed and absent code\n",
            "scaffolds, templates, skills, prompts, examples and docs",
            "Each one left behind is a finding naming its file:line",
        ],
    );
}
