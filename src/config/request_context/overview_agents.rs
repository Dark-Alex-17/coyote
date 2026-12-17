//! What the agents pop-up lists, read from the context.

use super::RequestContext;
use crate::config::agent::{AgentConfig, AgentVariable, list_agents_with_descriptions};
use crate::config::paths;
use crate::config::session::{SessionScope, labeled_session_names, session_scope_dirs};
use crate::utils::home_relative;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::cmp::Reverse;
use std::fs::{metadata, read_to_string};
use std::path::Path;
use std::time::SystemTime;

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
    pub(crate) sessions: Vec<SavedSession>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AgentDefinition {
    /// Each variable's name and default; one without a default must be
    /// given when the agent starts.
    pub(crate) variables: Vec<(String, Option<String>)>,
    pub(crate) starters: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SavedSession {
    /// The name `.agent <agent> <session>` resumes it by.
    pub(crate) name: String,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) messages: usize,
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

#[derive(Deserialize)]
struct SessionMessages {
    #[serde(default)]
    messages: Vec<IgnoredAny>,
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
                    sessions: saved_sessions(&name),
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

/// The agent's saved sessions in both scopes, a workspace one shadowing a
/// global one of the same name, newest first.
fn saved_sessions(agent: &str) -> Vec<SavedSession> {
    let (workspace, global) = session_scope_dirs(Some(agent));
    let mut sessions: Vec<SavedSession> = labeled_session_names(&workspace, &global)
        .into_iter()
        .map(|(name, scope)| {
            let dir = match scope {
                SessionScope::Workspace => &workspace,
                SessionScope::Global => &global,
            };
            let file = dir.join(format!("{name}.yaml"));
            let messages = read_to_string(&file)
                .ok()
                .and_then(|contents| serde_yaml::from_str::<SessionMessages>(&contents).ok())
                .map_or(0, |session| session.messages.len());
            SavedSession {
                modified: metadata(&file).and_then(|meta| meta.modified()).ok(),
                messages,
                name,
            }
        })
        .collect();
    sessions.sort_by_key(|session| Reverse(session.modified));
    sessions
}
