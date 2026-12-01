//! The security lane judges against the spec, and every non-blocking security
//! finding is an attack path, not a hardening idea.

use std::fs;
use std::path::Path;

fn asset(rel: &str) -> String {
    let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join(rel))
        .unwrap();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn gauntlet_security_lane_gets_the_plan_context() {
    let graph = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/review-gauntlet/graph.yaml"),
    )
    .unwrap();
    let start = graph.find("\n  run_security:\n").expect("run_security node");
    let end = graph[start + 1..]
        .find("\n  run_probe:\n")
        .map_or(graph.len(), |i| start + 1 + i);
    let node = graph[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "Plan / acceptance-criteria context (may be empty): {{plan_context}}",
        "Behaviour these criteria require is not a vulnerability on its own. It is a finding \
         only when it crosses a trust boundary the spec does not sanction; name that boundary.",
    ] {
        assert!(node.contains(needle), "run_security lacks {needle:?}");
    }
}

#[test]
fn non_blocking_security_findings_name_an_attack_path() {
    let needle = "A non-blocking finding's description is its concrete attack path, as for a \
                  blocking one: who can reach the code, with what input, and what they gain. A \
                  hardening idea you cannot trace to such a path is not a finding; leave it out \
                  of the lists (prose above the sentinel is not reported).";
    for rel in [
        "agents/security-reviewer/instructions.md",
        "skills/security-review/SKILL.md",
    ] {
        assert!(asset(rel).contains(needle), "{rel} lacks the attack-path rule");
    }
}
