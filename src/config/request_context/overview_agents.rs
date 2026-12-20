//! What the agents pop-up lists, read from the context.

use super::RequestContext;
use crate::config::agent::{AgentConfig, AgentVariable, list_agents_with_descriptions};
use crate::config::paths;
use crate::config::session::{SavedSessionFile, saved_session_files};
use crate::utils::home_relative;
use serde::Deserialize;
use std::fs::read_to_string;
use std::path::Path;

/// An agent `.agent` can start, with what its definition declares and the
/// sessions it has saved.
#[derive(Debug, Clone)]
pub(crate) struct AgentRow {
    pub(crate) name: String,
    pub(crate) description: String,
    /// Defined by a graph.yaml rather than a config.yaml.
    pub(crate) graph: bool,
    /// The definition file, home-relative.
    pub(crate) path: String,
    /// `None` when the definition file does not read.
    pub(crate) definition: Option<AgentDefinition>,
    /// Newest first.
    pub(crate) sessions: Vec<SavedSessionFile>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AgentDefinition {
    /// Each variable's name and default; one without a default must be
    /// given when the agent starts.
    pub(crate) variables: Vec<(String, Option<String>)>,
    pub(crate) starters: Vec<String>,
}

/// The parts of a graph.yaml the pop-up shows, read without building the
/// graph.
#[derive(Deserialize)]
struct GraphDefinition {
    #[serde(default)]
    variables: Vec<AgentVariable>,
    #[serde(default)]
    conversation_starters: Vec<String>,
}

impl RequestContext {
    /// Every user agent on disk by name, each read from its config.yaml,
    /// else its graph.yaml.
    pub(crate) fn agent_rows(&self) -> Vec<AgentRow> {
        let mut agents = list_agents_with_descriptions();
        agents.sort_unstable();
        agents
            .into_iter()
            .map(|(name, description)| {
                let config_path = paths::agent_config_file(&name);
                let graph_path = paths::agent_graph_file(&name);
                let graph = !config_path.exists() && graph_path.exists();
                let (path, definition) = if graph {
                    (graph_path.clone(), graph_definition(&graph_path))
                } else {
                    let definition =
                        AgentConfig::load(&config_path)
                            .ok()
                            .map(|config| AgentDefinition {
                                variables: variables(config.variables),
                                starters: config.conversation_starters,
                            });
                    (config_path, definition)
                };
                AgentRow {
                    sessions: saved_session_files(&name),
                    path: home_relative(&path),
                    name,
                    description,
                    graph,
                    definition,
                }
            })
            .collect()
    }
}

fn graph_definition(path: &Path) -> Option<AgentDefinition> {
    let contents = read_to_string(path).ok()?;
    let graph: GraphDefinition = serde_yaml::from_str(&contents).ok()?;
    Some(AgentDefinition {
        variables: variables(graph.variables),
        starters: graph.conversation_starters,
    })
}

fn variables(variables: Vec<AgentVariable>) -> Vec<(String, Option<String>)> {
    variables
        .into_iter()
        .map(|variable| (variable.name, variable.default))
        .collect()
}
