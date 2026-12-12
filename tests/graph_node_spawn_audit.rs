//! Pins which llm nodes of the shipped graphs may reach the engine's
//! helper-agent tools. A node whose job is judgement or extraction carries
//! `can_spawn_agents: false`; a node whose instructions tell it to spawn
//! agents does not. A new llm node fails here until it is placed in one of
//! the two lists.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const NO_SPAWN: [&str; 25] = [
    "adversary/parse",
    "adversary/check_criterion",
    "adversary/holistic",
    "code-reviewer/context_brief",
    "code-reviewer/parse",
    "code-reviewer/refine_groups",
    "code-reviewer/synthesize",
    "coder/analyze_request",
    "coder/implement",
    "coder/select_checks",
    "coder/self_review",
    "deep-research/plan",
    "deep-research/vet_sources",
    "deep-research/critique",
    "finding-verifier/parse",
    "finding-verifier/verify_one",
    "librarian/triage",
    "librarian/search",
    "librarian/search_oss",
    "librarian/synthesize",
    "review-gauntlet/parse",
    "review-gauntlet/select_lanes",
    "step-runner/orient",
    "step-runner/edge_case_sweep",
    "step-runner/write_handoff",
];

const SPAWNS: [&str; 1] = ["code-reviewer/aux_lanes"];

/// Every shipped graph, as (agent, path), sorted by agent.
fn graphs() -> Vec<(String, PathBuf)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents");
    let mut graphs: Vec<(String, PathBuf)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|agent| agent.join("graph.yaml").is_file())
        .map(|agent| {
            let name = agent.file_name().unwrap().to_string_lossy().into_owned();
            (name, agent.join("graph.yaml"))
        })
        .collect();
    graphs.sort();
    assert!(!graphs.is_empty(), "no graph.yaml under {}", dir.display());
    graphs
}

fn llm_nodes(agent: &str, path: &Path) -> Vec<(String, serde_yaml::Value)> {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    doc["nodes"]
        .as_mapping()
        .unwrap()
        .iter()
        .filter(|(_, node)| node["type"].as_str() == Some("llm"))
        .map(|(id, node)| (format!("{agent}/{}", id.as_str().unwrap()), node.clone()))
        .collect()
}

#[test]
fn think_only_llm_nodes_cannot_spawn_agents() {
    let mut flagged = BTreeSet::new();
    let mut unflagged = BTreeSet::new();
    for (agent, path) in graphs() {
        for (id, node) in llm_nodes(&agent, &path) {
            match &node["can_spawn_agents"] {
                serde_yaml::Value::Bool(false) => flagged.insert(id),
                serde_yaml::Value::Null => unflagged.insert(id),
                other => panic!("{id}: can_spawn_agents is {other:?}; set false or leave it out"),
            };
        }
    }
    assert_eq!(
        flagged,
        NO_SPAWN
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(
        unflagged,
        SPAWNS
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
    );
}

#[test]
fn a_node_told_to_spawn_agents_keeps_the_tools() {
    for (agent, path) in graphs() {
        for (id, node) in llm_nodes(&agent, &path) {
            let told = ["instructions", "prompt"].iter().any(|key| {
                node[*key]
                    .as_str()
                    .is_some_and(|text| text.contains("agent__spawn"))
            });
            assert_eq!(
                told,
                SPAWNS.contains(&id.as_str()),
                "{id}: a node is listed as spawning exactly when its instructions or prompt name agent__spawn"
            );
        }
    }
}
